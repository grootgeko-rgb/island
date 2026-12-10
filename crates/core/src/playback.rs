//! What island knows about playback, independent of where it came from.
//!
//! Nothing here touches Windows. The point of separating this from the SMTC
//! backend is that the layout, the progress maths and the "nothing playing"
//! states can all be tested without a music player installed, and so a future
//! `librespot` source has a shape to fit.

use std::time::{Duration, Instant};

/// One track's identity and length.
/// A decoded cover, premultiplied BGRA rows in `0xAARRGGBB` words — the same
/// layout the compositor already blits, so drawing one needs no conversion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Artwork {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

impl Artwork {
    /// Nearest sample at normalised coordinates, for scaling into the slot.
    pub fn sample(&self, u: f32, v: f32) -> u32 {
        if self.width == 0 || self.height == 0 || self.pixels.is_empty() {
            return 0;
        }
        let x = ((u.clamp(0.0, 1.0) * self.width as f32) as u32).min(self.width - 1);
        let y = ((v.clamp(0.0, 1.0) * self.height as f32) as u32).min(self.height - 1);
        self.pixels[(y * self.width + x) as usize]
    }

    /// Bilinear sample, so a 300 px cover scaled into a 112 px slot stays
    /// smooth instead of shimmering as the pill morphs.
    pub fn sample_bilinear(&self, u: f32, v: f32) -> u32 {
        if self.width < 2 || self.height < 2 {
            return self.sample(u, v);
        }
        let fx = (u.clamp(0.0, 1.0) * (self.width - 1) as f32).max(0.0);
        let fy = (v.clamp(0.0, 1.0) * (self.height - 1) as f32).max(0.0);
        let x0 = fx.floor() as u32;
        let y0 = fy.floor() as u32;
        let x1 = (x0 + 1).min(self.width - 1);
        let y1 = (y0 + 1).min(self.height - 1);
        let tx = fx - x0 as f32;
        let ty = fy - y0 as f32;
        let at = |x: u32, y: u32| self.pixels[(y * self.width + x) as usize];

        // Interpolate premultiplied channels: correct, and no alpha fringing.
        let mix = |a: f32, b: f32, t: f32| a + (b - a) * t;
        let ch = |word: u32, shift: u32| ((word >> shift) & 0xFF) as f32;
        let (p00, p10, p01, p11) = (at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1));
        let mut out = 0u32;
        for shift in [24u32, 16, 8, 0] {
            let top = mix(ch(p00, shift), ch(p10, shift), tx);
            let bot = mix(ch(p01, shift), ch(p11, shift), tx);
            let val = mix(top, bot, ty).round().clamp(0.0, 255.0) as u32;
            out |= val << shift;
        }
        out
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Track {
    pub title: String,
    pub artist: String,
    pub album: String,
    /// `0` when the source does not know the length.
    pub duration_ms: f64,
    /// Whether the source has artwork we could draw.
    pub has_art: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlaybackState {
    /// No session at all — Spotify is closed.
    #[default]
    Idle,
    Playing,
    Paused,
    Stopped,
}

/// A point-in-time reading. Positions are only valid as of when they were taken,
/// so the caller interpolates rather than polling constantly — which is what
/// keeps the island at 0 % CPU while parked.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub track: Option<Track>,
    pub state: PlaybackState,
    pub position_ms: f64,
    /// Whether the player's clock really runs, or only changes when it is told
    /// to.
    ///
    /// Browsers publish their media timeline through SMTC once per action —
    /// play, pause, seek, track change — and never again while the audio plays.
    /// A position read a minute after pressing play is therefore still the one
    /// from the press, and a scrobble that silently swapped the session can
    /// leave the state reading `Paused` while sound is coming out. Trusting
    /// either literally is what froze the bar and the lyrics. When this is
    /// false the island runs its own clock: see `PositionClock`.
    pub position_streams: bool,
    /// Human-readable origin, shown in diagnostics ("Spotify.exe").
    pub source: String,
}

impl Snapshot {
    pub fn is_playing(&self) -> bool {
        self.state == PlaybackState::Playing
    }

    pub fn has_track(&self) -> bool {
        self.track.is_some()
    }

    /// Position through the track, `0.0..=1.0`, advanced by `elapsed` when
    /// playing so the scrubber moves without another round trip.
    pub fn progress_after(&self, elapsed: Duration) -> f32 {
        let Some(track) = self.track.as_ref() else {
            return 0.0;
        };
        if track.duration_ms <= 0.0 {
            return 0.0;
        }
        let advanced = if self.state == PlaybackState::Playing {
            elapsed.as_secs_f64() * 1000.0
        } else {
            0.0
        };
        let ms = self.position_ms + advanced;
        (ms / track.duration_ms).clamp(0.0, 1.0) as f32
    }

