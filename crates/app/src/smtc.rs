//! Reading (and controlling) whatever is playing, via Windows' System Media
//! Transport Controls.
//!
//! This is the "controller" half of the platform decision: island asks the
//! Spotify desktop app what it is playing and relays commands back. No OAuth, no
//! audio stack, no Premium requirement, and a couple of megabytes instead of
//! tens.
//!
//! Polling is deliberately *not* on a timer that runs forever. `snapshot` is
//! only called while the island is on screen; when it is parked there are no
//! timers armed at all, which is what keeps idle CPU at zero. Position between
//! polls is interpolated by `Snapshot::progress_after`, so the scrubber still
//! moves smoothly at 60 fps while only asking Windows twice a second.

use crate::art;
use crate::record::{self, Command, Observation};
use island_core::playback::{Artwork, PlaybackSource, PlaybackState, SessionId, Snapshot, Track};
use std::ptr;
use std::time::{Duration, Instant};

use windows::Foundation::DateTime;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession, GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus,
    GlobalSystemMediaTransportControlsSessionTimelineProperties as TimelineProperties,
};
use windows::Storage::Streams::IRandomAccessStreamReference;

pub struct SmtcSource {
    manager: Option<GlobalSystemMediaTransportControlsSessionManager>,
    /// The session currently being followed.
    ///
    /// Finding it means enumerating every session Windows knows and asking each
    /// for its playback status. That is a cross-process round trip per session,
    /// and it used to run again for every transport button — so a click waited
    /// on an enumeration before it could do anything. While a session is
    /// playing it is cached; a paused one is re-resolved, because that is
    /// exactly when a different app may have taken over.
    session: Option<GlobalSystemMediaTransportControlsSession>,
    /// Last good reading, returned when Windows has no session at all so a
    /// transient failure does not blank the island mid-song.
    last: Snapshot,
    /// Decoded cover for the current track, with its retry schedule.
    cover: CoverTracker,
    /// Whether the session last exposed a thumbnail at all, so a thumbnail
    /// that appears later (Chrome downloads it after the metadata) triggers an
    /// immediate re-read instead of waiting for the schedule.
    thumb_available: bool,
    /// The current session's thumbnail reference, kept from the metadata read
    /// so the expensive decode can run later, off the lyric-request path.
    pending_thumb: Option<IRandomAccessStreamReference>,
    /// The last published timestamp already traced past the 5 s horizon.
    traced_age: Option<f64>,
}

impl SmtcSource {
    pub fn new() -> Self {
        // WinRT needs an apartment initialised on this thread. MTA is right here:
        // the UI thread runs a message pump and never blocks on an apartment.
        unsafe {
            use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
            CoInitializeEx(ptr::null(), COINIT_MULTITHREADED as u32);
        }
        Self {
            manager: None,
            session: None,
            last: Snapshot::default(),
            cover: CoverTracker::default(),
            thumb_available: false,
            pending_thumb: None,
            traced_age: None,
        }
    }

    fn manager(&mut self) -> Option<GlobalSystemMediaTransportControlsSessionManager> {
        if self.manager.is_none() {
            self.manager = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()
                .and_then(|op| op.join())
                .ok();
        }
        self.manager.clone()
    }

    /// The session to follow.
    ///
    /// `GetCurrentSession` returns whichever app Windows considers most recent,
    /// which is not the same as the app that is *playing*. With the web player
    /// in a browser that difference is easy to hit: a paused tab, or a second
    /// browser window, can hold "current" while another tab is the one making
    /// sound. So prefer an actively playing session and fall back to current.
    fn session(&mut self) -> Option<GlobalSystemMediaTransportControlsSession> {
        use GlobalSystemMediaTransportControlsSessionPlaybackStatus as S;

        // Fast path: the session we are following is still playing, so nothing
        // else can be the one making sound. This is the case on every transport
        // click and on most polls.
        let cached = self.session.clone();
        if let Some(cached) = cached.as_ref() {
            let status = cached.GetPlaybackInfo().and_then(|i| i.PlaybackStatus());
            match status {
                Ok(S::Playing) => return Some(cached.clone()),
                Err(_) => self.session = None,
                // Paused or stopped: another session may have taken over, which
                // is the whole reason the enumeration exists.
                Ok(_) => {}
            }
        }

        let manager = self.manager()?;
        let current = manager.GetCurrentSession().ok();
        let mut found = None;

        if let Ok(sessions) = manager.GetSessions() {
            let count = sessions.Size().unwrap_or(0);
            let mut playing = Vec::with_capacity(count as usize);
            let mut handles = Vec::with_capacity(count as usize);
            for i in 0..count {
                let Ok(session) = sessions.GetAt(i) else {
                    continue;
                };
                let is_playing = session
                    .GetPlaybackInfo()
                    .and_then(|info| info.PlaybackStatus())
                    .map(|st| st == S::Playing)
                    .unwrap_or(false);
                playing.push(is_playing);
                handles.push(session);
            }
            if let Some(i) = first_playing(&playing) {
                found = handles.get(i).cloned();
            } else if let Some(cached) =
                cached.filter(|cached| handles.iter().any(|handle| handle == cached))
            {
                // Nothing is playing: stay on the session we were following
                // rather than jumping to whatever tab Windows calls "current".
                // That idle tab is how a transport click ended up controlling
                // the wrong Chrome window.
                found = Some(cached);
            }
        }

        let chosen = found.or(current);
        self.session = chosen.clone();
        chosen
    }

