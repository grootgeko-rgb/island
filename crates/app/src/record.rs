use crate::json::{self, Value};
use island_core::playback::{Decision, PlaybackState, PositionClock, SessionId, Snapshot, Track};
use std::fs::File;
use std::io::{self, Write};
use std::time::{Duration, Instant, SystemTime};

pub struct Observation {
    pub seq: u32,
    pub t_mono_ms: f64,
    pub source: String,
    pub session_id: String,
    pub status: String,
    // Nonfinite raw timeline values represent unavailable properties.
    pub position_ms: f64,
    pub start_time_ms: f64,
    pub end_time_ms: f64,
    pub last_updated_ms: Option<f64>,
    pub playback_rate: Option<f64>,
    pub title: String,
    pub artist: String,
    pub album: String,
}

pub fn session_id(source: &str, track: Option<&Track>) -> String {
    match track {
        Some(track) => format!("{source}|{}|{}", track.title, track.artist),
        None => format!("{source}|"),
    }
}

impl Observation {
    pub fn from_snapshot(snap: &Snapshot) -> Self {
        let track = snap.track.clone().unwrap_or_default();
        Self {
            seq: 0,
            t_mono_ms: 0.0,
            source: snap.source.clone(),
            session_id: session_id(&snap.source, snap.track.as_ref()),
            status: format!("{:?}", snap.state),
            position_ms: snap.position_ms,
            start_time_ms: f64::NAN,
            end_time_ms: track.duration_ms,
            last_updated_ms: None,
            playback_rate: None,
            title: track.title,
            artist: track.artist,
            album: track.album,
        }
    }

    fn encode(&self) -> Value {
        use Value::Num;
        entry(
            "obs",
            [
                ("seq", Num(self.seq.into())),
                ("t_mono_ms", Num(self.t_mono_ms)),
                ("source", raw_text(&self.source)),
                ("session_id", Value::Str(self.session_id.clone())),
                ("status", raw_text(&self.status)),
                ("position_ms", Num(self.position_ms)),
                ("start_time_ms", Num(self.start_time_ms)),
                ("end_time_ms", Num(self.end_time_ms)),
                ("last_updated_ms", optional_number(self.last_updated_ms)),
                ("playback_rate", optional_number(self.playback_rate)),
                ("title", raw_text(&self.title)),
                ("artist", raw_text(&self.artist)),
                ("album", raw_text(&self.album)),
            ],
        )
    }

    fn decode(value: &Value, seq: u32, t_mono_ms: f64) -> Result<Self, String> {
        Ok(Self {
            seq,
            t_mono_ms,
            source: text_field(value, "source")?,
            session_id: text_field(value, "session_id")?,
            status: text_field(value, "status")?,
            position_ms: timeline(value, "position_ms")?,
            start_time_ms: timeline(value, "start_time_ms")?,
            end_time_ms: timeline(value, "end_time_ms")?,
            last_updated_ms: numeric_field(value, "last_updated_ms")?,
            playback_rate: numeric_field(value, "playback_rate")?,
            title: text_field(value, "title")?,
            artist: text_field(value, "artist")?,
            album: text_field(value, "album")?,
        })
    }

    fn snapshot(&self, previous: Option<&Track>) -> Snapshot {
        let duration_ms = self.end_time_ms.max(0.0);
        let track = if !self.title.is_empty() || !self.artist.is_empty() {
            Some(Track {
                title: self.title.clone(),
                artist: self.artist.clone(),
                album: self.album.clone(),
                duration_ms,
                ..Track::default()
            })
        } else {
            // A failed media-property read can retain the previous track.
            previous
                .filter(|track| self.session_id == session_id(&self.source, Some(track)))
                .map(|track| Track {
                    duration_ms,
                    ..track.clone()
                })
        };
        Snapshot {
            track,
            state: match self.status.as_str() {
                "Playing" => PlaybackState::Playing,
                "Paused" => PlaybackState::Paused,
                "Stopped" | "Closed" => PlaybackState::Stopped,
                _ => PlaybackState::Idle,
            },
            position_ms: self.position_ms.max(0.0),
            position_streams: self.source == "demo",
            source: self.source.clone(),
            // The recorded session and published timestamp, so a replay judges
            // a reading exactly as the live clock did: `session_id` and
            // `last_updated_ms` are the clock's only evidence about which
            // timeline a reading belongs to and whether it is new.
            //
            // A recording made before these fields were written carries
            // neither, and replays as a source that cannot name its sessions:
            // the clock then judges it on position alone, as it used to.
            session: self.session_identity(),
            updated_ms: self.last_updated_ms,
        }
    }