    /// Position in milliseconds, clamped to the track, for a `mm:ss` readout.
    pub fn position_after(&self, elapsed: Duration) -> f64 {
        let Some(track) = self.track.as_ref() else {
            return 0.0;
        };
        let advanced = if self.state == PlaybackState::Playing {
            elapsed.as_secs_f64() * 1000.0
        } else {
            0.0
        };
        (self.position_ms + advanced).clamp(0.0, track.duration_ms.max(0.0))
    }
}

/// The island's own clock for "where in the track are we".
///
/// Every `Snapshot` is an anchor: a position true as of the instant it was read.
/// Windows will not keep that anchor current on its own (see
/// `Snapshot::position_streams`), so the island advances it on the wall clock and
/// corrects it from each reading:
///
/// * The reading names a different track → its timeline has nothing to do
///   with the old one, so the clock starts again from its own position. Without
///   this a track that begins at 0 ms can never overtake a bar left at 2:11.
/// * The player says it is playing, or its position has moved → the clock runs
///   from the newest reading. A live timeline always wins.
/// * The player says it paused → the clock freezes at once, wherever the bar
///   has got to. Pausing must feel instant; a bar that keeps creeping after a
///   pause reads as broken, and freezing costs nothing.
/// * The clock is frozen, but the player now says it is playing at a figure
///   slightly behind the frozen bar → adopt that figure and run. A browser does
///   not advance its timeline while paused, so its resume reading is the
///   position from just before the pause, while the freeze used our own
///   interpolated position. A frozen clock cannot be overtaken, so waiting for
///   the player's figure to catch up would leave the bar stopped for ever.
/// * The player still claims to be paused, but its position has moved anyway →
///   it is playing under a wrong status flag, so run again from that position.
///   This is the case a browser produces when it reaps a media session while
///   the audio keeps going: a frozen status, a frozen timeline, and a pause
///   command that does nothing.
///
/// The clock therefore cannot get stuck merely because a status flag is wrong,
/// and a genuine pause is never mistaken for one: only new movement, or a
/// Playing reading after a freeze, revives it. A stale figure that stays behind
/// the frozen bar while the player still says paused is ignored, so the bar
/// does not creep.
#[derive(Clone, Debug)]
pub struct PositionClock {
    /// Position at the last anchor, in ms.
    anchor_ms: f64,
    /// Wall-clock instant of that anchor.
    anchor_at: Instant,
    /// Whether the wall clock advances the anchor.
    running: bool,
    /// The position of the previous reading, to notice a timeline that moved
    /// while the status flag said it could not.
    previous_ms: Option<f64>,
    /// Consecutive readings that agreed with a frozen clock and kept it
    /// stopped. Bounded, so a permanently stuck `Paused` cannot hold the bar.
    since_freeze: u32,
    /// Whether any reading has been taken yet. The first one has nothing to
    /// compare against, so movement cannot be inferred from it.
    anchored: bool,
    /// The track the anchor belongs to. A reading naming another one describes
    /// a different timeline, whatever position it reports.
    track: Option<TrackSignature>,
}

/// Which track a reading is for, in the terms a player cannot fake: the names
/// it shows and the length it declares. Owned, because the clock outlives the
/// snapshot the reading was taken from.
#[derive(Clone, Debug, PartialEq)]
struct TrackSignature {
    title: String,
    artist: String,
    album: String,
    duration_ms: f64,
}

impl TrackSignature {
    fn of(track: &Track) -> Self {
        Self {
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            duration_ms: track.duration_ms,
        }
    }

    /// Whether this signature already describes the given track. Compared field
    /// by field so that noticing a track is unchanged costs no allocation.
    fn same_as(&self, track: &Track) -> bool {
        self.title == track.title
            && self.artist == track.artist
            && self.album == track.album
            && self.duration_ms == track.duration_ms
    }
}

/// Why the clock handled a reading the way it did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Adopted the first reading.
    First,
    /// Restarted on a different track.
    TrackChanged,
    /// Froze the estimate in place.
    Paused,
    /// Rejected a behind reading while the source claimed to be stopped.
    Held,
    /// Rejected a behind reading while already running.
    BehindIgnored,
    /// Restarted a frozen clock from a behind reading.
    BehindAdopted,
    /// Adopted a reading that caught up to the estimate.
    Adopted,
}

impl PositionClock {
    pub fn new(at: Instant) -> Self {
        Self {
            anchor_ms: 0.0,
            anchor_at: at,
            running: false,
            previous_ms: None,
            since_freeze: 0,
            anchored: false,
            track: None,
        }
    }

    /// Take a fresh reading. `read_at` is when the snapshot was taken, which is
    /// normally a moment before this call, not now.
    pub fn anchor(&mut self, snap: &Snapshot, read_at: Instant) {
        self.anchor_explained(snap, read_at);
    }