    /// Every session Windows knows about, with enough detail to tell a live one
    /// from a stale one. `--sessions` prints this; nothing else calls it.
    pub fn dump_sessions(&mut self) -> Vec<String> {
        let Some(manager) = self.manager() else {
            return vec!["manager=FAILED".to_string()];
        };
        let mut out = Vec::new();
        let current = manager
            .GetCurrentSession()
            .ok()
            .map(|s| hstring_to_string(s.SourceAppUserModelId()));
        out.push(format!("current={current:?}"));
        let Ok(sessions) = manager.GetSessions() else {
            out.push("sessions=unavailable".to_string());
            return out;
        };
        let count = sessions.Size().unwrap_or(0);
        for i in 0..count {
            let Ok(session) = sessions.GetAt(i) else {
                continue;
            };
            let app = hstring_to_string(session.SourceAppUserModelId());
            let status = session
                .GetPlaybackInfo()
                .and_then(|info| info.PlaybackStatus())
                .map(|st| format!("{st:?}"))
                .unwrap_or_else(|e| format!("err({e})"));
            let (pos, end) = match session.GetTimelineProperties() {
                Ok(t) => (
                    t.Position()
                        .map(|d| d.Duration as f64 / 10_000.0)
                        .unwrap_or(0.0),
                    t.EndTime()
                        .map(|d| d.Duration as f64 / 10_000.0)
                        .unwrap_or(0.0),
                ),
                Err(_) => (0.0, 0.0),
            };
            let title = session
                .TryGetMediaPropertiesAsync()
                .and_then(|op| op.join())
                .map(|p| hstring_to_string(p.Title()))
                .unwrap_or_default();
            out.push(format!(
                "[{i}] app={app:?} status={status} pos={pos:.0}ms end={end:.0}ms title={title:?}"
            ));
        }
        out
    }
}

impl Default for SmtcSource {
    fn default() -> Self {
        Self::new()
    }
}

/// Index of the first session that is actively playing.
fn first_playing(flags: &[bool]) -> Option<usize> {
    flags.iter().position(|p| *p)
}

/// Identity of a track, for deciding when cached artwork is stale.
///
/// Album and rounded length are part of it: two recordings can share a title
/// and artist (a single and an album cut, a studio and a live take), and the
/// old title|artist key made the second one inherit the first one's cover
/// instead of restarting [`CoverTracker::begin`].
fn track_key(track: Option<&Track>) -> String {
    match track {
        Some(t) => format!(
            "{}|{}|{}|{}",
            t.title,
            t.artist,
            t.album,
            (t.duration_ms.max(0.0) / 1000.0).round() as i64
        ),
        None => String::new(),
    }
}

/// Retry delays after a track change, in case the player publishes the
/// thumbnail a moment after the metadata. Bounded: every attempt is a
/// cross-process thumbnail read.
const COVER_RETRY_MS: [u64; 4] = [300, 800, 1_800, 3_000];

/// The cover for the current track, and when to read it again.
///
/// Chrome publishes `Title`/`Artist` before the new thumbnail exists, so the
/// first read can return nothing or an app icon. Treating that as final left
/// the wrong image on screen for the whole song, so a track keeps a short
/// retry schedule: every fetched thumbnail is hashed, changed pixels replace
/// the art, and `generation` moves only when something actually changed.
///
/// There is deliberately no size gate. SMTC serves real covers at 150x83 or
/// 96x96 just as often as at 640x640, and treating "small" as a placeholder
/// left fullscreen on the procedural fallback while the mini island showed
/// the cover. Any decoded thumbnail is the track's art; only a read that
/// yields no thumbnail at all (or an explicit app-icon fallback) is not.
#[derive(Default)]
struct CoverTracker {
    /// The track the current cover belongs to.
    key: String,
    art: Option<Artwork>,
    /// Fingerprint of `art`, for noticing a replaced thumbnail.
    hash: Option<u64>,
    /// How many retry delays have been used.
    retry: usize,
    /// When the next thumbnail read may run, if one is still wanted.
    next_try: Option<Instant>,
    /// Moves whenever `art` changes or the track does: the UI's handoff key.
    generation: u64,
}

impl CoverTracker {
    /// Follow `key`. A different track drops the old cover at once and makes
    /// the first thumbnail read due immediately. Resetting the fingerprint is
    /// what makes A -> B -> A hand A over again instead of being skipped as
    /// "unchanged".
    fn begin(&mut self, key: &str, now: Instant) {
        if key == self.key {
            return;
        }
        self.key = key.to_string();
        self.art = None;
        self.hash = None;
        self.retry = 0;
        self.next_try = (!key.is_empty()).then_some(now);
        self.generation = self.generation.wrapping_add(1);
    }

    /// Whether a thumbnail read is due now.
    fn due(&self, now: Instant) -> bool {
        self.next_try.is_some_and(|at| now >= at)
    }

    /// A thumbnail reference appeared or was replaced: read it now rather than
    /// waiting for the next scheduled attempt.
    fn force_due(&mut self, now: Instant) {
        self.next_try = Some(now);
    }

    /// Record one thumbnail read and schedule the next attempt.
    ///
    /// Any decoded thumbnail is accepted, whatever its dimensions: it is the
    /// best evidence SMTC offers, and the same pixels are not re-announced.
    fn accept(&mut self, fetched: Option<Artwork>, now: Instant) {
        if let Some(art) = fetched {
            let (w, h) = (art.width, art.height);
            let hash = art::hash(&art);
            if self.hash != Some(hash) {
                self.art = Some(art);
                self.hash = Some(hash);
                self.generation = self.generation.wrapping_add(1);
                crate::trace(&format!("cover updated {w}x{h} hash={hash:016x}"));
            }
        }
        if self.retry < COVER_RETRY_MS.len() {
            let delay = COVER_RETRY_MS[self.retry];
            self.next_try = Some(now + Duration::from_millis(delay));
            self.retry += 1;
            crate::trace(&format!(
                "cover retry {}/{} in {delay}ms (art={})",
                self.retry,
                COVER_RETRY_MS.len(),
                self.art.is_some()
            ));
        } else {
            // The schedule is over. The current thumbnail stays the cover;
            // a thumbnail that appears later can force another read.
            self.next_try = None;
        }
    }