    /// The recorded reading's session and playback attempt, if the capture
    /// named one. `session_id` is `source|title|artist` (see `session_id`
    /// above), so the app id is its first field and the rest is the track.
    fn session_identity(&self) -> Option<SessionId> {
        if self.session_id.is_empty() {
            return None;
        }
        let mut fields = self.session_id.splitn(2, '|');
        let session = fields.next().unwrap_or_default();
        let attempt = fields.next().unwrap_or_default();
        (!session.is_empty() && !attempt.is_empty()).then(|| SessionId {
            session: session.to_string(),
            attempt: attempt.to_string(),
        })
    }
}

pub trait MonoClock {
    fn now_ms(&self) -> f64;
    fn base(&self) -> Instant;
}

pub struct RealClock(Instant);

impl RealClock {
    pub fn new(base: Instant) -> Self {
        Self(base)
    }
    pub fn at_ms(&self, at: Instant) -> f64 {
        at.saturating_duration_since(self.base()).as_secs_f64() * 1000.0
    }
}

impl MonoClock for RealClock {
    fn now_ms(&self) -> f64 {
        self.at_ms(Instant::now())
    }
    fn base(&self) -> Instant {
        self.0
    }
}

pub struct VirtualClock {
    base: Instant,
    offset_ms: f64,
}

impl VirtualClock {
    pub fn new() -> Self {
        Self {
            base: Instant::now(),
            offset_ms: 0.0,
        }
    }

    pub fn set_ms(&mut self, offset_ms: f64) {
        self.offset_ms = offset_ms;
    }

    fn instant(&self) -> Result<Instant, String> {
        if !(0.0..u64::MAX as f64).contains(&(self.now_ms() * 1000.0)) {
            return Err("invalid monotonic time".into());
        }
        self.base()
            .checked_add(Duration::from_micros((self.now_ms() * 1000.0) as u64))
            .ok_or_else(|| "monotonic time out of range".into())
    }
}

impl MonoClock for VirtualClock {
    fn now_ms(&self) -> f64 {
        self.offset_ms
    }
    fn base(&self) -> Instant {
        self.base
    }
}

#[derive(Clone, Copy)]
pub enum Command {
    Toggle,
    Next,
    Prev,
    Seek(f64),
}

impl Command {
    pub fn name(self) -> &'static str {
        match self {
            Self::Toggle => "toggle",
            Self::Next => "next",
            Self::Prev => "prev",
            Self::Seek(_) => "seek",
        }
    }
}

pub struct Recorder(File);

impl Recorder {
    pub fn open(path: &str, build: &str, poll_ms: u32) -> io::Result<Self> {
        let started = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64() * 1000.0);
        let mut recorder = Self(File::create(path)?);
        recorder.write(entry(
            "meta",
            [
                ("build", Value::Str(build.into())),
                ("started_unix_ms", Value::Num(started)),
                ("poll_ms", Value::Num(poll_ms.into())),
            ],
        ))?;
        Ok(recorder)
    }

    fn write(&mut self, value: Value) -> io::Result<()> {
        writeln!(self.0, "{}", value.encode())
    }

    pub fn poll(&mut self, obs: &Observation, reading: Reading) -> io::Result<()> {
        self.write(obs.encode())?;
        if reading.decision.is_some() {
            self.write(reading.encode(obs))?;
        }
        Ok(())
    }

    pub fn command(
        &mut self,
        seq: u32,
        t_ms: f64,
        command: Command,
        ok: bool,
        elapsed_ms: f64,
    ) -> io::Result<()> {
        let arg = match command {
            Command::Seek(ms) => Some(ms),
            _ => None,
        };
        self.write(entry(
            "cmd",
            [
                ("seq", Value::Num(seq.into())),
                ("t_mono_ms", Value::Num(t_ms)),
                ("command", Value::Str(command.name().into())),
                ("arg_ms", optional_number(arg)),
                ("result", Value::Str(if ok { "ok" } else { "err" }.into())),
                ("elapsed_ms", Value::Num(elapsed_ms)),
            ],
        ))
    }
}

