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
/// what the handle does expose — and all three are already read for the
/// reading itself, so naming a session costs no extra round trip into another
/// process:
///
/// * the app it belongs to,
/// * when the player last published its timeline,
/// * the recording's own identity (title, artist, album, length).
///
/// The published timestamp is the important part for `session`: a reconnect, a
/// reopened tab or a restarted player all begin with a freshly published
/// timeline, whereas the same session merely answering again reports the one it
/// already published. Two sessions that agree on every part are
/// indistinguishable to SMTC, and to the clock they are the same session.
///
/// `attempt` is narrower on purpose. It is the recording alone, so a new track
/// or the same one started again is a new attempt — but nothing about a restart
/// that keeps the same names *and* length is visible here, and such a restart
/// will be judged by position like any other reading.
fn session_id(app: &str, published_ms: Option<f64>, track: Option<&Track>) -> Option<SessionId> {
    if app.is_empty() {
        return None;
    }
    let track = track?;
    Some(SessionId {
        session: format!("{app}|{}", published_ms.map_or(0.0, |ms| ms.round())),
        attempt: format!(
            "{}|{}|{}|{:.0}",
            track.title, track.artist, track.album, track.duration_ms
        ),
    })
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
                playback_rate: info
                    .as_ref()
                    .and_then(|i| i.PlaybackRate().ok())
                    .and_then(|rate| rate.Value().ok())
                    .filter(|rate| rate.is_finite()),
                title,
                artist,
                album,
            }
        });
        // Named before `track` and `source` move into the snapshot below.
        let identity = session_id(&source, published, track.as_ref());
        self.last = Snapshot {
            track,
            state,
            position_ms,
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
}