    /// Time until the next scheduled read, `None` when no retry is pending.
    fn retry_in(&self, now: Instant) -> Option<Duration> {
        self.next_try.map(|at| at.saturating_duration_since(now))
    }

    fn art(&self) -> Option<&Artwork> {
        self.art.as_ref()
    }

    /// Whether the current art is a decoded SMTC thumbnail rather than an
    /// app-icon fallback. Every decoded thumbnail qualifies, at any size.
    fn has_real_cover(&self) -> bool {
        self.art.is_some()
    }

    fn generation(&self) -> u64 {
        self.generation
    }
}

fn hstring_to_string(value: windows::core::Result<windows::core::HSTRING>) -> String {
    value.map(|h| h.to_string()).unwrap_or_default()
}

fn state_of(status: GlobalSystemMediaTransportControlsSessionPlaybackStatus) -> PlaybackState {
    use GlobalSystemMediaTransportControlsSessionPlaybackStatus as S;
    match status {
        S::Playing => PlaybackState::Playing,
        S::Paused => PlaybackState::Paused,
        S::Stopped | S::Closed => PlaybackState::Stopped,
        _ => PlaybackState::Idle,
    }
}

/// Which session a reading came from.
///
/// WinRT offers no session identifier on the handle, so this is assembled from
/// what the handle does expose — and both are already read for the reading
/// itself, so naming a session costs no extra round trip into another process:
///
/// * the app it belongs to (`session`),
/// * the recording's own identity: title, artist, album, length (`attempt`).
///
/// `LastUpdatedTime` is deliberately *not* part of `session`: browsers publish
/// a fresh timeline timestamp repeatedly during the same track, so including it
/// caused every such poll to look like a brand-new session (`SessionChanged`)
/// and reset the clock's anchor.
///
/// `attempt` is narrower on purpose. It is the recording alone, so a new track
/// or the same one started again is a new attempt — but nothing about a restart
/// that keeps the same names *and* length is visible here, and such a restart
/// will be judged by position like any other reading.
fn session_id(app: &str, track: Option<&Track>) -> Option<SessionId> {
    if app.is_empty() {
        return None;
    }
    let track = track?;
    Some(SessionId {
        session: app.to_string(),
        attempt: format!(
            "{}|{}|{}|{:.0}",
            track.title, track.artist, track.album, track.duration_ms
        ),
    })
}

/// Maximum staleness allowed for extrapolating a Playing SMTC timeline sample.
///
/// A browser publishes its timeline only when something happens, so the last
/// sample can be a minute old while the audio keeps playing. Five seconds was
/// far too short: past it the reported position fell back to the raw figure
/// and the island sat five seconds behind the player until a seek forced a
/// fresh event. The clock is the authority on whether playback is running, and
/// it stops the moment the player is not `Playing`, so this cap only bounds
/// how long a *stated* Playing sample may be extrapolated.
const MAX_EXTRAPOLATION_AGE_MS: f64 = 60_000.0;

/// Guard threshold for detecting epoch mismatches (e.g. 1601 FILETIME vs 1970 Unix).
/// Real clock skew is seconds or minutes; a 1601/1970 mismatch is ~11.6 trillion ms.
const EPOCH_MISMATCH_MS: f64 = 1_000_000_000_000.0;

/// Current wall-clock time in Unix epoch milliseconds (1970-01-01).
fn utc_now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
}

/// Returns true if both timestamps appear to share the Unix epoch.
fn same_unix_epoch(now_unix_ms: f64, last_updated_ms: f64) -> bool {
    now_unix_ms.is_finite()
        && last_updated_ms.is_finite()
        && now_unix_ms > 0.0
        && last_updated_ms > 0.0
        && (now_unix_ms - last_updated_ms).abs() < EPOCH_MISMATCH_MS
}

/// Extrapolate a raw SMTC timeline position forward by the age of its
/// `LastUpdatedTime` when playing.
///
/// Leaves `raw_pos_ms` untouched when not `Playing`, when `playback_rate` is
/// missing/non-positive, when `last_updated_ms` is missing/zero, when the
/// epochs do not match, or when the sample is older than
/// [`MAX_EXTRAPOLATION_AGE_MS`]. Negative age (small clock skew) clamps to
/// `0.0`.
fn extrapolate_position_ms(
    raw_pos_ms: f64,
    state: PlaybackState,
    last_updated_ms: Option<f64>,
    playback_rate: Option<f64>,
    now_unix_ms: f64,
) -> f64 {
    if state != PlaybackState::Playing {
        return raw_pos_ms;
    }
    let Some(rate) = playback_rate.filter(|r| r.is_finite() && *r > 0.0) else {
        return raw_pos_ms;
    };
    let Some(updated_ms) = last_updated_ms.filter(|t| t.is_finite() && *t > 0.0) else {
        return raw_pos_ms;
    };
    if !same_unix_epoch(now_unix_ms, updated_ms) {
        return raw_pos_ms;
    }
    let raw_age = now_unix_ms - updated_ms;
    if raw_age >= MAX_EXTRAPOLATION_AGE_MS {
        return raw_pos_ms;
    }
    let age_ms = raw_age.clamp(0.0, MAX_EXTRAPOLATION_AGE_MS);
    raw_pos_ms + age_ms * rate
}

/// FILETIME is 100 ns ticks since 1601-01-01; `LastUpdatedTime` hands one out.
fn unix_ms(time: DateTime) -> f64 {
    (i128::from(time.UniversalTime) - 116_444_736_000_000_000) as f64 / 10_000.0
}

/// When the player last published this timeline, in Unix ms. `None` means it
/// did not say, which the clock treats as uncertain rather than stale.
fn last_updated(timeline: Option<&TimelineProperties>) -> Option<f64> {
    timeline
        .and_then(|t| t.LastUpdatedTime().ok())
        .filter(|t| t.UniversalTime != 0)
        .map(unix_ms)
}