    /// Take a reading and report the decision made by the clock.
    pub fn anchor_explained(&mut self, snap: &Snapshot, read_at: Instant) -> Decision {
        let claims_stopped = matches!(snap.state, PlaybackState::Paused | PlaybackState::Stopped);
        // A reading that names a track other than the one the anchor belongs to
        // is a different timeline, so its position cannot be compared with ours.
        let other_track = snap
            .track
            .as_ref()
            .filter(|track| !self.is_track(track))
            .map(TrackSignature::of);

        // The first reading has nothing to compare against, so there is no
        // movement to infer: adopt its position and believe its status flag.
        // Inferring movement from the initial zero anchor made a player that was
        // already paused at launch look like it was running.
        if !self.anchored {
            self.restart(snap, read_at, claims_stopped, other_track);
            return Decision::First;
        }

        // A track change is the same situation, and must be handled before the
        // comparisons below: the new track starts at 0 ms, which is *behind*
        // wherever the old one had got to, so the backwards guard read it as a
        // stale echo of our own position and ignored it for ever. The snapshot
        // still changed track, so the title and cover updated while the bar
        // and the mm:ss stayed on the old track. A new track has no history
        // with the old anchor: adopt the reading whole.
        if other_track.is_some() {
            self.restart(snap, read_at, claims_stopped, other_track);
            return Decision::TrackChanged;
        }

        // Two readings with the same position are a pause. While we are frozen
        // the comparison has to be against the frozen position rather than the
        // last reading: a browser can hand out a stale, unchanging figure from
        // the moment it was reaped, and matching that with itself reads as a
        // pause for ever, which is exactly how the bar and the lyrics froze.
        let reference = if self.running {
            self.previous_ms
        } else {
            Some(self.anchor_ms)
        };
        // A position that moved since the last reading proves the player is
        // running, whatever its status flag says.
        let moved = reference.is_some_and(|prev| (snap.position_ms - prev).abs() >= 1.0);
        self.previous_ms = Some(snap.position_ms);
        // A stale figure only counts as a pause once it has repeated: a single
        // repeat is what every poll looks like the moment a browser stops
        // republishing. This way a permanently stuck pause is still left
        // behind instead of holding the bar.
        let keep_running = !self.running && moved && self.since_freeze < 2;

        if claims_stopped && !moved && !keep_running {
            // Freeze where the bar is, including the whole seconds it has run
            // since the anchor: the player's figure never moved, so it is the
            // one from before the pause and adopting it snaps the bar backwards.
            // A pause must stop the bar, never rewind it.
            self.since_freeze = self.since_freeze.saturating_add(1);
            self.anchor_ms = self.position_ms(read_at);
            self.anchor_at = read_at;
            self.running = false;
            Decision::Paused
        } else if snap.position_ms + 1.0 < self.position_ms(read_at) {
            // The player is now looking further back than we are. While the
            // clock is advancing, that is not evidence about anything: it is
            // often the figure the player held before a seek we already
            // performed, and jumping back onto it is how a seek snaps to the
            // old position a poll later. While the player still claims to be
            // paused, it is the figure from before the freeze, deliberately
            // left behind when we stopped; adopting it would make the bar
            // creep backwards while paused.
            //
            // A frozen clock, though, cannot be overtaken: nothing is moving,
            // so a reading behind it would be ignored for ever. A browser does
            // not advance its timeline while paused, so when it says it is
            // playing again its figure is the pre-pause position, slightly
            // behind the freeze we took from our own interpolation. Adopt it
            // and run, or the bar stays frozen while the state says Playing.
            // A repeat-one restart of the *same* track still looks like this
            // and is left alone: only a different track proves a new timeline.
            if !self.running && !claims_stopped {
                self.anchor_ms = snap.position_ms;
                self.anchor_at = read_at;
                self.running = true;
                self.since_freeze = 0;
                Decision::BehindAdopted
            } else if claims_stopped {
                Decision::Held
            } else {
                Decision::BehindIgnored
            }
        } else {
            self.anchor_ms = snap.position_ms;
            self.anchor_at = read_at;
            self.running = true;
            self.since_freeze = 0;
            Decision::Adopted
        }
    }

    /// Start the clock again from this reading, with no history behind it:
    /// what both a first reading and a different track are. The remembered
    /// track is replaced only when the reading named one, because a reading
    /// without a track says nothing about which track is playing.
    fn restart(
        &mut self,
        snap: &Snapshot,
        read_at: Instant,
        claims_stopped: bool,
        track: Option<TrackSignature>,
    ) {
        self.anchored = true;
        self.anchor_ms = snap.position_ms;
        self.anchor_at = read_at;
        self.running = !claims_stopped;
        self.previous_ms = Some(snap.position_ms);
        self.since_freeze = 0;
        if track.is_some() {
            self.track = track;
        }
    }