#[derive(Clone, Copy)]
pub struct Reading {
    pub decision: Option<Decision>,
    pub anchor_ms: f64,
    pub est_ms: f64,
    pub running: bool,
}

impl Reading {
    pub fn take(
        clock: &mut PositionClock,
        snap: &Snapshot,
        base: Instant,
        at: Instant,
        initial: bool,
    ) -> Self {
        let decision = (initial || snap.has_track()).then(|| clock.anchor_explained(snap, at));
        Self {
            decision,
            // PositionClock saturates elapsed time before the anchor.
            anchor_ms: clock.position_ms(base),
            est_ms: clock.position_ms(at),
            running: clock.is_running(),
        }
    }

    pub fn name(self) -> Option<String> {
        self.decision.map(|reason| format!("{reason:?}"))
    }

    fn encode(self, obs: &Observation) -> Value {
        entry(
            "decision",
            [
                ("seq", Value::Num(obs.seq.into())),
                ("t_mono_ms", Value::Num(obs.t_mono_ms)),
                ("decision", self.name().map_or(Value::Null, Value::Str)),
                ("anchor_ms", Value::Num(self.anchor_ms)),
                ("est_ms", Value::Num(self.est_ms)),
                ("running", Value::Bool(self.running)),
            ],
        )
    }
}

fn entry<const N: usize>(kind: &str, fields: [(&str, Value); N]) -> Value {
    Value::Obj(
        [("v", Value::Num(1.0)), ("kind", Value::Str(kind.into()))]
            .into_iter()
            .chain(fields)
            .map(|(key, value)| (key.into(), value))
            .collect(),
    )
}

fn raw_text(text: &str) -> Value {
    if text.is_empty() {
        Value::Null
    } else {
        Value::Str(text.into())
    }
}

fn optional_number(number: Option<f64>) -> Value {
    number.map_or(Value::Null, Value::Num)
}

fn string<'a>(value: &'a Value, key: &str) -> Result<&'a str, String> {
    match value.get(key) {
        Some(Value::Str(text)) => Ok(text),
        _ => Err(format!("expected string field {key}")),
    }
}

fn text_field(value: &Value, key: &str) -> Result<String, String> {
    if value.get(key) == Some(&Value::Null) {
        Ok(String::new())
    } else {
        string(value, key).map(str::to_owned)
    }
}

fn numeric_field(value: &Value, key: &str) -> Result<Option<f64>, String> {
    match value.get(key) {
        Some(Value::Num(num)) => Ok(Some(*num)),
        Some(Value::Null) => Ok(None),
        _ => Err(format!("expected number or null in {key}")),
    }
}

fn required_number(value: &Value, key: &str) -> Result<f64, String> {
    numeric_field(value, key)?.ok_or_else(|| format!("expected number in {key}"))
}

fn timeline(value: &Value, key: &str) -> Result<f64, String> {
    Ok(numeric_field(value, key)?.unwrap_or(f64::NAN))
}

fn sequence(value: &Value) -> Result<u32, String> {
    let seq = required_number(value, "seq")?;
    if seq.fract() != 0.0 || !(0.0..=u32::MAX as f64).contains(&seq) {
        return Err("invalid seq".into());
    }
    Ok(seq as u32)
}