impl SmtcSource {
    pub fn observe(&mut self) -> (Snapshot, Observation) {
        let (snapshot, observation) = self.read(true);
        (snapshot, observation.expect("capture requested"))
    }

    fn read(&mut self, capture: bool) -> (Snapshot, Option<Observation>) {
        let Some(session) = self.session() else {
            self.last = Snapshot::default();
            return (
                self.last.clone(),
                capture.then(|| Observation {
                    seq: 0,
                    t_mono_ms: 0.0,
                    source: String::new(),
                    session_id: String::new(),
                    status: "Idle".into(),
                    position_ms: f64::NAN,
                    start_time_ms: f64::NAN,
                    end_time_ms: f64::NAN,
                    last_updated_ms: None,
                    playback_rate: None,
                    title: String::new(),
                    artist: String::new(),
                    album: String::new(),
                }),
            );
        };

        // State before timeline, so the two describe the same moment: the other
        // order can pair a fresh position with a state that predates it.
        let info = session.GetPlaybackInfo().ok();
        let status = info.as_ref().and_then(|info| info.PlaybackStatus().ok());
        let state = status.map_or(PlaybackState::Idle, state_of);

        // A live stream has no end, and its timeline can even report the end
        // before the start, which makes the span negative. Downstream reads a
        // zero duration as "unknown", so never hand it a negative one.
        let timeline = session.GetTimelineProperties().ok();
        let position = timeline
            .as_ref()
            .and_then(|t| t.Position().ok())
            .map(|d| d.Duration as f64 / 10_000.0);
        let end = timeline
            .as_ref()
            .and_then(|t| t.EndTime().ok())
            .map(|d| d.Duration as f64 / 10_000.0);
        let position_ms = position.unwrap_or(0.0).max(0.0);
        let end_ms = end.unwrap_or(0.0).max(0.0);
        // When the player says it published this timeline. This is ordering
        // evidence, not freshness: an old timestamp does not imply a stale
        // position, and a new one does not prove playback restarted.
        let published = last_updated(timeline.as_ref());
        let playback_rate = info
            .as_ref()
            .and_then(|i| i.PlaybackRate().ok())
            .and_then(|rate| rate.Value().ok())
            .filter(|rate| rate.is_finite());
        let now_unix_ms = utc_now_ms();
        let extrapolated_position_ms = {
            let ms =
                extrapolate_position_ms(position_ms, state, published, playback_rate, now_unix_ms);
            // A stale sample must never claim a position past a known end.
            if end_ms > 0.0 {
                ms.min(end_ms)
            } else {
                ms
            }
        };
        // One line per published timestamp, not per poll: how far the SMTC
        // sample has been carried past its own five-second horizon.
        if state == PlaybackState::Playing {
            if let Some(updated) = published.filter(|_| self.traced_age != published) {
                let age = now_unix_ms - updated;
                if age > 5_000.0 {
                    self.traced_age = Some(updated);
                    crate::trace(&format!(
                        "smtc extrapolation age={age:.0}ms raw={position_ms:.0} -> {extrapolated_position_ms:.0}"
                    ));
                }
            }
        }

        let mut fetched = None;
        let (title, artist, album) = match session
            .TryGetMediaPropertiesAsync()
            .and_then(|op| op.join())
        {
            Ok(props) => {
                let triple = (
                    hstring_to_string(props.Title()),
                    hstring_to_string(props.Artist()),
                    hstring_to_string(props.AlbumTitle()),
                );
                // Only the reference is taken here; opening the stream and
                // decoding the bitmap is a cross-process round trip and runs
                // in `artwork()`, after the lyric request is dispatched.
                self.pending_thumb = props.Thumbnail().ok();
                fetched = Some(props);
                triple
            }
            Err(_) => {
                // Media properties can lag the session by a moment on track
                // change; keep whatever we had rather than flashing empty.
                let previous = self.last.track.clone().unwrap_or_default();
                (previous.title, previous.artist, previous.album)
            }
        };

        let album_without_track = if capture && title.is_empty() && artist.is_empty() {
            album.clone()
        } else {
            String::new()
        };
        let mut track = if title.is_empty() && artist.is_empty() {
            None
        } else {
            Some(Track {
                title,
                artist,
                album,
                duration_ms: end_ms,
                has_art: false,
            })
        };

        // Follow the cover for this track. A browser updates its metadata
        // before the new thumbnail is ready, so the first read can be nothing
        // or an icon: keep reading on a short, bounded schedule and re-read at
        // once when a thumbnail appears. Any decoded thumbnail is the cover,
        // whatever its size. Decoding is a round trip into another process, so
        // it is left to `artwork()`, which the UI calls after dispatching the
        // lyric request - never on the path that starts a lookup.
        let now = Instant::now();
        let key = track_key(track.as_ref());
        self.cover.begin(&key, now);
        let available = self.pending_thumb.is_some();
        if available && !self.thumb_available {
            self.cover.force_due(now);
        }
        self.thumb_available = available;
        if let Some(track) = track.as_mut() {
            track.has_art = self.cover.art().is_some();
        }

        let source = hstring_to_string(session.SourceAppUserModelId());
        let observation = capture.then(|| {
            use GlobalSystemMediaTransportControlsSessionPlaybackStatus as S;
            let status = match status {
                Some(S::Playing) => "Playing",
                Some(S::Paused) => "Paused",
                Some(S::Stopped) => "Stopped",
                Some(S::Closed) => "Closed",
                Some(S::Changing) => "Changing",
                Some(_) => "Idle",
                None => "",
            };
            let (title, artist, album) = match (fetched.is_some(), &track) {
                (true, Some(track)) => (
                    track.title.clone(),
                    track.artist.clone(),
                    track.album.clone(),
                ),
                (true, None) => (String::new(), String::new(), album_without_track),
                (false, _) => (String::new(), String::new(), String::new()),
            };
            Observation {
                seq: 0,
                t_mono_ms: 0.0,
                source: source.clone(),
                session_id: record::session_id(&source, track.as_ref()),
                status: status.into(),
                position_ms: position.unwrap_or(f64::NAN),
                start_time_ms: timeline
                    .as_ref()
                    .and_then(|t| t.StartTime().ok())
                    .map_or(f64::NAN, |d| d.Duration as f64 / 10_000.0),
                end_time_ms: end.unwrap_or(f64::NAN),
                last_updated_ms: published,
                playback_rate,
                title,
                artist,
                album,
            }
        });
        // Named before `track` and `source` move into the snapshot below.
        let identity = session_id(&source, track.as_ref());
        self.last = Snapshot {
            track,
            state,
            position_ms: extrapolated_position_ms,
            // SMTC has no "the position is live" guarantee: a browser publishes
            // its timeline only when something happens. Claiming otherwise is
            // exactly the bug that froze the bar, so the island keeps its own
            // clock and corrects it from each reading (see PositionClock).
            position_streams: false,
            source,
            // Which session this is, assembled from what was already read for
            // this poll, so that a player which reconnects on the same
            // recording is still recognizable as a different session.
            session: identity,
            // The only ordering evidence SMTC offers. Read on every poll and
            // not just while recording: without it the clock cannot tell a
            // repeated sample from a new one.
            updated_ms: published,
        };
        (self.last.clone(), observation)
    }

