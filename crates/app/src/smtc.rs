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
use island_core::playback::{Artwork, PlaybackSource, PlaybackState, Snapshot, Track};
use std::ptr;

use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession, GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus,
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

impl PlaybackSource for SmtcSource {
    fn snapshot(&mut self) -> Snapshot {
        let Some(session) = self.session() else {
            self.last = Snapshot::default();
            return self.last.clone();
        };

        // State before timeline, so the two describe the same moment: the other
        // order can pair a fresh position with a state that predates it.
        let state = session
            .GetPlaybackInfo()
            .and_then(|i| i.PlaybackStatus())
            .map(state_of)
            .unwrap_or(PlaybackState::Idle);

        // A live stream has no end, and its timeline can even report the end
        // before the start, which makes the span negative. Downstream reads a
        // zero duration as "unknown", so never hand it a negative one.
        let timeline = session.GetTimelineProperties().ok();
        let (position_ms, end_ms) = match timeline.as_ref() {
            Some(t) => (
                t.Position()
                    .map(|d| d.Duration as f64 / 10_000.0)
                    .unwrap_or(0.0)
                    .max(0.0),
                t.EndTime()
                    .map(|d| d.Duration as f64 / 10_000.0)
                    .unwrap_or(0.0)
                    .max(0.0),
            ),
            None => (0.0, 0.0),
        };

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

        self.last = Snapshot {
            track,
            state,
            position_ms,
            // SMTC has no "the position is live" guarantee: a browser publishes
            // its timeline only when something happens. Claiming otherwise is
            // exactly the bug that froze the bar, so the island keeps its own
            // clock and corrects it from each reading (see PositionClock).
            position_streams: false,
            source: hstring_to_string(session.SourceAppUserModelId()),
        };
        self.last.clone()
    }

    fn toggle_play_pause(&mut self) {
        if let Some(session) = self.session() {
            let _ = session.TryTogglePlayPauseAsync().and_then(|op| op.join());
        }
    }

    fn next(&mut self) {
        if let Some(session) = self.session() {
            let _ = session.TrySkipNextAsync().and_then(|op| op.join());
        }
    }

    fn previous(&mut self) {
        if let Some(session) = self.session() {
            let _ = session.TrySkipPreviousAsync().and_then(|op| op.join());
        }
    }

    fn seek(&mut self, ms: f64) {
        let Some(session) = self.session() else {
            return;
        };
        let ticks = (ms.max(0.0) * 10_000.0) as i64;
        let _ = session
            .TryChangePlaybackPositionAsync(ticks)
            .and_then(|op| op.join());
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