pub struct Replay {
    pub output: String,
    pub comparison: Option<Result<(), u32>>,
}

pub fn replay(input: &str) -> Result<Replay, String> {
    let fixture = json::parse(input)
        .ok()
        .filter(|value| value.get("steps").is_some());
    let lines;
    let steps = if let Some(fixture) = &fixture {
        string(fixture, "name")?;
        string(fixture, "note")?;
        match fixture.get("steps") {
            Some(Value::Arr(steps)) => steps.as_slice(),
            _ => return Err("expected fixture steps array".into()),
        }
    } else {
        lines = input
            .lines()
            .enumerate()
            .filter(|(_, line)| !line.trim().is_empty())
            .map(|(i, line)| json::parse(line).map_err(|err| format!("line {}: {err}", i + 1)))
            .collect::<Result<Vec<_>, _>>()?;
        if lines.is_empty() {
            return Err("empty recording".into());
        }
        &lines
    };

    let mut virtual_clock = VirtualClock::new();
    let mut clock = PositionClock::new(virtual_clock.base());
    let mut output = String::new();
    let mut generated = Vec::new();
    let mut recorded = Vec::new();
    let mut names = Vec::new();
    let mut first = true;
    let mut previous_track = None;
    let mut last_ms = 0.0;
    for (index, step) in steps.iter().enumerate() {
        let kind = string(step, "kind")?;
        match kind {
            "meta" if fixture.is_none() => continue,
            "decision" if fixture.is_none() => {
                recorded.push((sequence(step)?, step));
                continue;
            }
            "obs" | "cmd" => {}
            _ => return Err(format!("unknown step kind {kind}")),
        }
        let time_key = if fixture.is_some() {
            "at_ms"
        } else {
            "t_mono_ms"
        };
        let at_ms = required_number(step, time_key)?;
        if at_ms < last_ms {
            return Err("observation time moved backwards".into());
        }
        last_ms = at_ms;
        virtual_clock.set_ms(at_ms);
        let at = virtual_clock.instant()?;
        if kind == "cmd" {
            // The GUI moves its local anchor on any seek, even if SMTC rejects it.
            let command = string(step, "command")?;
            let result = string(step, "result")?;
            if !matches!(command, "toggle" | "next" | "prev" | "seek")
                || !matches!(result, "ok" | "err")
            {
                return Err(format!("invalid command or result at step {}", index + 1));
            }
            if command == "seek" && step.get("arg_ms").is_some() {
                if let Some(ms) = numeric_field(step, "arg_ms")? {
                    clock.jump(ms, at, clock.is_running());
                }
            }
            continue;
        }
        let seq = if fixture.is_some() {
            u32::try_from(index + 1).map_err(|_| "too many fixture steps")?
        } else {
            sequence(step)?
        };
        let obs = Observation::decode(step, seq, at_ms)?;
        let snap = obs.snapshot(previous_track.as_ref());
        previous_track = snap.track.clone();
        let reading = Reading::take(&mut clock, &snap, virtual_clock.base(), at, first);
        first = false;
        let value = reading.encode(&obs);
        output.push_str(&value.encode());
        output.push('\n');
        if let Some(name) = reading.name() {
            names.push(Value::Str(name));
            generated.push((seq, value));
        }
    }

    if let Some(fixture) = &fixture {
        let expect = fixture
            .get("expect")
            .ok_or("missing fixture expectations")?;
        let names = Value::Arr(names);
        if expect.get("decisions") != Some(&names) {
            return Err(format!("fixture decisions differ: got {}", names.encode()));
        }
        let final_state = expect.get("final").ok_or("missing fixture final state")?;
        let position = clock.position_ms(virtual_clock.instant()?);
        if final_state.get("running") != Some(&Value::Bool(clock.is_running()))
            || (position - required_number(final_state, "position_ms")?).abs() > 50.0
        {
            return Err(format!(
                "fixture final state differs: running={} position_ms={position}",
                clock.is_running()
            ));
        }
    }

    let comparison = if recorded.is_empty() {
        None
    } else {
        let difference = (0..generated.len().max(recorded.len())).find_map(|i| {
            match (generated.get(i), recorded.get(i)) {
                (Some((left, actual)), Some((right, expected))) => (left != right
                    || actual.encode() != expected.encode())
                .then_some((*left).min(*right)),
                (Some((seq, _)), None) => Some(*seq),
                (None, Some((seq, _))) => Some(*seq),
                (None, None) => None,
            }
        });
        Some(difference.map_or(Ok(()), Err))
    };
    Ok(Replay { output, comparison })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn fixture_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/playback")
    }

    fn fixture_paths() -> Vec<PathBuf> {
        let mut paths: Vec<_> = fs::read_dir(fixture_dir())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        paths.sort();
        assert!(!paths.is_empty(), "no playback fixtures found");
        paths
    }

    fn read_fixture(path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
    }

    #[test]
    fn synthetic_fixture_matches_and_replays_identically() {
        let input = include_str!("../fixtures/playback-example.json");
        let first = replay(input).unwrap();
        assert_eq!(first.output.lines().count(), 4);
        assert_eq!(first.output, replay(input).unwrap().output);
    }

    #[test]
    fn every_fixture_matches_its_expected_decisions_and_final_state() {
        for path in fixture_paths() {
            replay(&read_fixture(&path)).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        }
    }

    #[test]
    fn every_fixture_is_named_with_a_scenario_id() {
        for path in fixture_paths() {
            let filename = path.file_stem().unwrap().to_str().unwrap();
            let (id, scenario) = filename
                .split_once('-')
                .unwrap_or_else(|| panic!("missing scenario ID in {filename}"));
            assert!(
                matches!(id.as_bytes(), [b'S', b'0'..=b'9', b'0'..=b'9']) && !scenario.is_empty(),
                "invalid scenario filename {filename}"
            );
        }
    }

    #[test]
    fn replaying_a_fixture_twice_is_byte_identical() {
        for path in fixture_paths() {
            let input = read_fixture(&path);
            let run = || replay(&input).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
            assert_eq!(
                run().output.as_bytes(),
                run().output.as_bytes(),
                "{}",
                path.display()
            );
        }
    }

    #[test]
    fn s05_same_track_restart_is_not_recovered() {
        let input = read_fixture(&fixture_dir().join("S05-same-track-restart.json"));
        let replayed = replay(&input).unwrap();
        let readings: Vec<_> = replayed
            .output
            .lines()
            .map(|line| json::parse(line).unwrap())
            .collect();
        let paused = &readings[2];
        assert_eq!(string(paused, "decision").unwrap(), "Held");
        assert_eq!(paused.get("running"), Some(&Value::Bool(true)));
        let restart = &readings[3];
        assert_eq!(string(restart, "decision").unwrap(), "BehindIgnored");
        assert_eq!(restart.get("est_ms"), Some(&Value::Num(85_500.0)));
        let final_reading = readings.last().unwrap();
        assert_eq!(string(final_reading, "decision").unwrap(), "BehindIgnored");
        assert_eq!(final_reading.get("running"), Some(&Value::Bool(true)));
        assert_eq!(final_reading.get("est_ms"), Some(&Value::Num(86_500.0)));
    }

    #[test]
    fn malformed_fixture_returns_a_readable_error() {
        let missing_expect = r#"{"name":"Missing expect","note":"","steps":[]}"#;
        let unknown_kind = r#"{
            "name":"Unknown kind","note":"","steps":[{"at_ms":0,"kind":"bogus"}],
            "expect":{"decisions":[],"final":{"running":false,"position_ms":0}}
        }"#;
        assert_eq!(
            replay(missing_expect).err().as_deref(),
            Some("missing fixture expectations")
        );
        assert_eq!(
            replay(unknown_kind).err().as_deref(),
            Some("unknown step kind bogus")
        );
    }
}