    /// Whether the anchor belongs to this track.
    fn is_track(&self, track: &Track) -> bool {
        self.track.as_ref().is_some_and(|mine| mine.same_as(track))
    }

    /// A seek we performed ourselves. The player answers a poll later, and its
    /// answer is often still the old position, so nothing that arrives in the
    /// meantime may undo this.
    ///
    /// `running` is whether the clock was advancing *before* the seek. It must
    /// be passed in rather than assumed: seeking a paused player used to set the
    /// clock running, so the bar crept away from the point that was clicked and
    /// then froze a poll later, roughly half a second past it.
    pub fn jump(&mut self, ms: f64, at: Instant, running: bool) {
        self.anchor_ms = ms;
        self.anchor_at = at;
        self.running = running;
        self.previous_ms = None;
        self.since_freeze = 0;
    }

    /// Whether the clock is advancing on its own. Reported, not guessed.
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Position now.
    pub fn position_ms(&self, now: Instant) -> f64 {
        if !self.running {
            return self.anchor_ms;
        }
        let advanced = now.saturating_duration_since(self.anchor_at).as_secs_f64() * 1000.0;
        self.anchor_ms + advanced
    }

    /// Position now, held inside the track once its length is known.
    pub fn clamped_position_ms(&self, now: Instant, duration_ms: f64) -> f64 {
        let ms = self.position_ms(now);
        if duration_ms > 0.0 {
            ms.min(duration_ms)
        } else {
            ms
        }
    }

    /// Progress through the track, `0.0..=1.0`.
    pub fn progress(&self, now: Instant, duration_ms: f64) -> f32 {
        if duration_ms <= 0.0 {
            return 0.0;
        }
        (self.clamped_position_ms(now, duration_ms) / duration_ms).clamp(0.0, 1.0) as f32
    }
}

/// Anything that can report and control playback.
///
/// Kept deliberately small: the SMTC backend is a controller of another app,
/// while a `librespot` backend would own playback, and both must satisfy this.
pub trait PlaybackSource {
    /// Take a fresh reading. Cheap enough to call a few times a second.
    fn snapshot(&mut self) -> Snapshot;

    fn toggle_play_pause(&mut self);
    fn next(&mut self);
    fn previous(&mut self);

    /// Best-effort seek. Ignored by sources that cannot do it.
    fn seek(&mut self, _ms: f64) {}

    /// Cover art for the current track, if the source has one. Fetched at most
    /// once per track by the source itself, not per frame.
    fn artwork(&mut self) -> Option<&Artwork> {
        None
    }

    /// Name for diagnostics.
    fn name(&self) -> &'static str;

    /// Extra detail for `--print-track`, when a source has something useful to
    /// say about *why* it cannot see playback.
    fn diagnose(&mut self) -> String {
        String::new()
    }
}

/// A fixed, always-readable source: used by `--selftest` so performance numbers
/// and layout checks do not depend on Spotify being open.
pub struct DemoSource {
    pub track: Track,
    pub position_ms: f64,
    pub state: PlaybackState,
    art: Artwork,
}

/// A generated cover, so `--demo` exercises the same path real artwork takes
/// instead of showing the placeholder.
fn demo_cover() -> Artwork {
    const N: u32 = 96;
    let mut pixels = Vec::with_capacity((N * N) as usize);
    for y in 0..N {
        for x in 0..N {
            let u = x as f32 / (N - 1) as f32;
            let v = y as f32 / (N - 1) as f32;
            // Diagonal two-hue wash with a soft vignette: obviously an image,
            // and obviously not a solid colour (which would hide sampling bugs).
            let warm = ((u * 1.3 + v * 0.7) * 3.0).sin() * 0.5 + 0.5;
            let r = (60.0 + 150.0 * warm * (1.0 - v * 0.4)) as u32;
            let g = (40.0 + 90.0 * (1.0 - u) * (1.0 - v * 0.5)) as u32;
            let b = (90.0 + 120.0 * (1.0 - v) * u) as u32;
            pixels.push(0xFF00_0000 | (r.min(255) << 16) | (g.min(255) << 8) | b.min(255));
        }
    }
    Artwork {
        width: N,
        height: N,
        pixels,
    }
}

impl DemoSource {
    pub fn new() -> Self {
        Self {
            track: Track {
                title: "Basement Sessions".to_string(),
                artist: "Karriem Riggins".to_string(),
                album: "Alone Together".to_string(),
                duration_ms: 214_000.0,
                has_art: true,
            },
            position_ms: 82_000.0,
            state: PlaybackState::Playing,
            art: demo_cover(),
        }
    }
}

impl Default for DemoSource {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaybackSource for DemoSource {
    fn artwork(&mut self) -> Option<&Artwork> {
        Some(&self.art)
    }

