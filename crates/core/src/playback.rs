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
    /// Identity of the media session this reading came from, if the source can
    /// name one, and of the playback attempt inside it.
    ///
    /// A player that closes and reopens arrives as a *new* session, and the new
    /// session's timeline has nothing to do with the old one's: its first
    /// figure must be believed even when it is behind our estimate, and our own
    /// pending seek must not be held against it. Track metadata cannot establish
    /// this, because a reconnect can come back on the same recording.
    ///
    /// `None` means the source cannot tell, which is not the same as "the same
    /// session": readings without a session are judged the way they always were.
    pub session: Option<SessionId>,
    /// When the player last published this timeline, in Unix milliseconds
    /// (`TimelineProperties.LastUpdatedTime`).
    ///
    /// This is the only ordering evidence a source offers. A repeat or an older
    /// value carries no new information and must leave the anchor alone; see
    /// `PositionClock`. `None` when the player did not say, which is uncertain
    /// rather than stale: such a reading is judged on its position alone.
    pub updated_ms: Option<f64>,
}

/// Which media session a reading belongs to, and which playback attempt inside
/// it.
///
/// Two parts because the two answer different questions, and a source may know
/// one without the other: `session` says whether this is the same player
/// connection as before, `attempt` whether the player has moved on to a new
/// timeline within it (a new track, or the same one restarted).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionId {
    /// Names the connection: an app id plus a stable per-session token.
    pub session: String,
    /// Names the playback attempt inside that connection.
    pub attempt: String,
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
///
/// Three bounds keep those heuristics from outliving their evidence:
///
/// * **A seek of our own is a pending fact, not a permanent rule.** After a
///   seek the player answers for a poll or two from the position it held
///   before, so a behind reading from the same session is our own echo.
///   That is only true while the seek is pending, in the session that issued
///   it: the guard expires (`SEEK_ECHO_MS`) and is cleared by a session change,
///   a track change, and an answer that agrees with the seek. A backward seek
///   the *listener* makes is then adopted, which is the common case.
/// * **An older or repeated timeline says nothing.** Within a frame of the same
///   session, a reading whose published timestamp is not newer than the last
///   one we accepted carries no new information, so it leaves the anchor
///   alone → whichever position it repeats, and whatever state it claims.
///   Status and metadata are still applied: a pause can arrive with a frozen
///   timestamp, and that is exactly when the pause must be taken.
/// * **The end of the track is a known position.** The estimate is held at a
///   positive duration instead of running past it, and only evidence moves it:
///   a reported wrap, a reading that explicitly agrees with the end, or a
///   track change.
/// * **A large backward jump is believed only when it persists.** One fresh
///   poll can be noise, or a command the player has not applied yet, so a
///   figure more than 2.5 s behind is held until three distinct fresh polls
///   agree. A small jump is within the clock's own error
///   and is taken at once; a fresh landing at the start is an explicit seek to
///   the beginning and also wins at once.
///
/// A timestamp the player did not send, or sent backwards within a frame, is
/// uncertain: such a reading is judged on its position, as before, rather than
/// dismissed. A fresh timestamp is *not* proof that playback restarted.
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
    /// The media session the anchor belongs to. Owned, so a reconnect can be
    /// noticed at all. `None` until a source that can name its sessions has
    /// been seen.
    session: Option<String>,
    /// The playback attempt inside that session: a new track, or the same one
    /// started again.
    attempt: Option<String>,
    /// The newest published timestamp accepted for the current timeline. A
    /// reading that is not newer than this is the same sample again, or an older
    /// one arriving late, and cannot move the anchor.
    last_updated_ms: Option<f64>,
    /// Where our own seek is waiting to be echoed, and the session and track
    /// that issued it. Until it expires, a behind reading from that session is
    /// our echo; from anywhere else, it is the listener's seek.
    seek: Option<PendingSeek>,
    /// A restart at the beginning of the same track was seen without the wrap
    /// that would explain it. Its readings stay ignored, as M1 ignored every
    /// behind reading, until the timeline catches up with the estimate or the
    /// player proves it is a different timeline.
    restart_unproven: bool,
    /// Consecutive, distinct fresh polls that reported a large backward jump.
    /// Adopted when it reaches `FRESH_MISMATCH_VOTES`.
    behind_votes: u32,
}

/// A seek the island issued, which the player answers for a poll or two with
/// the position it held beforehand.
#[derive(Clone, Debug)]
struct PendingSeek {
    target_ms: f64,
    /// Where the clock was when the seek was issued. An echo is a reading still
    /// on that side of the target: the player has not applied the seek yet.
    from_ms: f64,
    /// When the seek completed. An echo can only arrive after it.
    at: Instant,
    /// The session that issued it. Another session's timeline is not ours to
    /// interpret.
    session: Option<String>,
    /// The track it was issued on. A track change retires it, because the new
    /// track's timeline is its own.
    track: Option<TrackSignature>,
}

/// Whether a reading is newer than the timeline already accepted, or the same
/// sample again. Deliberately two-valued: "uncertain" is treated like newer,
/// because a source that does not publish a timestamp has not thereby gone
/// stale, and the clock behaved on position alone before it read timestamps at
/// all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Timeline {
    Newer,
    Repeated,
}

/// How long our own seek may still be answered by a reading that predates it.
///
/// The player is usually one poll late, but a stalled source can be several
/// polls behind. Two seconds covers the poll we expect and still hands a later
/// backward seek by the listener back to the position it reports.
pub const SEEK_ECHO_MS: u64 = 2_000;

/// A fresh reading this far behind the estimate is distrusted at first: one
/// poll can be a seek still in flight, a player answering late, or plain noise.
const FRESH_MISMATCH_MS: f64 = 2_500.0;