    pub fn command(&mut self, command: Command) -> bool {
        let Some(session) = self.session() else {
            return false;
        };
        match command {
            Command::Toggle => session.TryTogglePlayPauseAsync(),
            Command::Next => session.TrySkipNextAsync(),
            Command::Prev => session.TrySkipPreviousAsync(),
            Command::Seek(ms) => {
                session.TryChangePlaybackPositionAsync((ms.max(0.0) * 10_000.0) as i64)
            }
        }
        .and_then(|op| op.join())
        .unwrap_or(false)
    }
}

impl PlaybackSource for SmtcSource {
    fn snapshot(&mut self) -> Snapshot {
        self.read(false).0
    }

    fn toggle_play_pause(&mut self) {
        self.command(Command::Toggle);
    }

    fn next(&mut self) {
        self.command(Command::Next);
    }

    fn previous(&mut self) {
        self.command(Command::Prev);
    }

    fn seek(&mut self, ms: f64) {
        self.command(Command::Seek(ms));
    }

    fn artwork(&mut self) -> Option<&Artwork> {
        // The decode is a cross-process round trip. It runs here, after the UI
        // has already dispatched the lyric request for this track, and only
        // when the tracker says a read is due.
        let now = Instant::now();
        if self.cover.due(now) {
            let fetched = self.pending_thumb.as_ref().and_then(crate::art::fetch);
            self.cover.accept(fetched, now);
        }
        self.cover.art()
    }

    fn artwork_generation(&self) -> u64 {
        self.cover.generation()
    }

    fn artwork_is_real(&self) -> bool {
        self.cover.has_real_cover()
    }

    fn artwork_retry_in(&self) -> Option<Duration> {
        self.cover.retry_in(Instant::now())
    }