    fn snapshot(&mut self) -> Snapshot {
        Snapshot {
            track: Some(self.track.clone()),
            state: self.state,
            position_ms: self.position_ms,
            // The demo owns its own position, so it is exact at every reading.
            position_streams: true,
            source: "demo".to_string(),
        }
    }

    fn toggle_play_pause(&mut self) {
        self.state = match self.state {
            PlaybackState::Playing => PlaybackState::Paused,
            _ => PlaybackState::Playing,
        };
    }

    fn next(&mut self) {}

    fn previous(&mut self) {}

    fn seek(&mut self, ms: f64) {
        // Clamped so a demonstration cannot seek past the end.
        self.position_ms = ms.clamp(0.0, self.track.duration_ms);
    }

    fn name(&self) -> &'static str {
        "demo"
    }
}

/// `mm:ss` for a millisecond position.
pub fn clock(ms: f64) -> String {
    let total = (ms / 1000.0).max(0.0) as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bilinear_sampling_keeps_alpha_and_blends_channels() {
        let art = Artwork {
            width: 2,
            height: 2,
            pixels: vec![0xFF00_0000, 0xFFFF_FFFF, 0xFF00_0000, 0xFFFF_FFFF],
        };
        // Left edge opaque black, right edge opaque white.
        assert_eq!(art.sample_bilinear(0.0, 0.5) >> 24, 0xFF, "alpha survives");
        assert_eq!((art.sample_bilinear(1.0, 0.5) >> 16) & 0xFF, 0xFF);
        let mid = art.sample_bilinear(0.5, 0.5);
        assert_eq!(mid >> 24, 0xFF, "alpha must survive interpolation");
        let r = (mid >> 16) & 0xFF;
        assert!((100..=155).contains(&r), "midpoint should be grey, got {r}");
    }

    fn snap(state: PlaybackState, position_ms: f64) -> Snapshot {
        Snapshot {
            track: Some(Track {
                title: "t".into(),
                artist: "a".into(),
                album: "b".into(),
                duration_ms: 200_000.0,
                has_art: false,
            }),
            state,
            position_ms,
            position_streams: true,
            source: "test".into(),
        }
    }

    #[test]
    fn progress_advances_only_while_playing() {
        let playing = snap(PlaybackState::Playing, 0.0);
        assert!((playing.progress_after(Duration::from_secs(20)) - 0.1).abs() < 1e-4);

        let paused = snap(PlaybackState::Paused, 0.0);
        assert_eq!(paused.progress_after(Duration::from_secs(20)), 0.0);
    }

    #[test]
    fn progress_is_clamped_at_the_end() {
        let s = snap(PlaybackState::Playing, 199_000.0);
        assert_eq!(s.progress_after(Duration::from_secs(600)), 1.0);
    }

    #[test]
    fn idle_snapshot_reports_nothing() {
        let s = Snapshot::default();
        assert!(!s.has_track());
        assert_eq!(s.progress_after(Duration::from_secs(5)), 0.0);
        assert_eq!(s.position_after(Duration::from_secs(5)), 0.0);
    }

    #[test]
    fn unknown_duration_does_not_divide_by_zero() {
        let mut s = snap(PlaybackState::Playing, 5_000.0);
        s.track.as_mut().unwrap().duration_ms = 0.0;
        assert_eq!(s.progress_after(Duration::from_secs(5)), 0.0);
    }

    #[test]
    fn position_never_exceeds_the_track() {
        let s = snap(PlaybackState::Playing, 199_500.0);
        assert_eq!(s.position_after(Duration::from_secs(60)), 200_000.0);
    }

    /// Reading a browser's timeline: position is a constant between actions.
    fn browser_snap(state: PlaybackState, position_ms: f64) -> Snapshot {
        let mut s = snap(state, position_ms);
        s.position_streams = false;
        s
    }

    /// The same, for a named track of a given length: what the island sees
    /// either side of a track change in the player.
    fn browser_snap_of(
        title: &str,
        duration_ms: f64,
        state: PlaybackState,
        position_ms: f64,
    ) -> Snapshot {
        let mut s = browser_snap(state, position_ms);
        let track = s.track.as_mut().expect("a test snapshot has a track");
        track.title = title.to_string();
        track.duration_ms = duration_ms;
        s
    }

    #[test]
    fn explained_clock_reports_first_reading_and_track_change() {
        let at = Instant::now();
        let mut clock = PositionClock::new(at);
        assert_eq!(
            clock.anchor_explained(&browser_snap(PlaybackState::Playing, 5_000.0), at),
            Decision::First
        );
        assert_eq!(
            clock.anchor_explained(
                &browser_snap_of("next", 200_000.0, PlaybackState::Playing, 0.0),
                at + Duration::from_secs(1),
            ),
            Decision::TrackChanged
        );
    }

    #[test]
    fn explained_clock_distinguishes_holding_and_resuming() {
        let start = Instant::now();
        let mut clock = PositionClock::new(start);
        let playing = browser_snap(PlaybackState::Playing, 40_000.0);
        let paused = browser_snap(PlaybackState::Paused, 40_000.0);
        clock.anchor(&playing, start);
        assert_eq!(
            clock.anchor_explained(&playing, start + Duration::from_secs(1)),
            Decision::BehindIgnored
        );
        assert_eq!(
            clock.anchor_explained(&paused, start + Duration::from_secs(2)),
            Decision::Paused
        );
        assert_eq!(
            clock.anchor_explained(&paused, start + Duration::from_secs(3)),
            Decision::Held
        );
        assert_eq!(
            clock.anchor_explained(&playing, start + Duration::from_secs(4)),
            Decision::BehindAdopted
        );
    }

    /// The bug this clock exists for: a timeline that never moves on its own
    /// must still advance the bar and the lyrics while the audio plays.
    #[test]
    fn the_clock_advances_a_timeline_that_never_moves() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        clock.anchor(&browser_snap(PlaybackState::Playing, 90_671.0), t0);

        let later = t0 + Duration::from_secs(10);
        let ms = clock.position_ms(later);
        assert!((ms - 100_671.0).abs() < 1.0, "the bar must move, got {ms}");
        assert!(clock.is_running());
    }

    /// Pausing freezes the bar where the user sees it: the player reports the
    /// figure it held before the pause, which never moved, so adopting it would
    /// snap the bar backwards.
    #[test]
    fn a_pause_freezes_the_bar_where_it_is() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        clock.anchor(&browser_snap(PlaybackState::Playing, 40_000.0), t0);
        let t1 = t0 + Duration::from_secs(2);
        assert!((clock.position_ms(t1) - 42_000.0).abs() < 1.0, "sanity");

        clock.anchor(&browser_snap(PlaybackState::Paused, 40_000.0), t1);
        assert!(!clock.is_running());
        assert_eq!(clock.position_ms(t1 + Duration::from_secs(30)), 42_000.0);
    }

    /// The reported bug: paused in the island, resumed in Chrome. The browser
    /// never advanced its paused timeline, so its Playing reading is still the
    /// pre-pause position, behind the freeze taken by the island. A frozen
    /// clock cannot be overtaken, so that reading must restart it.
    #[test]
    fn resuming_elsewhere_restarts_a_frozen_clock() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        clock.anchor(&browser_snap(PlaybackState::Playing, 40_000.0), t0);

        let paused_at = t0 + Duration::from_secs(2);
        clock.anchor(&browser_snap(PlaybackState::Paused, 40_000.0), paused_at);
        assert!(!clock.is_running(), "the pause stops the clock");
        assert_eq!(
            clock.position_ms(paused_at),
            42_000.0,
            "the freeze keeps the bar where it had got to"
        );

        let resumed_at = t0 + Duration::from_secs(10);
        clock.anchor(&browser_snap(PlaybackState::Playing, 40_000.0), resumed_at);
        assert!(
            clock.is_running(),
            "a Playing reading must restart the clock"
        );
        assert_eq!(
            clock.position_ms(resumed_at),
            40_000.0,
            "the browser's own resume figure must be adopted"
        );

        let later = t0 + Duration::from_secs(12);
        assert_eq!(
            clock.position_ms(later),
            42_000.0,
            "the clock must advance from the adopted figure"
        );
    }

    /// The other side of the same rule: a browser's stale Paused figure behind
    /// the frozen bar is the pre-pause position, not movement, and must never
    /// start the clock or drag the bar back towards it.
    #[test]
    fn a_still_reading_does_not_revive_a_pause() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        clock.anchor(&browser_snap(PlaybackState::Playing, 40_000.0), t0);

        let paused_at = t0 + Duration::from_secs(2);
        clock.anchor(&browser_snap(PlaybackState::Paused, 40_000.0), paused_at);
        assert!(!clock.is_running(), "the pause stops the clock");

        for i in 1..=5u64 {
            let at = paused_at + Duration::from_secs(i * 2);
            clock.anchor(&browser_snap(PlaybackState::Paused, 40_000.0), at);
            assert!(
                !clock.is_running(),
                "a stale Paused reading must not revive the clock"
            );
            assert_eq!(
                clock.position_ms(at + Duration::from_secs(1)),
                42_000.0,
                "the bar must not creep while paused"
            );
        }
    }

    /// The live failure: Chrome reports a position that never advances again
    /// while its audio does, so the timeline is constant from one poll to the
    /// next. That is the same evidence a pause gives, so the clock freezes
    /// once — and must then be left behind by any reading that shows new
    /// movement, instead of being re-frozen against itself for ever.
    #[test]
    fn a_stuck_pause_cannot_hold_the_bar_for_ever() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        let mut frozen = browser_snap(PlaybackState::Paused, 40_000.0);
        frozen.track.as_mut().unwrap().duration_ms = 200_000.0;
        let dur = 200_000.0;

        // Twelve polls of a session whose figure never changes again.
        for i in 0..12u64 {
            let at = t0 + Duration::from_millis(i * 500);
            clock.anchor(&frozen, at);
        }

        // Then the player starts publishing a moving figure again.
        let mut p1 = None;
        for i in 0..6u64 {
            let at = t0 + Duration::from_secs(6) + Duration::from_millis(i * 500);
            let mut moved = frozen.clone();
            moved.position_ms = 41_000.0 + i as f64 * 500.0;
            moved.state = PlaybackState::Playing;
            clock.anchor(&moved, at);
            assert!(clock.is_running(), "moving readings must revive the clock");
            let p = clock.progress(at + Duration::from_millis(250), dur);
            if let Some(q) = p1 {
                assert!(p > q, "the bar must keep advancing: {q} then {p}");
            }
            p1 = Some(p);
        }
    }

    /// The timeline wins whenever it is at least where we are, and always when
    /// it has moved: a seek, a track change, a player finally publishing.
    #[test]
    fn a_live_timeline_corrects_the_clock() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        clock.anchor(&browser_snap(PlaybackState::Playing, 1_000.0), t0);
        let t1 = t0 + Duration::from_secs(5);
        assert!(clock.position_ms(t1) > 5_000.0);

        // Behind us but with nowhere else to go, held to account by its own
        // direction of travel: still running, never backwards.
        clock.anchor(&browser_snap(PlaybackState::Playing, 3_000.0), t1);
        assert!(clock.position_ms(t1) > 5_000.0);

        // Ahead of us: adopt it, because a forward jump is always real.
        clock.anchor(&browser_snap(PlaybackState::Playing, 120_000.0), t1);
        assert_eq!(clock.position_ms(t1), 120_000.0);
    }

    /// A player whose status flag is stuck on Paused while its audio keeps
    /// going: the first freeze stops the bar, and the next position that moves
    /// proves the flag wrong and starts it again.
    #[test]
    fn a_paused_flag_with_a_moving_position_does_not_lock_the_bar() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        clock.anchor(&browser_snap(PlaybackState::Playing, 90_671.0), t0);
        clock.anchor(
            &browser_snap(PlaybackState::Paused, 90_671.0),
            t0 + Duration::from_secs(1),
        );
        assert!(!clock.is_running(), "a paused flag freezes the bar");

        // Later the player publishes a newer position, still with the wrong
        // flag: movement is proof it is playing.
        let t1 = t0 + Duration::from_secs(4);
        clock.anchor(&browser_snap(PlaybackState::Paused, 98_000.0), t1);
        assert!(clock.is_running(), "a moving position means it is playing");
        let ms = clock.position_ms(t1 + Duration::from_secs(4));
        assert!(
            (ms - 102_000.0).abs() < 1.0,
            "the bar must resume, got {ms}"
        );
    }

    /// The live bug, as the user lived it: paused at 2:11, the player is told to
    /// play something else and starts it from 0:01. The title and cover changed,
    /// so the island knew about the new track, but the bar and the mm:ss stayed
    /// at 2:11 (or were drawn against the new length) for ever: the new track's
    /// reading is *behind* the old anchor, so it was taken for a stale echo.
    #[test]
    fn a_paused_bar_follows_the_next_track() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        clock.anchor(
            &browser_snap_of("first", 214_000.0, PlaybackState::Paused, 131_000.0),
            t0,
        );
        assert!(!clock.is_running(), "a pause stops the bar where it is");

        // Three seconds later the player is on the next track, already at 0:01.
        let t1 = t0 + Duration::from_secs(3);
        clock.anchor(
            &browser_snap_of("second", 200_000.0, PlaybackState::Playing, 1_000.0),
            t1,
        );

        let p = clock.progress(t1, 200_000.0);
        assert!(
            (p - 0.005).abs() < 1e-3,
            "the bar must start the new track at 0:01, got {p}"
        );
        assert!(clock.is_running(), "the new track is playing");
        let later = clock.position_ms(t1 + Duration::from_secs(1));
        assert!(
            (later - 2_000.0).abs() < 1.0,
            "and must advance with it, got {later}"
        );
    }

    /// The same change, but the player is paused on the new track: its own
    /// position wins just the same, and the clock stays stopped.
    #[test]
    fn a_track_change_while_paused_adopts_the_new_track_position() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        clock.anchor(
            &browser_snap_of("first", 214_000.0, PlaybackState::Paused, 131_000.0),
            t0,
        );

        let t1 = t0 + Duration::from_secs(3);
        clock.anchor(
            &browser_snap_of("second", 200_000.0, PlaybackState::Paused, 4_000.0),
            t1,
        );

        assert_eq!(
            clock.position_ms(t1),
            4_000.0,
            "the new track's own position must be adopted, not the old 2:11"
        );
        assert!(
            !clock.is_running(),
            "a paused reading leaves the bar stopped"
        );
        assert_eq!(clock.position_ms(t1 + Duration::from_secs(10)), 4_000.0);
    }

    /// The escape hatch above must not become a way for a stale figure to undo
    /// a seek: on the *same* track, a reading still at the old position is
    /// ignored exactly as it was before.
    #[test]
    fn the_old_track_position_is_still_ignored_after_a_seek() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        clock.anchor(&browser_snap(PlaybackState::Playing, 0.0), t0);
        let seek_at = t0 + Duration::from_secs(60);
        clock.jump(74_000.0, seek_at, true);

        // Two polls of the player still answering with the position from
        // before the seek. Twice, because a single repeat is also what every
        // poll looks like the moment a browser stops republishing.
        let t1 = seek_at + Duration::from_secs(2);
        clock.anchor(&browser_snap(PlaybackState::Playing, 0.0), t1);
        clock.anchor(&browser_snap(PlaybackState::Playing, 0.0), t1);

        let ms = clock.position_ms(t1);
        assert!(
            (ms - 76_000.0).abs() < 1.0,
            "the stale figure must not undo the seek, got {ms}"
        );
        assert!(clock.is_running(), "and the bar keeps moving from the seek");
    }

    /// Our own seek must take effect immediately, and must not be undone by
    /// the player's next answer, which can still be the position from before
    /// it. That is how a seek used to snap back a poll later.
    #[test]
    fn a_seek_we_made_is_adopted_at_once() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        // Wound forward the way the app would: playing for a while first, so
        // our clock has run past any figure the player still holds.
        clock.anchor(&browser_snap(PlaybackState::Playing, 0.0), t0);
        let seek_at = t0 + Duration::from_secs(60);
        clock.jump(74_000.0, seek_at, true);
        assert_eq!(clock.position_ms(seek_at), 74_000.0);
        let t1 = seek_at + Duration::from_secs(2);
        assert!(
            (clock.position_ms(t1) - 76_000.0).abs() < 1.0,
            "seeking resumes playback"
        );

        // The stale answer arrives.
        clock.anchor(&browser_snap(PlaybackState::Playing, 0.0), t0);
        assert!(
            (clock.position_ms(t1) - 76_000.0).abs() < 1.0,
            "the seek must survive it"
        );

        // A reading at least as far along as we are finally agrees with us.
        clock.anchor(&browser_snap(PlaybackState::Playing, 80_000.0), t1);
        assert_eq!(clock.position_ms(t1), 80_000.0);
    }

    /// Seeking a paused player must leave the bar exactly where it was put.
    /// The seek used to start the clock unconditionally, so the bar crept for a
    /// poll and then froze about half a second past the point that was clicked.
    #[test]
    fn seeking_a_paused_track_does_not_start_the_clock() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        clock.anchor(&browser_snap(PlaybackState::Paused, 40_000.0), t0);
        assert!(!clock.is_running(), "a paused reading stops the clock");

        let seek_at = t0 + Duration::from_secs(1);
        clock.jump(120_000.0, seek_at, false);
        assert!(
            !clock.is_running(),
            "a paused seek must not start the clock"
        );
        assert_eq!(
            clock.position_ms(seek_at + Duration::from_secs(5)),
            120_000.0,
            "the bar must stay on the seek, not drift off it"
        );
    }

    #[test]
    fn progress_and_clamping_agree_with_the_track() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        clock.anchor(&browser_snap(PlaybackState::Playing, 150_000.0), t0);
        let t1 = t0 + Duration::from_secs(60);
        // A 176 s track played from 150 s is over, not 210 s long.
        assert!((clock.clamped_position_ms(t1, 176_000.0) - 176_000.0).abs() < 1.0);
        assert_eq!(clock.progress(t1, 176_000.0), 1.0);
        assert_eq!(
            clock.progress(t0, 0.0),
            0.0,
            "unknown length has no progress"
        );
        assert!((clock.progress(t0, 300_000.0) - 0.5).abs() < 1e-4);
    }

    #[test]
    fn clock_formats_minutes_and_seconds() {
        assert_eq!(clock(0.0), "0:00");
        assert_eq!(clock(9_000.0), "0:09");
        assert_eq!(clock(61_000.0), "1:01");
        assert_eq!(clock(600_000.0), "10:00");
        assert_eq!(clock(-5.0), "0:00");
    }

    #[test]
    fn demo_source_toggles() {
        let mut d = DemoSource::new();
        assert_eq!(d.snapshot().state, PlaybackState::Playing);
        d.toggle_play_pause();
        assert_eq!(d.snapshot().state, PlaybackState::Paused);
        d.toggle_play_pause();
        assert_eq!(d.snapshot().state, PlaybackState::Playing);
    }
}