/// How many distinct fresh polls must agree on that backward figure before it
/// replaces the running estimate. Bounded distrust: three is long enough to
/// outlast the transient answers and short enough that a real seek settles in
/// about a second at the normal poll rate.
const FRESH_MISMATCH_VOTES: u32 = 3;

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
    /// Adopted a behind reading: a seek the listener made, or our echo
    /// arriving too late to be one. The clock no longer holds a figure the
    /// player has abandoned.
    BehindAccepted,
    /// Adopted a reading that caught up to the estimate.
    Adopted,
    /// A different media session: the player reconnected, and its first figure
    /// is the truth about the new timeline whatever it is relative to ours.
    SessionChanged,
    /// The same track started again, as the player's own attempt identity says.
    Restarted,
    /// Held the bar at the end of the track, where the estimate had reached it.
    HeldAtEnd,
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
            session: None,
            attempt: None,
            last_updated_ms: None,
            seek: None,
            restart_unproven: false,
            behind_votes: 0,
        }
    }

    /// Take a fresh reading. `read_at` is when the snapshot was taken, which is
    /// normally a moment before this call, not now.
    pub fn anchor(&mut self, snap: &Snapshot, read_at: Instant) {
        self.anchor_explained(snap, read_at);
    }

    /// Take a reading and report the decision made by the clock.
    ///
    /// Applied in stages, because they rest on different evidence and one must
    /// never veto another: which *frame* the reading belongs to (session,
    /// attempt, track), where the *timeline* is within it (published timestamp,
    /// movement), and what the *status* claims. A pause arrives with a frozen
    /// timestamp, a new track can arrive with the old metadata, and a returning
    /// session arrives behind us with a fresh timestamp; judging them together
    /// is what let each break the others.
    pub fn anchor_explained(&mut self, snap: &Snapshot, read_at: Instant) -> Decision {
        let claims_stopped = matches!(snap.state, PlaybackState::Paused | PlaybackState::Stopped);
        // A reading that names a track other than the one the anchor belongs to
        // is a different timeline, so its position cannot be compared with ours.
        let other_track = snap
            .track
            .as_ref()
            .filter(|track| !self.is_track(track))
            .map(TrackSignature::of);
        // Only an identity we can compare against is evidence of a new frame. A
        // source that cannot name its sessions is judged the way it always was.
        let session = snap.session.as_ref().map(|id| id.session.as_str());
        let other_session =
            session.filter(|session| self.session.as_deref().is_some_and(|mine| mine != *session));
        // A new attempt of the same session: the player says it has moved on to
        // a new timeline within this frame. Only recognizable once we know the
        // frame, so it cannot fire on the first reading.
        let other_attempt = snap
            .session
            .as_ref()
            .filter(|_| self.session.as_deref() == session)
            .filter(|id| {
                self.attempt
                    .as_deref()
                    .is_some_and(|mine| mine != id.attempt)
            });

        // The first reading has nothing to compare against, so there is no
        // movement to infer: adopt its position and believe its status flag.
        // Inferring movement from the initial zero anchor made a player that was
        // already paused at launch look like it was running.
        if !self.anchored {
            self.start(snap, read_at, claims_stopped, other_track);
            return Decision::First;
        }

        // A reconnect is a new frame: the returning player's first figure is
        // the truth about its timeline, and comparing it with the estimate we
        // built while it was gone would reject it, often for ever, because
        // nothing that is gone keeps publishing. The session it returns under
        // need not have a fresh timestamp to be believed; it only needs to be a
        // different session.
        if other_session.is_some() {
            self.start(snap, read_at, claims_stopped, other_track);
            return Decision::SessionChanged;
        }

        // A track change must be handled before the comparisons below: the new
        // track starts at 0 ms, which is *behind* wherever the old one had got
        // to, so the backwards guard read it as a stale echo of our own
        // position and ignored it for ever. The snapshot still changed track,
        // so the title and cover updated while the bar and the mm:ss stayed on
        // the old track. A new track has no history with the old anchor.
        if other_track.is_some() {
            self.start(snap, read_at, claims_stopped, other_track);
            return Decision::TrackChanged;
        }

        // The same track restarted under a new attempt of the same session: the
        // player itself says it has moved on to a new timeline, so a near-zero
        // position is that timeline's start and not an echo of ours. Accepted
        // only when the reported figure agrees, so a stale reading cannot
        // announce a restart the player never made.
        if other_attempt.is_some() && snap.position_ms + 1.0 < self.anchor_ms {
            let attempt = other_attempt.map(|id| id.attempt.clone());
            self.attempt = attempt;
            self.seek = None;
            self.restart_timeline(snap, read_at, claims_stopped);
            return Decision::Restarted;
        }

        // Where the timeline is: is this newer than what we already accepted?
        // The clock's own view *after* the reading is taken stands in for "now"
        // when judging the end of the track, so that nothing read here depends
        // on how long the caller took to get the reading to us.
        let now_ms = self.position_ms(read_at);
        let timeline = self.order(snap);

        // What the status says. It is deliberately judged before whether the
        // sample is new: a pause or a resume is not a movement of the timeline
        // and carries no timestamp of its own, so the figure it comes with is
        // routinely one the player published long before. Requiring new
        // information would miss exactly the pauses that follow a quiet stretch,
        // and the two inputs must be processed independently.
        //
        // The status is not believed on its own. While running, only a repeat of
        // the last figure counts as a pause, because a stale Paused reading can
        // describe a position the bar has already run past. While frozen, a
        // repeat of the frozen position is what a still reading is: a browser
        // hands out an unchanging figure from the moment it was reaped, and
        // matching it with the bar rather than with itself reads as a pause for
        // ever, which is exactly how the bar and the lyrics froze.
        //
        // A first reading has nothing to repeat, and is its own repeat: a player
        // first seen paused must freeze, not start running.
        let repeated = if self.running {
            self.previous_ms
                .is_none_or(|prev| (snap.position_ms - prev).abs() < 1.0)
        } else {
            (snap.position_ms - self.anchor_ms).abs() < 1.0
        };
        let stopped = claims_stopped && repeated;
        // The figure the player published on the previous reading, kept before
        // `previous_ms` is replaced below: telling a wrap from a restart needs
        // the sample we came from, not the clock's own prediction.
        let previous = self.previous_ms;
        // The reading is now the last one, whatever is decided about it below.
        // Set here and nowhere else, so that the next reading is always compared
        // against the figure the player actually published last, and never
        // against a position this clock derived from it.
        self.previous_ms = Some(snap.position_ms);
        if stopped {
            self.since_freeze = self.since_freeze.saturating_add(1);
        }

        // A repeat-one wrap: the same track, reported from its beginning, while
        // the bar sits at its end. This is the one reading behind the end that
        // is evidence rather than staleness, so it is judged before the hold.
        // A player that was merely stale reports a figure near the end, not one
        // a comfortable distance behind it, and stays held.
        if Self::length(snap).is_some_and(|duration| {
            snap.position_ms + 1_000.0 < duration && self.anchor_ms + 1.0 >= duration
        }) {
            self.anchor_ms = snap.position_ms;
            self.anchor_at = read_at;
            self.running = !claims_stopped;
            self.restart_unproven = false;
            self.remember(timeline, snap);
            return Decision::Adopted;
        }

        // The end of the track, held until evidence says otherwise. Judged
        // before anything else moves the bar, because a player that has reached
        // the end is exactly the one that stops publishing new positions.
        if self.hold_at_end(snap, now_ms) && (stopped || self.held_quietly(snap, timeline)) {
            self.hold_here(snap, read_at);
            self.remember(timeline, snap);
            return Decision::HeldAtEnd;
        }

        if stopped {
            // Freeze where the bar is, including the whole seconds it has run
            // since the anchor: the player's figure never moved, so it is the
            // one from before the pause and adopting it snaps the bar
            // backwards. A pause must stop the bar, never rewind it.
            self.since_freeze = self.since_freeze.saturating_add(1);
            self.anchor_ms = now_ms;
            self.anchor_at = read_at;
            self.running = false;
            // Recorded even when this reading is a duplicate of the one before:
            // the status is processed independently of the timestamp, and a
            // pause can arrive carrying nothing the clock has not already seen.
            self.remember(Timeline::Newer, snap);
            return Decision::Paused;
        }

        // The same sample again, or an older one arriving late. It carries no
        // new information, so it cannot move the anchor: the clock keeps
        // running from the timeline it already accepted, and a pending seek
        // stays pending for the reading that can settle it.
        //
        // Except when the status says something the timestamp cannot: a resume
        // arrives carrying the figure the player published before it paused, so
        // it is routinely no newer than what we hold. A frozen clock that hears
        // `Playing` is therefore not held here; it falls through to the ordinary
        // path, which believes the player and runs from its figure. A frozen
        // clock still hearing `Paused` is a still reading, and stays held.
        if timeline == Timeline::Repeated && (self.running || claims_stopped) {
            // A repeated timestamp is not a new poll, so it breaks any run of
            // fresh backward evidence.
            self.behind_votes = 0;
            return match self.running {
                false => Decision::Held,
                true if snap.position_ms + 1.0 < now_ms => Decision::BehindIgnored,
                true => Decision::Adopted,
            };
        }

        // The player claims to be paused and its figure is behind the freeze:
        // that figure is the one from before the pause (or a moved figure under
        // a wrong flag), and adopting either makes the bar creep backwards.
        // M1 held here, leaving the clock exactly as it was; a pause must never
        // rewind the bar, and movement alone is not proof the flag is wrong.
        if claims_stopped && snap.position_ms + 1.0 < now_ms {
            self.behind_votes = 0;
            Decision::Held
        } else {
            self.status_path(snap, read_at, now_ms, timeline, previous)
        }
    }

    /// The rest of the ordinary path: work out where the reading puts the bar.
    fn status_path(
        &mut self,
        snap: &Snapshot,
        read_at: Instant,
        now_ms: f64,
        timeline: Timeline,
        previous: Option<f64>,
    ) -> Decision {
        // Our own seek, still pending: the player answers for a poll or two
        // with the position it held beforehand.
        if self.echoes_pending_seek(snap, read_at) {
            self.remember(timeline, snap);
            return match snap.position_ms + 1.0 < now_ms {
                true => Decision::BehindIgnored,
                false => Decision::Adopted,
            };
        }
        // Anything still pending has now been answered by a reading that is not
        // an echo of it: the player is where this reading says it is.
        self.seek = None;

        if snap.position_ms + 1.0 < now_ms {
            let fresh = self.freshly_published(snap);
            // A freshly published timestamp that lands at the start is an
            // explicit seek to the beginning, not the unproven restart a stale
            // echo looks like. It is adopted at once: the bar must follow the
            // sound, and waiting for the timeline to catch up would leave it
            // stuck for the length of the old estimate.
            if fresh && snap.position_ms <= 1_000.0 {
                self.restart_unproven = false;
                self.behind_votes = 0;
                let was_running = self.running;
                self.adopt(snap, read_at, true);
                self.remember(timeline, snap);
                return if was_running {
                    Decision::BehindAccepted
                } else {
                    Decision::BehindAdopted
                };
            }
            // A near-zero landing on the same session and track, with no wrap
            // behind it, is an unproven restart: the figure the player held
            // before a pause, or a stale echo of the track's start. Once seen,
            // its readings stay ignored, as M1 ignored every behind reading,
            // until the timeline catches up or the player proves it changed:
            // accepting them drags the bar back to zero mid-track. A wrap (the
            // previous sample was already at the end) or a landing away from
            // the start is still the listener's seek below.
            if self.restart_unproven || Self::unproven_restart(snap, previous) {
                self.restart_unproven = true;
                self.behind_votes = 0;
                self.remember(timeline, snap);
                return Decision::BehindIgnored;
            }
            // A large backward jump on a fresh timestamp is distrusted until
            // it persists: one poll can be noise or a command the player has
            // not applied yet. Three distinct fresh polls agreeing is a seek.
            // A small jump is inside the clock's own error and is taken now.
            let behind = now_ms - snap.position_ms;
            if fresh && behind > FRESH_MISMATCH_MS {
                self.behind_votes = self.behind_votes.saturating_add(1);
                if self.behind_votes < FRESH_MISMATCH_VOTES {
                    self.remember(timeline, snap);
                    return Decision::BehindIgnored;
                }
            }
            // A reading behind us that is not our own echo is the listener's
            // seek. It wins: the player is the authority on where its own audio
            // is, and holding a figure it has abandoned leaves the bar stuck
            // while the sound has moved.
            self.restart_unproven = false;
            let was_running = self.running;
            self.adopt(snap, read_at, true);
            self.remember(timeline, snap);
            return if was_running {
                Decision::BehindAccepted
            } else {
                Decision::BehindAdopted
            };
        }

        self.adopt(snap, read_at, true);
        self.remember(timeline, snap);
        Decision::Adopted
    }

    /// Whether a held end can simply stay held: the bar is already at the end
    /// and this reading does not contradict it.
    ///
    /// Only a reading that *moved* back — a repeat-one wrap, handled before this
    /// — is evidence of something other than the end. A newer position, or one
    /// that agrees with the end, says the player has caught up rather than that
    /// it has fallen behind, and a source that publishes no timestamp at all is
    /// uncertain rather than new.
    fn held_quietly(&self, snap: &Snapshot, timeline: Timeline) -> bool {
        let _ = timeline;
        // The same margin that separates a wrap from a stale reading: anything
        // within a second of the end is still describing the end, because the
        // wrap path already reserves anything further back for a new pass.
        Self::length(snap).is_some_and(|end| snap.position_ms + 1_000.0 >= end)
    }

    /// Whether a backward reading looks like a restart at the beginning of the
    /// same track without the wrap that would explain it: it lands within the
    /// start margin, and the reading before it was not within the end margin.
    ///
    /// The margins are the same second `held_quietly` uses, inclusive at the
    /// boundary: a landing at exactly 1 000 ms is still "at the start", just as
    /// a reading exactly 1 000 ms before the end still describes the end.
    fn unproven_restart(snap: &Snapshot, previous: Option<f64>) -> bool {
        let Some(end) = Self::length(snap) else {
            return false;
        };
        let near_start = snap.position_ms <= 1_000.0;
        let wrapped = previous.is_some_and(|prev| prev + 1_000.0 >= end);
        near_start && !wrapped
    }

    /// Start a new frame from this reading, with no history behind it: what a
    /// first reading, a different track and a replaced session all are. The
    /// remembered track is replaced only when the reading named one, because a
    /// reading without a track says nothing about which track is playing.
    ///
    /// The published timestamp is deliberately *not* carried across: it orders
    /// readings within one timeline, and a reading that opens a frame has
    /// nothing to be ordered against. Keeping the old frame's timestamp would
    /// let it veto the new frame's first reading.
    fn start(
        &mut self,
        snap: &Snapshot,
        read_at: Instant,
        claims_stopped: bool,
        track: Option<TrackSignature>,
    ) {
        if let Some(id) = &snap.session {
            self.session = Some(id.session.clone());
            self.attempt = Some(id.attempt.clone());
        }
        if track.is_some() {
            self.track = track;
        }
        self.restart_timeline(snap, read_at, claims_stopped);
    }

    /// Adopt a reading whole and run, or stand still, from it. The position and
    /// the status both come from the reading: a new timeline starts wherever
    /// the player says it starts, even when that is behind us.
    fn restart_timeline(&mut self, snap: &Snapshot, read_at: Instant, claims_stopped: bool) {
        self.anchored = true;
        self.adopt(snap, read_at, !claims_stopped);
        self.previous_ms = Some(snap.position_ms);
        self.seek = None;
        self.restart_unproven = false;
        // The frame learns its timestamps afresh: the *old* frame's timestamp is
        // not carried across, because it belongs to a timeline that no longer
        // exists and would veto this reading. But this reading's own timestamp is
        // the frame's newest, and forgetting it made the next poll of the same
        // sample look like new information that re-anchored the bar backwards.
        // Duplicates within a frame are still caught by `order`.
        self.last_updated_ms = snap.updated_ms;
    }

    /// Believe this reading's position and run from it, or stand still on it.
    fn adopt(&mut self, snap: &Snapshot, read_at: Instant, running: bool) {
        self.anchor_ms = snap.position_ms;
        self.anchor_at = read_at;
        self.running = running;
        self.behind_votes = 0;
        // `previous_ms` is deliberately left alone: it describes the last
        // reading, which is what the next one is compared against.
    }

    /// Whether this reading carries a timestamp strictly newer than the one
    /// already accepted for this timeline. Only such a reading can be evidence
    /// of a seek: a repeated timestamp is the same sample again.
    fn freshly_published(&self, snap: &Snapshot) -> bool {
        matches!(
            (self.last_updated_ms, snap.updated_ms),
            (Some(seen), Some(now)) if now > seen
        )
    }

    /// Where the timeline stands relative to what this timeline has already
    /// seen. A source that publishes no timestamp, or one that forms no order,
    /// is uncertain rather than stale: such a reading is judged on its position
    /// alone, as it was before timestamps were read at all.
    fn order(&self, snap: &Snapshot) -> Timeline {
        match (self.last_updated_ms, snap.updated_ms) {
            // The same sample again, or an older one arriving late. It carries
            // no new information about where the timeline is.
            (Some(seen), Some(now)) if now <= seen => Timeline::Repeated,
            // Anything else, including a player that did not say: judged on its
            // position.
            _ => Timeline::Newer,
        }
    }

    /// Record what the timeline taught us about where this frame is in time.
    /// A repeated or older timestamp is not remembered: accepting it would let
    /// a reading that arrived out of order open the door for yet older ones.
    fn remember(&mut self, timeline: Timeline, snap: &Snapshot) {
        if timeline == Timeline::Newer {
            self.last_updated_ms = snap.updated_ms.or(self.last_updated_ms);
        }
    }

    /// Whether this reading describes the end of a known track.
    ///
    /// Once the estimate reaches a known length it stops there: the track has
    /// no more positions to report, and continuing past it makes the bar, the
    /// mm:ss and the lyrics describe audio that does not exist. Only evidence
    /// moves it, and none of it is "a figure behind the end": a stale reading of
    /// a finished track is exactly that, and believing it drags the bar back.
    ///
    /// Answers only, and applies nothing: deciding and applying in one step left
    /// the clock pinned at the end even when the caller went on to judge the
    /// reading by the ordinary path, which then moved a bar that was already
    /// supposed to be finished.
    fn hold_at_end(&self, snap: &Snapshot, now_ms: f64) -> bool {
        match Self::length(snap) {
            Some(duration) => snap.position_ms + 1.0 >= duration || now_ms >= duration,
            None => false,
        }
    }

    /// Hold the bar where the reading puts it, and stop advancing there: a
    /// player that is truly finished will say so, and one that wraps will
    /// report the beginning. The anchor is re-pinned on every reading that
    /// still describes the end, so the hold does not depend on when it was
    /// first noticed.
    fn hold_here(&mut self, snap: &Snapshot, read_at: Instant) {
        self.anchor_ms = Self::length(snap).unwrap_or(snap.position_ms);
        self.anchor_at = read_at;
        self.running = false;
        self.behind_votes = 0;
    }

    /// The length of the track, when the source gave a usable one.
    fn length(snap: &Snapshot) -> Option<f64> {
        snap.track
            .as_ref()
            .map(|track| track.duration_ms)
            .filter(|duration| *duration > 0.0)
    }

    /// Whether this reading is our own seek's echo: the figure the player held
    /// before the seek we issued, from the session and track that issued it,
    /// inside the window in which that answer can still arrive.
    fn echoes_pending_seek(&mut self, snap: &Snapshot, read_at: Instant) -> bool {
        let Some(pending) = self.seek.clone() else {
            return false;
        };
        // Bounded: an echo cannot arrive for ever, or a listener's later
        // backward seek would be ignored exactly as before.
        if read_at.saturating_duration_since(pending.at) > Duration::from_millis(SEEK_ECHO_MS) {
            self.seek = None;
            return false;
        }
        // The same session and the same track, or it is not our echo at all.
        if pending.session != snap.session.as_ref().map(|id| id.session.clone())
            || pending.track != self.track
        {
            return false;
        }
        // Our own echo is the pre-seek figure, so it is still on the old
        // timeline's side of the target: below it after a forward seek, above
        // it after a backward one. A reading that has crossed the target is the
        // player's answer to the seek, not its echo.
        let old_side = pending.from_ms - pending.target_ms;
        let reading_side = snap.position_ms - pending.target_ms;
        old_side * reading_side > 0.0
    }

    /// Whether the anchor belongs to this track.
    fn is_track(&self, track: &Track) -> bool {
        self.track.as_ref().is_some_and(|mine| mine.same_as(track))
    }

    /// A seek we performed ourselves. The player answers a poll later, and its
    /// answer is often still the old position, so for a bounded while nothing
    /// that arrives in this session may undo this.
    ///
    /// `running` is whether the clock was advancing *before* the seek. It must
    /// be passed in rather than assumed: seeking a paused player used to set the
    /// clock running, so the bar crept away from the point that was clicked and
    /// then froze a poll later, roughly half a second past it.
    ///
    /// A seek on a track the clock has not seen yet cancels any pending one,
    /// because the new track's timeline is not the old seek's to describe.
    pub fn jump(&mut self, ms: f64, at: Instant, running: bool) {
        // Recorded before the anchor moves: an echo is recognized by which side
        // of the target the old figure was on, so it must be captured while the
        // old figure is still the clock's.
        self.expect_seek(ms, at);
        self.anchor_ms = ms;
        self.anchor_at = at;
        self.running = running;
        self.previous_ms = None;
        self.since_freeze = 0;
        self.behind_votes = 0;
        // A seek we made is a timeline we chose, not an unproven restart.
        self.restart_unproven = false;
    }

    /// Announce a seek that is about to be issued.
    ///
    /// The player can publish the position it is leaving the instant it accepts
    /// the command, so the guard has to exist before the command is sent. Called
    /// before, `jump` then anchors on the instant the command completed and
    /// replaces this record with the same target → the player only began moving
    /// then, and anchoring earlier made the bar permanently that much ahead.
    ///
    /// The record is bound to the session and track it was issued in, and it
    /// lapses after `SEEK_ECHO_MS`: a player that never answers must not be able
    /// to veto its own position for ever.
    pub fn expect_seek(&mut self, ms: f64, at: Instant) {
        self.seek = Some(PendingSeek {
            target_ms: ms,
            from_ms: self.position_ms(at),
            at,
            session: self.session.clone(),
            track: self.track.clone(),
        });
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
    ///
    /// The clamp is the last line of defence, not the first: `anchor` already
    /// holds the bar at a known end, so that the lyrics and the scrubber do not
    /// have to decide separately what a position past the end means.
    pub fn clamped_position_ms(&self, now: Instant, duration_ms: f64) -> f64 {
        let ms = self.position_ms(now);
        if duration_ms > 0.0 {
            ms.clamp(0.0, duration_ms)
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

    /// Serial that moves whenever [`artwork`](Self::artwork) changes. The app
    /// compares it instead of the pixels, so a replaced thumbnail (a
    /// placeholder that became the real cover) is noticed without copying it.
    fn artwork_generation(&self) -> u64 {
        0
    }

    /// Whether [`artwork`](Self::artwork) is the track's real cover rather than
    /// a placeholder or an app icon. Only a real one is handed to the
    /// album-art shader.
    fn artwork_is_real(&self) -> bool {
        true
    }

    /// How long until the source wants another thumbnail read, if any. The
    /// app uses it to wake the poll timer early, so retries are spaced by the
    /// source instead of being guessed here.
    fn artwork_retry_in(&self) -> Option<Duration> {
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
            // One session for ever, so nothing can look like a reconnect, and
            // no published timestamp: the demo's position is not a timeline the
            // player republishes, it is read live every time.
            session: None,
            updated_ms: None,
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

    /// A snapshot that publishes no session identity and no timestamp: the
    /// browser the clock was originally built against, and the baseline every
    /// legacy test below is written in. Tests about sessions and timestamps
    /// name them explicitly with `in_session` and `published`.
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
            session: None,
            updated_ms: None,
        }
    }

    /// The same reading, from a named session and playback attempt.
    fn in_session(mut snap: Snapshot, session: &str, attempt: &str) -> Snapshot {
        snap.session = Some(SessionId {
            session: session.to_string(),
            attempt: attempt.to_string(),
        });
        snap
    }

    /// The same reading, carrying the timestamp the player published.
    fn published(mut snap: Snapshot, updated_ms: f64) -> Snapshot {
        snap.updated_ms = Some(updated_ms);
        snap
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

    /// A browser's timeline is a value it republishes, not a stream: reading it
    /// twice gives the same figure, and the status flag on the older of the two
    /// is not evidence that anything happened since.
    #[test]
    fn explained_clock_distinguishes_holding_and_resuming() {
        let start = Instant::now();
        let mut clock = PositionClock::new(start);
        let playing = browser_snap(PlaybackState::Playing, 40_000.0);
        let paused = browser_snap(PlaybackState::Paused, 40_000.0);
        clock.anchor(&playing, start);
        assert_eq!(
            clock.anchor_explained(&playing, start + Duration::from_secs(1)),
            Decision::BehindAccepted,
            "the same figure again leaves the estimate alone"
        );
        assert_eq!(
            clock.anchor_explained(&paused, start + Duration::from_secs(2)),
            Decision::Paused,
            "a pause freezes the bar, even with a figure from long before it"
        );
        // 8219588 expected Adopted and a position of 40 000 here: that rewinds
        // the frozen estimate (41 000) instead of holding it.
        assert_eq!(
            clock.anchor_explained(&paused, start + Duration::from_secs(3)),
            Decision::Held,
            "and a repeat of the frozen figure holds the bar where it is"
        );
        assert_eq!(
            clock.position_ms(start + Duration::from_secs(3)),
            41_000.0,
            "the bar stays where the pause left it, not at the player's stale figure"
        );
        assert_eq!(
            clock.anchor_explained(&playing, start + Duration::from_secs(4)),
            Decision::BehindAdopted,
            "a frozen clock adopts the resume figure rather than ignoring it"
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
        clock.anchor(
            &snap_with(PlaybackState::Paused, 40_000.0, "older"),
            paused_at,
        );
        assert!(!clock.is_running(), "the pause stops the clock");

        // The player publishing nothing new, giving the same frozen figure over
        // and over, and once even a figure from before it stopped.
        for i in 1..=5u64 {
            let at = paused_at + Duration::from_secs(i * 2);
            let position = if i == 3 { 33_000.0 } else { 40_000.0 };
            clock.anchor(&snap_with(PlaybackState::Paused, position, "older"), at);
            assert!(
                !clock.is_running(),
                "a stale Paused reading must not revive the clock"
            );
            assert_eq!(
                clock.position_ms(at + Duration::from_secs(1)),
                42_000.0,
                "the bar must not creep, nor snap back, while paused"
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

    /// A browser that stops republishing while the audio keeps playing must
    /// not freeze the bar: an unchanged timestamp is ignored, and the clock
    /// keeps running on the wall clock past the old five-second horizon.
    #[test]
    fn a_playing_clock_advances_past_five_seconds_of_an_unchanged_timestamp() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        let reading = published(browser_snap(PlaybackState::Playing, 0.0), 10.0);
        clock.anchor(&reading, t0);
        // Twenty seconds later the player has still published nothing new.
        clock.anchor(&reading, t0 + Duration::from_secs(20));
        let ms = clock.position_ms(t0 + Duration::from_secs(20));
        assert!(
            (ms - 20_000.0).abs() < 1.0,
            "the bar must reach 20 s, not stop at 5 s or 15 s: got {ms}"
        );
        assert!(clock.is_running(), "playing is still playing");
    }

    /// A fresh seek back to the start snaps at once; the same figure under an
    /// unchanged timestamp is a stale echo and must not pull the bar back.
    #[test]
    fn a_fresh_seek_to_zero_snaps_but_a_stale_zero_does_not() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        clock.anchor(
            &published(browser_snap(PlaybackState::Playing, 20_000.0), 10.0),
            t0,
        );
        let at = t0 + Duration::from_secs(3);
        assert!((clock.position_ms(at) - 23_000.0).abs() < 1.0, "sanity");

        // Same timestamp, position 0: the track-start echo. Held.
        let stale = published(browser_snap(PlaybackState::Playing, 0.0), 10.0);
        assert_eq!(clock.anchor_explained(&stale, at), Decision::BehindIgnored);
        assert!(
            (clock.position_ms(at) - 23_000.0).abs() < 1.0,
            "a stale zero must not snap the bar back"
        );

        // New timestamp, position 0: the listener seeked to the beginning.
        let seek = published(browser_snap(PlaybackState::Playing, 0.0), 11.0);
        assert_eq!(
            clock.anchor_explained(&seek, at + Duration::from_millis(500)),
            Decision::BehindAccepted
        );
        assert_eq!(clock.position_ms(at + Duration::from_millis(500)), 0.0);
        assert!(clock.is_running());
    }

    /// One noisy backward poll is not a seek: a command the player has not
    /// applied yet looks exactly like it. Three distinct fresh polls agreeing
    /// are, and only then does the bar snap.
    #[test]
    fn a_single_noisy_backward_poll_does_not_snap() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        clock.anchor(
            &published(browser_snap(PlaybackState::Playing, 10_000.0), 10.0),
            t0,
        );
        let at = t0 + Duration::from_secs(10);

        for (i, updated) in [11.0, 12.0].into_iter().enumerate() {
            let noisy = published(browser_snap(PlaybackState::Playing, 5_000.0), updated);
            assert_eq!(
                clock.anchor_explained(&noisy, at + Duration::from_millis(i as u64 * 100)),
                Decision::BehindIgnored
            );
            assert!(
                clock.position_ms(at) > 15_000.0,
                "the bar must keep running while the poll is distrusted"
            );
        }
        let seek = published(browser_snap(PlaybackState::Playing, 5_000.0), 13.0);
        assert_eq!(
            clock.anchor_explained(&seek, at + Duration::from_millis(200)),
            Decision::BehindAccepted
        );
        assert_eq!(clock.position_ms(at + Duration::from_millis(200)), 5_000.0);
    }

    /// The timeline wins whenever it is at least where we are, and always when
    /// it has moved: a seek, a track change, a player finally publishing.
    #[test]
    fn a_live_timeline_corrects_the_clock() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        clock.anchor(
            &published(browser_snap(PlaybackState::Playing, 1_000.0), 1_000.0),
            t0,
        );
        let t1 = t0 + Duration::from_secs(5);
        // Five seconds of one stale figure is the case the clock exists for: the
        // bar follows the wall clock, and only a *later* figure can pull it.
        assert!(clock.position_ms(t1) > 5_000.0);

        // Behind us, with fresh timestamps, but one poll is not evidence: a
        // command still in flight answers with the old position too. Two
        // distinct fresh polls are still distrusted...
        let mut published_at = 1_000.0;
        for i in 0..2u64 {
            published_at += 500.0;
            let noisy = published(browser_snap(PlaybackState::Playing, 3_000.0), published_at);
            clock.anchor(&noisy, t1 + Duration::from_millis(i * 100));
            assert!(
                clock.position_ms(t1) > 5_000.0,
                "a single backward poll must not snap the bar"
            );
        }
        // ...and the third agreeing poll is a seek.
        published_at += 500.0;
        let seek = published(browser_snap(PlaybackState::Playing, 3_000.0), published_at);
        clock.anchor(&seek, t1 + Duration::from_millis(200));
        assert_eq!(
            clock.position_ms(t1 + Duration::from_millis(200)),
            3_000.0,
            "three fresh polls agreeing are evidence, wherever they point"
        );

        // Ahead of us: adopt it at once, because a forward jump is always real,
        // and a figure ahead of the bar is one the player must have published
        // later.
        published_at += 500.0;
        let ahead = published(
            browser_snap(PlaybackState::Playing, 120_000.0),
            published_at,
        );
        clock.anchor(&ahead, t1 + Duration::from_millis(300));
        assert_eq!(
            clock.position_ms(t1 + Duration::from_millis(300)),
            120_000.0
        );

        // Behind us again: the same three-poll rule, and then the second
        // backward seek from outside wins.
        let at = t1 + Duration::from_millis(400);
        for i in 0..2u64 {
            published_at += 500.0;
            let noisy = published(browser_snap(PlaybackState::Playing, 30_000.0), published_at);
            clock.anchor(&noisy, at + Duration::from_millis(i * 100));
        }
        published_at += 500.0;
        let seek = published(browser_snap(PlaybackState::Playing, 30_000.0), published_at);
        clock.anchor(&seek, at + Duration::from_millis(200));
        assert_eq!(clock.position_ms(at + Duration::from_millis(200)), 30_000.0);
    }

    /// A player that publishes timestamps, oldest first: each name is one
    /// sample, and asking for a name already seen asks for that same sample
    /// again.
    fn snap_with(state: PlaybackState, position_ms: f64, updated: &str) -> Snapshot {
        let mut snap = browser_snap(state, position_ms);
        snap.updated_ms = Some(
            1_000.0
                + ["older", "later", "latest", "newest"]
                    .iter()
                    .position(|name| *name == updated)
                    .expect("a named sample") as f64
                    * 1_000.0,
        );
        snap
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

    // --- M2: a pending seek is bounded, and only in the session that issued it

    /// S03. A player that never answers a seek must not be able to veto its own
    /// position for ever: the guard lapses after `SEEK_ECHO_MS`. Within the
    /// window, a reading behind us is still our echo even when it carries a new
    /// timestamp, because the player republishes the position it is leaving the
    /// moment it accepts.
    #[test]
    fn a_delayed_echo_cannot_undo_a_local_seek() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        let session = in_session(
            published(browser_snap(PlaybackState::Playing, 18_000.0), 1_000.0),
            "b",
            "t",
        );
        clock.anchor(&session, t0);

        // The listener seeks back to 1 s. The player keeps answering 18 s, each
        // time with a fresher timestamp: it is still describing where it was.
        let seek_at = t0 + Duration::from_secs(1);
        clock.expect_seek(1_000.0, seek_at);
        clock.jump(1_000.0, seek_at, true);
        let mut published_at = 2_000.0;
        for i in 1..=3u64 {
            let at = seek_at + Duration::from_millis(i * 500);
            published_at += 500.0;
            let echo = in_session(
                published(browser_snap(PlaybackState::Playing, 18_000.0), published_at),
                "b",
                "t",
            );
            clock.anchor(&echo, at);
            let ms = clock.position_ms(at);
            assert!(
                ms < 18_000.0,
                "a delayed echo must not undo the seek: got {ms} at poll {i}"
            );
            assert!(ms > 1_000.0, "and the bar runs on from the seek");
        }

        // Past the window the same figure is no longer an echo but a statement
        // about where the player is: a backward seek from outside, and the
        // player is the authority on it.
        let late = seek_at + Duration::from_millis(SEEK_ECHO_MS + 500);
        let external = in_session(
            published(browser_snap(PlaybackState::Playing, 18_000.0), 9_000.0),
            "b",
            "t",
        );
        clock.anchor(&external, late);
        assert!(
            (clock.position_ms(late) - 18_000.0).abs() < 1.0,
            "an external seek still works once the guard has lapsed"
        );
    }

    /// S03. The guard belongs to the session that issued it. A player that
    /// sends a new session is not answering a seek made in the old one, so its
    /// figure must be believed even if it is behind.
    #[test]
    fn a_pending_seek_does_not_outlive_its_session() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        clock.anchor(
            &in_session(browser_snap(PlaybackState::Playing, 90_000.0), "b1", "t"),
            t0,
        );
        let seek_at = t0 + Duration::from_secs(1);
        clock.expect_seek(30_000.0, seek_at);
        clock.jump(30_000.0, seek_at, true);

        // Reconnect: a new session, reporting a position far behind.
        let at = seek_at + Duration::from_secs(1);
        let other = in_session(browser_snap(PlaybackState::Playing, 5_000.0), "b2", "t");
        assert_eq!(clock.anchor_explained(&other, at), Decision::SessionChanged);
        assert_eq!(
            clock.position_ms(at),
            5_000.0,
            "the new session's figure wins; no echo of the old session's seek"
        );
        // Playing status from the new session is accepted per the reconnect
        // rule: a session change resets the position anchor but trusts the
        // sample's state.
        assert!(clock.is_running(), "and the player is playing it");
    }

    /// S03/S07. A backward seek from outside is credible when it is the newest
    /// thing the player has said, even while a seek of ours is pending.
    #[test]
    fn an_external_backward_seek_is_accepted() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        let snap = in_session(
            published(browser_snap(PlaybackState::Playing, 90_000.0), 1.0),
            "b",
            "t",
        );
        clock.anchor(&snap, t0);

        let at = t0 + Duration::from_secs(24);
        // A single poll can be noise; three distinct fresh ones are a seek.
        for (i, updated) in [2.0, 3.0].into_iter().enumerate() {
            let noisy = in_session(
                published(browser_snap(PlaybackState::Playing, 1_500.0), updated),
                "b",
                "t",
            );
            assert_eq!(
                clock.anchor_explained(&noisy, at + Duration::from_millis(i as u64 * 100)),
                Decision::BehindIgnored
            );
        }
        let seek = in_session(
            published(browser_snap(PlaybackState::Playing, 1_500.0), 4.0),
            "b",
            "t",
        );
        let adopted = at + Duration::from_millis(200);
        assert_eq!(
            clock.anchor_explained(&seek, adopted),
            Decision::BehindAccepted
        );
        assert_eq!(clock.position_ms(adopted), 1_500.0);
        assert!(clock.is_running(), "the player is playing from 1.5 s");
    }

    // --- M2: a stale or out-of-order timestamp leaves the anchor alone

    /// S07. The same sample again, and an older one arriving late, say nothing
    /// about where the timeline is: the bar keeps running from the timeline it
    /// already accepted. A fresh timestamp alone is not evidence of a restart.
    #[test]
    fn a_duplicate_or_older_sample_leaves_the_anchor_alone() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        let first = in_session(
            published(browser_snap(PlaybackState::Playing, 40_000.0), 10.0),
            "b",
            "t",
        );
        clock.anchor(&first, t0);

        // Twelve polls, five seconds apart, all carrying the timestamp of the
        // first sample: the player is not republishing.
        let t1 = t0 + Duration::from_secs(5);
        for i in 1..=12u64 {
            let at = t1 + Duration::from_millis(i * 500);
            clock.anchor(&first, at);
            let ms = clock.position_ms(at);
            assert!(
                (ms - (45_000.0 + i as f64 * 500.0)).abs() < 1.0,
                "a duplicate sample must not move the anchor: got {ms} at poll {i}"
            );
        }

        // An older sample arrives after a newer one: also nothing.
        let newer = in_session(
            published(browser_snap(PlaybackState::Playing, 50_000.0), 11.0),
            "b",
            "t",
        );
        let at = t0 + Duration::from_secs(12);
        clock.anchor(&newer, at);
        assert_eq!(clock.position_ms(at), 50_000.0, "a newer sample is adopted");

        let older = in_session(
            published(browser_snap(PlaybackState::Playing, 20_000.0), 10.5),
            "b",
            "t",
        );
        let at2 = at + Duration::from_secs(1);
        assert_eq!(clock.anchor_explained(&older, at2), Decision::BehindIgnored);
        assert!(
            (clock.position_ms(at2) - 51_000.0).abs() < 1.0,
            "an out-of-order sample must be ignored, and must not wind the anchor back so it can be followed by older ones"
        );
    }

    /// S07. The status is independent of the timestamp: a pause or a resume
    /// carries the figure the player published before it, so requiring new
    /// information would miss exactly the pauses that follow a quiet stretch.
    #[test]
    fn a_pause_with_an_unchanged_timestamp_still_pauses() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        let playing = in_session(
            published(browser_snap(PlaybackState::Playing, 40_000.0), 10.0),
            "b",
            "t",
        );
        clock.anchor(&playing, t0);
        // A few polls of the same sample, so the clock is running along it.
        for i in 1..=6u64 {
            clock.anchor(&playing, t0 + Duration::from_millis(i * 500));
        }

        let paused_at = t0 + Duration::from_secs(3);
        let paused = in_session(
            published(browser_snap(PlaybackState::Paused, 40_000.0), 10.0),
            "b",
            "t",
        );
        assert_eq!(
            clock.anchor_explained(&paused, paused_at),
            Decision::Paused,
            "the same timestamp, but the player says it stopped"
        );
        let frozen = clock.position_ms(paused_at);
        // Duplicate samples leave the anchor intact, so the pause freezes the
        // predicted position (base 40_000 at t0 plus three seconds), never the
        // player's pre-pause figure.
        assert_eq!(
            frozen,
            40_000.0 + 3_000.0,
            "frozen at the prediction: base 40_000 at t0, duplicates ignored, 40_000 + 3_000"
        );
        assert!(!clock.is_running());

        // And a resume, still on the same timestamp.
        let resumed_at = t0 + Duration::from_secs(30);
        let resumed = in_session(
            published(browser_snap(PlaybackState::Playing, 40_000.0), 10.0),
            "b",
            "t",
        );
        clock.anchor(&resumed, resumed_at);
        assert!(clock.is_running(), "a resume on the same timestamp resumes");
        assert_eq!(
            clock.position_ms(resumed_at + Duration::from_secs(1)),
            41_000.0,
            "from the figure the player reports, not from where the freeze was"
        );
    }

    /// S07. A reconnect is a new session, and its first usable sample is taken
    /// as it comes: it is not compared with the old session's timestamp, which
    /// belongs to a timeline that no longer exists.
    #[test]
    fn a_reconnect_accepts_its_first_sample_whatever_the_timestamp() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        let old = in_session(
            published(browser_snap(PlaybackState::Playing, 90_000.0), 500.0),
            "b|1",
            "t",
        );
        clock.anchor(&old, t0);

        let at = t0 + Duration::from_secs(10);
        // The new session publishes a timestamp *older* than the one we hold.
        let new = in_session(
            published(browser_snap(PlaybackState::Playing, 2_000.0), 100.0),
            "b|2",
            "t",
        );
        assert_eq!(clock.anchor_explained(&new, at), Decision::SessionChanged);
        assert_eq!(
            clock.position_ms(at),
            2_000.0,
            "the old session's timestamp must not veto the new session's position"
        );
    }

    /// S07. Missing or contradictory timestamps are uncertain, not stale: such
    /// a source is judged on its position alone, as it was before timestamps
    /// were read at all.
    #[test]
    fn an_uncertain_timestamp_is_not_treated_as_stale() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        let stamped = in_session(
            published(browser_snap(PlaybackState::Playing, 40_000.0), 10.0),
            "b",
            "t",
        );
        clock.anchor(&stamped, t0);

        // The source stops publishing timestamps but keeps reporting positions.
        let at = t0 + Duration::from_secs(1);
        let unstamped = in_session(browser_snap(PlaybackState::Playing, 45_000.0), "b", "t");
        clock.anchor(&unstamped, at);
        assert_eq!(
            clock.position_ms(at),
            45_000.0,
            "a newer position is adopted"
        );

        let at2 = at + Duration::from_secs(1);
        // The timestamp history was uncertain, so this backward position is
        // judged on its own merits: three distinct fresh polls make it a seek.
        for (i, updated) in [11.0, 12.0].into_iter().enumerate() {
            let back = in_session(
                published(browser_snap(PlaybackState::Playing, 12_000.0), updated),
                "b",
                "t",
            );
            assert_eq!(
                clock.anchor_explained(&back, at2 + Duration::from_millis(i as u64 * 100)),
                Decision::BehindIgnored
            );
        }
        let back = in_session(
            published(browser_snap(PlaybackState::Playing, 12_000.0), 13.0),
            "b",
            "t",
        );
        assert_eq!(
            clock.anchor_explained(&back, at2 + Duration::from_millis(200)),
            Decision::BehindAccepted,
            "an uncertain history cannot veto a credible backward position"
        );
    }

    // --- M2: the end of the track is a known place to stop

    /// S06. Past a known length, the bar, the mm:ss and the lyrics must all
    /// report the end of the track, not an interval that does not exist. It
    /// stays there until evidence arrives, and every stale reading while it
    /// waits is not evidence.
    #[test]
    fn the_bar_is_held_at_a_known_end() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        let snap = |pos: f64| {
            let mut s = browser_snap(PlaybackState::Playing, pos);
            s.track.as_mut().unwrap().duration_ms = 100_000.0;
            s
        };
        clock.anchor(&snap(90_000.0), t0);

        let at = t0 + Duration::from_secs(15);
        // The player caught up and reports the end of the track: it is playing
        // no audio past this point, whatever the clock would otherwise infer.
        clock.anchor(&snap(99_900.0), at);
        assert_eq!(
            clock.position_ms(at),
            100_000.0,
            "the estimate has run past the end, so the clock stops at the end"
        );
        assert_eq!(
            clock.clamped_position_ms(at, 100_000.0),
            100_000.0,
            "and the bar reports the end"
        );

        // The player went quiet at the end. Reading it again must not move the
        // bar, and must not be mistaken for the beginning of a new pass.
        for i in 1..=5u64 {
            let later = at + Duration::from_secs(i * 2);
            clock.anchor(&snap(99_900.0), later);
            assert_eq!(
                clock.clamped_position_ms(later, 100_000.0),
                100_000.0,
                "held at iteration {i}"
            );
            assert_eq!(
                clock.position_ms(later),
                100_000.0,
                "held, not interpolated"
            );
        }

        // Evidence: the player reports the beginning of the same track again.
        let wrapped_at = at + Duration::from_secs(20);
        clock.anchor(&snap(1_500.0), wrapped_at);
        assert_eq!(
            clock.position_ms(wrapped_at),
            1_500.0,
            "a wrap is evidence, and the bar follows it"
        );
        assert!(
            clock.position_ms(wrapped_at + Duration::from_secs(2)) > 1_500.0,
            "and keeps running from it"
        );
    }

    /// S06. A track whose length the source does not give keeps the behaviour
    /// it had before the hold existed: nothing to clamp to, so nothing clamped.
    #[test]
    fn an_unknown_length_is_not_held() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        clock.anchor(&browser_snap(PlaybackState::Playing, 190_000.0), t0);
        let t1 = t0 + Duration::from_secs(30);
        assert!(
            (clock.position_ms(t1) - 220_000.0).abs() < 1.0,
            "an unknown length must not freeze the bar"
        );
        assert_eq!(
            clock.clamped_position_ms(t1, 0.0),
            220_000.0,
            "and nothing to clamp to"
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