    fn name(&self) -> &'static str {
        "smtc"
    }

    fn diagnose(&mut self) -> String {
        let Some(manager) = self.manager() else {
            return "manager=FAILED (WinRT could not create the session manager)".to_string();
        };
        match manager.GetCurrentSession() {
            Ok(session) => format!(
                "manager=ok session=ok app={:?}",
                hstring_to_string(session.SourceAppUserModelId())
            ),
            Err(e) => format!("manager=ok session=NONE ({e})"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use GlobalSystemMediaTransportControlsSessionPlaybackStatus as S;

    #[test]
    fn an_actively_playing_session_wins_over_a_merely_current_one() {
        assert_eq!(first_playing(&[]), None);
        assert_eq!(first_playing(&[false, false]), None);
        assert_eq!(first_playing(&[true, false]), Some(0));
        // A paused tab is listed first but a later one is playing.
        assert_eq!(first_playing(&[false, true]), Some(1));
    }

    #[test]
    fn playback_status_maps_to_our_states() {
        assert_eq!(state_of(S::Playing), PlaybackState::Playing);
        assert_eq!(state_of(S::Paused), PlaybackState::Paused);
        assert_eq!(state_of(S::Stopped), PlaybackState::Stopped);
        assert_eq!(state_of(S::Closed), PlaybackState::Stopped);
        assert_eq!(state_of(S::Changing), PlaybackState::Idle);
        assert_eq!(state_of(S::Opened), PlaybackState::Idle);
    }

    /// An empty title and artist means "no track", not a track with blank text.
    #[test]
    fn empty_properties_are_not_a_track() {
        let title = String::new();
        let artist = String::new();
        let track: Option<Track> = if title.is_empty() && artist.is_empty() {
            None
        } else {
            Some(Track {
                title,
                artist,
                album: String::new(),
                duration_ms: 0.0,
                has_art: false,
            })
        };
        assert!(track.is_none());
    }

    #[test]
    fn extrapolation_fresh_advances_by_age_times_rate() {
        let now = 1_797_678_827_025.7;
        let updated = now - 234.0;
        let out = extrapolate_position_ms(
            30_000.0,
            PlaybackState::Playing,
            Some(updated),
            Some(1.0),
            now,
        );
        assert!((out - 30_234.0).abs() < 1e-6, "got {out}");

        let faster = extrapolate_position_ms(
            30_000.0,
            PlaybackState::Playing,
            Some(updated),
            Some(1.5),
            now,
        );
        assert!((faster - 30_351.0).abs() < 1e-6, "got {faster}");
    }

    #[test]
    fn extrapolation_stale_is_disabled() {
        let now = 1_797_678_832_000.0;
        let exact = now - MAX_EXTRAPOLATION_AGE_MS;
        let older = now - MAX_EXTRAPOLATION_AGE_MS - 1_000.0;
        assert_eq!(
            extrapolate_position_ms(
                30_000.0,
                PlaybackState::Playing,
                Some(exact),
                Some(1.0),
                now
            ),
            30_000.0
        );
        assert_eq!(
            extrapolate_position_ms(
                30_000.0,
                PlaybackState::Playing,
                Some(older),
                Some(1.0),
                now
            ),
            30_000.0
        );
    }

    /// The bug this cap used to cause: five seconds after the last SMTC event
    /// the reported position dropped back to the raw sample, so the island sat
    /// five seconds behind the player while the audio went on.
    #[test]
    fn a_twenty_second_old_sample_still_advances_to_twenty_seconds() {
        let now = 1_797_678_832_000.0;
        let updated = now - 20_000.0;
        let out =
            extrapolate_position_ms(0.0, PlaybackState::Playing, Some(updated), Some(1.0), now);
        assert!(
            (out - 20_000.0).abs() < 1e-6,
            "unchanged timestamp at 20 s must report 20 s, got {out}"
        );
        // Not playing: the same sample stays exactly where the player put it.
        assert_eq!(
            extrapolate_position_ms(0.0, PlaybackState::Paused, Some(updated), Some(1.0), now),
            0.0
        );
    }

    #[test]
    fn extrapolation_paused_is_disabled() {
        let now = 1_797_678_827_025.7;
        let updated = now - 234.0;
        assert_eq!(
            extrapolate_position_ms(
                30_000.0,
                PlaybackState::Paused,
                Some(updated),
                Some(1.0),
                now
            ),
            30_000.0
        );
    }

    #[test]
    fn extrapolation_negative_skew_clamps_to_zero() {
        let now = 1_797_678_827_000.0;
        let future = now + 150.0;
        assert_eq!(
            extrapolate_position_ms(
                30_000.0,
                PlaybackState::Playing,
                Some(future),
                Some(1.0),
                now
            ),
            30_000.0
        );
    }

    #[test]
    fn extrapolation_epoch_mismatch_guard_disables_extrapolation() {
        let now_unix_ms = 1_797_678_827_000.0;
        // Raw 1601 FILETIME in ms (~11.6 trillion ms larger than 1970 Unix ms).
        let raw_filetime_ms = now_unix_ms + 11_644_473_600_000.0;
        assert!(!same_unix_epoch(now_unix_ms, raw_filetime_ms));
        assert_eq!(
            extrapolate_position_ms(
                30_000.0,
                PlaybackState::Playing,
                Some(raw_filetime_ms),
                Some(1.0),
                now_unix_ms
            ),
            30_000.0
        );
    }

    #[test]
    fn extrapolation_missing_or_zero_inputs_are_disabled() {
        let now = 1_797_678_827_000.0;
        let updated = now - 200.0;
        assert_eq!(
            extrapolate_position_ms(30_000.0, PlaybackState::Playing, None, Some(1.0), now),
            30_000.0
        );
        assert_eq!(
            extrapolate_position_ms(30_000.0, PlaybackState::Playing, Some(0.0), Some(1.0), now),
            30_000.0
        );
        assert_eq!(
            extrapolate_position_ms(30_000.0, PlaybackState::Playing, Some(updated), None, now),
            30_000.0
        );
        assert_eq!(
            extrapolate_position_ms(
                30_000.0,
                PlaybackState::Playing,
                Some(updated),
                Some(0.0),
                now
            ),
            30_000.0
        );
    }

    #[test]
    fn replay_chrome_trace_pair_produces_single_session_change_and_monotonic_est() {
        use island_core::playback::{Decision, PositionClock};
        use std::time::{Duration, Instant};

        let track = Track {
            title: "Sample Track".into(),
            artist: "Sample Artist".into(),
            album: "Sample Album".into(),
            duration_ms: 210_000.0,
            has_art: false,
        };
        let app = "chrome.exe";
        let base = Instant::now();
        let mut clock = PositionClock::new(base);

        // Seed a prior session so the first trace sample legitimately triggers SessionChanged.
        let prior = Snapshot {
            track: Some(track.clone()),
            state: PlaybackState::Playing,
            position_ms: 20_000.0,
            position_streams: false,
            source: "Spotify.exe".into(),
            session: session_id("Spotify.exe", Some(&track)),
            updated_ms: Some(1_797_678_800_000.0),
        };
        assert_eq!(clock.anchor_explained(&prior, base), Decision::First);

        // Replay fixture from live Chrome/SMTC trace:
        // t=11337.847 status="Playing" position_ms=30643.771 last_updated_ms=1797678826791.7
        // t=11833.645 status="Playing" position_ms=30698.147 last_updated_ms=1797678827053.3
        let t1_mono_ms = 11_337.847;
        let t2_mono_ms = 11_833.645;
        let dt_ms = t2_mono_ms - t1_mono_ms; // 495.798 ms
        let t1 = base + Duration::from_secs_f64(t1_mono_ms / 1000.0);
        let t2 = base + Duration::from_secs_f64(t2_mono_ms / 1000.0);

        let updated1 = 1_797_678_826_791.7;
        let updated2 = 1_797_678_827_053.3;
        let now1_unix_ms = updated1 + 200.0;
        let now2_unix_ms = now1_unix_ms + dt_ms;

        let pos1 = extrapolate_position_ms(
            30_643.771,
            PlaybackState::Playing,
            Some(updated1),
            Some(1.0),
            now1_unix_ms,
        );
        let snap1 = Snapshot {
            track: Some(track.clone()),
            state: PlaybackState::Playing,
            position_ms: pos1,
            position_streams: false,
            source: app.into(),
            session: session_id(app, Some(&track)),
            updated_ms: Some(updated1),
        };
        let d1 = clock.anchor_explained(&snap1, t1);
        let est1 = clock.position_ms(t1);
        let fill1 = est1 / track.duration_ms;

        let pos2 = extrapolate_position_ms(
            30_698.147,
            PlaybackState::Playing,
            Some(updated2),
            Some(1.0),
            now2_unix_ms,
        );
        let snap2 = Snapshot {
            track: Some(track.clone()),
            state: PlaybackState::Playing,
            position_ms: pos2,
            position_streams: false,
            source: app.into(),
            session: session_id(app, Some(&track)),
            updated_ms: Some(updated2),
        };
        let d2 = clock.anchor_explained(&snap2, t2);
        let est2 = clock.position_ms(t2);
        let fill2 = est2 / track.duration_ms;

        let session_changes = [d1, d2]
            .into_iter()
            .filter(|d| *d == Decision::SessionChanged)
            .count();
        assert_eq!(session_changes, 1, "decisions were [{d1:?}, {d2:?}]");
        assert_eq!(d1, Decision::SessionChanged);
        assert_ne!(d2, Decision::SessionChanged);
        assert!(est2 >= est1, "est_ms moved backward: {est1} -> {est2}");
        assert!(fill2 >= fill1, "fill moved backward: {fill1} -> {fill2}");
    }

    #[test]
    fn same_app_different_track_resets_via_track_changed() {
        use island_core::playback::{Decision, PositionClock};
        use std::time::{Duration, Instant};

        let app = "chrome.exe";
        let base = Instant::now();
        let mut clock = PositionClock::new(base);

        let track_a = Track {
            title: "First Song".into(),
            artist: "Artist A".into(),
            album: "Album A".into(),
            duration_ms: 200_000.0,
            has_art: false,
        };
        let track_b = Track {
            title: "Second Song".into(),
            artist: "Artist B".into(),
            album: "Album B".into(),
            duration_ms: 180_000.0,
            has_art: false,
        };

        let snap_a = Snapshot {
            track: Some(track_a.clone()),
            state: PlaybackState::Playing,
            position_ms: 95_000.0,
            position_streams: false,
            source: app.into(),
            session: session_id(app, Some(&track_a)),
            updated_ms: Some(1_797_678_800_000.0),
        };
        assert_eq!(clock.anchor_explained(&snap_a, base), Decision::First);

        let t2 = base + Duration::from_millis(500);
        let snap_b = Snapshot {
            track: Some(track_b.clone()),
            state: PlaybackState::Playing,
            position_ms: 1_200.0,
            position_streams: false,
            source: app.into(),
            session: session_id(app, Some(&track_b)),
            updated_ms: Some(1_797_678_800_500.0),
        };
        // PositionClock compares `session` only for SessionChanged; for the same
        // app switching to a different track, `other_track` fires TrackChanged,
        // which calls `self.start(...)` and resets the anchor to the new track.
        assert_eq!(clock.anchor_explained(&snap_b, t2), Decision::TrackChanged);
        assert!((clock.position_ms(t2) - 1_200.0).abs() < 1e-6);
    }

    /// Spotify -> YouTube -> Spotify: returning to a Playing session must be a
    /// clean SessionChanged that adopts the player's own position at once,
    /// instead of carrying the estimate built while the other app was in front.
    #[test]
    fn returning_to_a_playing_spotify_session_resets_the_clock_without_lag() {
        use island_core::playback::{Decision, PositionClock};
        use std::time::{Duration, Instant};

        let track = Track {
            title: "Some Song".into(),
            artist: "Some Artist".into(),
            album: "Some Album".into(),
            duration_ms: 200_000.0,
            has_art: false,
        };
        let snap = |app: &str, position_ms, updated_ms| Snapshot {
            track: Some(track.clone()),
            state: PlaybackState::Playing,
            position_ms,
            position_streams: false,
            source: app.into(),
            session: session_id(app, Some(&track)),
            updated_ms: Some(updated_ms),
        };
        let base = Instant::now();
        let mut clock = PositionClock::new(base);
        let spotify = snap("Spotify.exe", 30_000.0, 1_797_678_800_000.0);
        assert_eq!(clock.anchor_explained(&spotify, base), Decision::First);
        let t1 = base + Duration::from_secs(2);
        assert!((clock.position_ms(t1) - 32_000.0).abs() < 1.0);

        let youtube = snap("chrome.exe", 5_000.0, 1_797_678_802_000.0);
        assert_eq!(
            clock.anchor_explained(&youtube, t1),
            Decision::SessionChanged
        );
        assert!((clock.position_ms(t1) - 5_000.0).abs() < 1.0);

        let back = snap("Spotify.exe", 34_000.0, 1_797_678_804_000.0);
        let t2 = base + Duration::from_secs(4);
        assert_eq!(clock.anchor_explained(&back, t2), Decision::SessionChanged);
        assert!(
            (clock.position_ms(t2) - 34_000.0).abs() < 1.0,
            "the returning session's position must replace the stale estimate"
        );
    }

    fn cover(w: u32, h: u32, px: u32) -> Artwork {
        Artwork {
            width: w,
            height: h,
            pixels: vec![px; (w * h) as usize],
        }
    }

    /// Two distinct recordings with the same title and artist must not share
    /// a cover cache entry: the album or the length separates them.
    #[test]
    fn the_track_key_tells_apart_recordings_with_the_same_names() {
        let base = Track {
            title: "Same Song".into(),
            artist: "Same Artist".into(),
            album: "Album".into(),
            duration_ms: 193_000.0,
            has_art: false,
        };
        let mut live = base.clone();
        live.album = "Live".into();
        let mut album_cut = base.clone();
        album_cut.duration_ms = 220_000.0;
        assert_ne!(track_key(Some(&base)), track_key(Some(&live)));
        assert_ne!(track_key(Some(&base)), track_key(Some(&album_cut)));
        // Sub-second jitter is the same recording; no track is the empty key.
        let mut jitter = base.clone();
        jitter.duration_ms = 193_400.0;
        assert_eq!(track_key(Some(&base)), track_key(Some(&jitter)));
        assert_eq!(track_key(None), "");
    }

    /// The reported bug: a 150x83 Chrome/YouTube thumbnail is a real cover.
    /// It must reach the D3D handoff as soon as it is decoded, and a later
    /// replacement must move the generation again.
    #[test]
    fn a_150_by_83_thumbnail_reaches_the_shader() {
        let t0 = Instant::now();
        let mut tracker = CoverTracker::default();
        let cell = crate::d3d::ArtCell::new();

        tracker.begin("song|artist", t0);
        assert!(tracker.due(t0), "a new track reads the thumbnail at once");
        // Poll 1: metadata is there, no thumbnail yet.
        tracker.accept(None, t0);
        assert!(tracker.art().is_none());
        assert!(!tracker.has_real_cover());
        assert!(
            cell.load_if_newer(0).is_none(),
            "nothing to hand the shader yet"
        );

        // Poll 2: Chrome's 16:9 cover. Small is not a placeholder.
        let small = cover(150, 83, 0xFF11_2233);
        tracker.accept(Some(small.clone()), t0 + Duration::from_millis(300));
        assert_eq!(tracker.art(), Some(&small));
        assert!(
            tracker.has_real_cover(),
            "any decoded thumbnail is the track's art"
        );
        cell.store(tracker.art().cloned());
        let (generation, art) = cell.load_if_newer(0).expect("a new ArtCell generation");
        assert!(generation > 0);
        assert_eq!(art.as_deref(), Some(&small));

        // Poll 3: the player replaces the thumbnail, same track.
        let replaced = cover(150, 83, 0xFFAA_3311);
        tracker.accept(Some(replaced.clone()), t0 + Duration::from_millis(800));
        assert_eq!(tracker.art(), Some(&replaced));
        cell.store(tracker.art().cloned());
        let (next, art) = cell
            .load_if_newer(generation)
            .expect("the replacement is a new generation");
        assert!(next > generation);
        assert_eq!(art.as_deref(), Some(&replaced));
    }

    /// An icon fallback carries no decoded thumbnail, so it never reaches the
    /// shader; a 150x83 cover arriving afterwards does, and moves the
    /// generation.
    #[test]
    fn an_icon_fallback_is_not_uploaded_but_a_150_by_83_cover_is() {
        let t0 = Instant::now();
        let mut tracker = CoverTracker::default();
        let cell = crate::d3d::ArtCell::new();

        tracker.begin("song|artist", t0);
        tracker.accept(None, t0);
        assert!(!tracker.has_real_cover());
        assert!(
            cell.load_if_newer(0).is_none(),
            "an app-icon fallback must never be uploaded as album art"
        );
        let before = tracker.generation();

        let cover = cover(150, 83, 0xFF12_3456);
        tracker.accept(Some(cover.clone()), t0 + Duration::from_millis(300));
        assert!(tracker.has_real_cover());
        assert!(tracker.generation() > before, "the cover moves the handoff");
        cell.store(tracker.art().cloned());
        let (_, art) = cell.load_if_newer(0).expect("the cover is handed over");
        assert_eq!(art.as_deref(), Some(&cover));
    }

    /// Switching A -> B -> A must move the handoff every time, even though A's
    /// pixels are the same as before: `begin` drops the remembered hash.
    #[test]
    fn switching_away_and_back_hands_the_cover_over_again() {
        let t0 = Instant::now();
        let mut tracker = CoverTracker::default();
        let cell = crate::d3d::ArtCell::new();
        let a = cover(150, 83, 0xFFFF_0000);
        let b = cover(150, 83, 0xFF00_00FF);
        let mut seen = 0;
        let mut handoff = |tracker: &mut CoverTracker, key: &str, art: &Artwork, at: Instant| {
            tracker.begin(key, at);
            tracker.accept(Some(art.clone()), at);
            cell.store(tracker.art().cloned());
            let (generation, got) = cell
                .load_if_newer(seen)
                .expect("the switch is a new generation");
            seen = generation;
            assert_eq!(got.as_deref(), Some(art), "the shader follows the island");
        };
        handoff(&mut tracker, "a|artist", &a, t0);
        handoff(
            &mut tracker,
            "b|artist",
            &b,
            t0 + Duration::from_millis(500),
        );
        handoff(
            &mut tracker,
            "a|artist",
            &a,
            t0 + Duration::from_millis(1_000),
        );
    }

    /// Two songs on one album can share cover pixels; switching between them
    /// must still move the generation, or the second one would keep the
    /// first's upload (and A -> B -> A would never re-upload A).
    #[test]
    fn two_tracks_with_the_same_cover_pixels_still_move_the_generation() {
        let t0 = Instant::now();
        let mut tracker = CoverTracker::default();
        let shared = cover(150, 83, 0xFFAB_CDEF);
        tracker.begin("a|artist", t0);
        tracker.accept(Some(shared.clone()), t0);
        let first = tracker.generation();
        tracker.begin("b|artist", t0 + Duration::from_millis(100));
        tracker.accept(Some(shared), t0 + Duration::from_millis(100));
        assert!(
            tracker.generation() > first,
            "a track change is a handoff even when the pixels match"
        );
    }

    /// Retrying the same thumbnail must not churn the shader's upload: the
    /// generation only moves when the pixels do.
    #[test]
    fn an_unchanged_thumbnail_does_not_bump_the_generation() {
        let t0 = Instant::now();
        let mut tracker = CoverTracker::default();
        tracker.begin("song|artist", t0);
        let cover = cover(150, 83, 0xFF00_FF00);
        tracker.accept(Some(cover.clone()), t0);
        let settled = tracker.generation();
        tracker.force_due(t0 + Duration::from_secs(1));
        tracker.accept(Some(cover), t0 + Duration::from_secs(1));
        assert_eq!(
            tracker.generation(),
            settled,
            "the same pixels are not a new cover"
        );
    }
}
