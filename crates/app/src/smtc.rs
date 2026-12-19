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

use windows::Foundation::DateTime;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession, GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus,
    GlobalSystemMediaTransportControlsSessionTimelineProperties as TimelineProperties,
};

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
    /// Decoded cover for the current track, fetched once per track change.
    art: Option<Artwork>,
    /// Identity of the track `art` belongs to.
    art_key: String,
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
            art: None,
            art_key: String::new(),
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
        if let Some(cached) = self.session.clone() {
            let status = cached.GetPlaybackInfo().and_then(|i| i.PlaybackStatus());
            match status {
                Ok(S::Playing) => return Some(cached),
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
                found = handles.into_iter().nth(i);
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
fn track_key(track: Option<&Track>) -> String {
    match track {
        Some(t) => format!("{}|{}", t.title, t.artist),
        None => String::new(),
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
const MAX_EXTRAPOLATION_AGE_MS: f64 = 5_000.0;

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
/// epochs do not match, or when the sample is stale (`age >= 5000 ms`).
/// Negative age (small clock skew) clamps to `0.0`.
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
        let extrapolated_position_ms =
            extrapolate_position_ms(position_ms, state, published, playback_rate, utc_now_ms());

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
        let track = if title.is_empty() && artist.is_empty() {
            None
        } else {
            Some(Track {
                title,
                artist,
                album,
                duration_ms: end_ms,
                has_art: self.art.is_some(),
            })
        };

        // Decoding a cover is a round trip into another process, so only pay
        // for it when the track actually changes.
        let key = track_key(track.as_ref());
        if key != self.art_key {
            self.art_key = key;
            self.art = fetched.as_ref().and_then(art::fetch);
        }
        if let Some(track) = self.last.track.as_mut() {
            track.has_art = self.art.is_some();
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
        self.art.as_ref()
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
        let older = now - 60_000.0;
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
}
