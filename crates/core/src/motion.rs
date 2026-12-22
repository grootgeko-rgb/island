//! Kinetic lyric motion: where a lyric unit sits on the plane, where the camera
//! is between units, and which unit the playback position selects.
//!
//! Pure and clock-free on purpose. The camera is a function of the *playback
//! position* handed in by the caller, never of wall time, so pausing freezes it,
//! seeking jumps it and seeking backwards rewinds it with no state to
//! invalidate. The same property makes a seek land exactly where playback would
//! have been: `index -> point` is total and deterministic.
//!
//! This is the skeleton the fullscreen kinetic view is drawn from. It knows
//! nothing about windows, fonts or pixels.

use crate::lrc::{Lyrics, TimingQuality};

/// How far the camera leads the selected unit on word-timed lyrics.
///
/// A word can start before the eye has finished the previous move. Leading the
/// camera by a frame or two lets it arrive as the word lights up, without
/// changing what is selected, what is revealed, or what the lyric trace logs.
pub const LOOKAHEAD_MS: u64 = 30;

/// Duration assumed for a unit with no measurable gap to a successor: the last
/// unit of the track, or one whose successor shares its start. Words pass
/// quickly; a line lingers.
const WORD_FALLBACK_MS: u64 = 600;
const LINE_FALLBACK_MS: u64 = 1_000;

/// Longest guessed display lifetime when no line end is published: a word is
/// never held longer than this, nor a line.
const WORD_END_CAP_MS: u64 = 1_200;
const LINE_END_CAP_MS: u64 = 4_000;

/// How long a finished unit stays fully lit before it starts to fade, and how
/// long the fade lasts.
const HOLD_AFTER_END_MS: u64 = 1_500;
const FADE_OUT_MS: u64 = 500;

/// How long before a unit starts that it begins to pre-roll.
const PREROLL_MS: u64 = 250;

/// While paused, how long past its end a unit is still held on screen. The
/// same 2 s as hold + fade: a paused word never fades, and a bridge has no word
/// to hold.
const PAUSED_HOLD_MS: u64 = HOLD_AFTER_END_MS + FADE_OUT_MS;

/// Longest gap between a unit's end and the next unit's start at which the
/// next unit still reads as a neighbour instead of the next lyric.
const NEIGHBOR_FADE_MS: u64 = 1_500;

/// How long the line-mode teleprompter scroll into a line takes.
pub const LINE_SCROLL_MS: u64 = 500;

/// Alpha of the line below the centre: the next-line hint, the same 0.08 the
/// word plane gives its leading neighbour.
const NEXT_HINT_ALPHA: f32 = 0.08;

/// Forward editorial flow spacing constants (logical px).
///
/// Within a line, two word centres are at least `(w_left + w_right) / 2 +
/// WORD_GAP_PX` apart, so their drawn boxes never touch; `WORD_STEP_MIN` keeps
/// very short words from crowding. Widths come from the caller (measured at the
/// font size the draw uses) or from `estimated_unit_width`. Each new line
/// sweeps down and forward so the camera never reverses direction.
const WORD_GAP_PX: f32 = 200.0;
const WORD_STEP_MIN: f32 = 360.0;
/// Width assumed per character when the caller cannot measure text: roughly
/// half an em of the 190 px display face.
const ESTIMATED_CHAR_PX: f32 = 90.0;
/// New-line drop. The tallest ladder rung measures 253 px at 1080p (Segoe UI
/// bold, `GetTextExtentPoint32W`), and the stable jitter can pull two
/// neighbours 63 px together, so 360 still leaves every line box apart.
const LINE_STEP_Y: f32 = 360.0;
const LINE_SWEEP_X: f32 = 220.0;

/// Stable SplitMix64-derived vertical jitter in `[-32.0, 31.0]` logical px.
/// Deterministic across builds, platforms, and runs (no randomized Hasher seed).
fn stable_jitter_y(idx: usize) -> f32 {
    let mut x = (idx as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    (x % 64) as f32 - 32.0
}

/// Fallback width estimate for one unit when the caller cannot measure text.
fn estimated_unit_width(text: &str) -> f32 {
    text.chars().count() as f32 * ESTIMATED_CHAR_PX
}

/// Centre-to-centre step between two adjacent units on the same line: the
/// half-widths of both boxes plus the gap, never below the editorial floor.
fn word_step(left_w: f32, right_w: f32) -> f32 {
    ((left_w + right_w) * 0.5 + WORD_GAP_PX).max(WORD_STEP_MIN)
}

/// Cubic ease-out: leaves quickly, settles into the point.
pub fn ease_out(s: f32) -> f32 {
    let s = s.clamp(0.0, 1.0);
    1.0 - (1.0 - s).powi(3)
}

/// Camera over the plane. `settled` is `0.0` at the previous point and `1.0`
/// arrived at the current one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    pub x: f32,
    pub y: f32,
    pub settled: f32,
}

/// Camera interpolated from `prev` to `curr` over an `ease_ms` window.
///
/// The first unit (`is_first`) has no previous point, so it starts settled
/// instead of sliding in from nowhere.
pub fn camera_between(
    prev: (f32, f32),
    curr: (f32, f32),
    is_first: bool,
    age_ms: u64,
    ease_ms: f32,
) -> Camera {
    let (cx, cy) = curr;
    let (px, py) = if is_first { curr } else { prev };
    let e = if is_first {
        1.0
    } else {
        ease_out(age_ms as f32 / ease_ms.max(1.0))
    };
    Camera {
        x: px + (cx - px) * e,
        y: py + (cy - py) * e,
        settled: e,
    }
}

/// Alpha of the unit the camera is leaving: a depth cue that fades as the
/// camera arrives, so only one word is ever fully lit.
pub fn previous_alpha(settled: f32) -> f32 {
    0.13 + 0.58 * (1.0 - settled.clamp(0.0, 1.0))
}

/// Alpha of the incoming unit: the whole-word reveal, linear over the active
/// unit's ease window. Deliberately not a per-character sweep.
pub fn reveal(age_ms: u64, ease_ms: f32) -> f32 {
    (age_ms as f32 / ease_ms.max(1.0)).clamp(0.0, 1.0)
}

/// Ease window for a unit lasting `duration_ms`: the camera travel and the word
/// reveal share it, so the incoming word is fully lit exactly when the camera
/// settles under it.
///
/// WordSync words are short and arrive in bursts, so the window is a tight
/// fraction of the unit, bounded low enough to stay visible and high enough to
/// stay smooth. A line is on screen far longer; a lazier fraction with a longer
/// floor and ceiling reads as one continuous glide instead of a twitch.
fn ease_ms(duration_ms: u64, word_timed: bool) -> f32 {
    let d = duration_ms as f32;
    if word_timed {
        (d * 0.42).clamp(75.0, 240.0)
    } else {
        (d * 0.45).clamp(180.0, 280.0)
    }
}

/// How long a unit stays current: the gap to the next unit's start. The last
/// unit, and a unit whose successor shares (or precedes) its start, have no
/// measurable gap and take `fallback_ms`.
///
/// This is the ease view of a unit. The visible end is a separate question and
/// lives in `unit_end_ms`, so a provider's end timestamp never disturbs the
/// adaptive ease from 2.1.
fn unit_duration_ms(start_ms: u64, next_start_ms: Option<u64>, fallback_ms: u64) -> u64 {
    match next_start_ms {
        Some(next) if next > start_ms => next - start_ms,
        _ => fallback_ms,
    }
}

/// When a unit stops being on screen.
///
/// A word ends where the next word starts. The last word of a line has no
/// successor inside it: it takes the line's published end, or a bounded guess
/// towards the next unit so a long instrumental gap cannot keep one word lit
/// for a verse. A line unit is bounded the same way, with a longer cap because
/// a line is meant to own more of the screen.
///
/// The bounds are the whole point: an end is a display lifetime, not a claim
/// about the song, and the provider's own end always wins when it has one.
fn unit_end_ms(
    start_ms: u64,
    next_start_ms: Option<u64>,
    line_end_ms: Option<u64>,
    last_in_line: bool,
    word: bool,
) -> u64 {
    if word && !last_in_line {
        if let Some(next) = next_start_ms.filter(|next| *next > start_ms) {
            return next;
        }
    }
    if let Some(end) = line_end_ms.filter(|end| *end > start_ms) {
        return end;
    }
    let cap = if word {
        WORD_END_CAP_MS
    } else {
        LINE_END_CAP_MS
    };
    let until_next = next_start_ms
        .filter(|next| *next > start_ms)
        .map_or(cap, |next| (next - start_ms).min(cap));
    start_ms + until_next
}

/// Opacity of a unit during its pre-roll: 0 at the start of the window, 1 when
/// it begins.
fn preroll_alpha(start_ms: u64, at_ms: u64) -> f32 {
    let left = start_ms.saturating_sub(at_ms);
    (1.0 - left as f32 / PREROLL_MS as f32).clamp(0.0, 1.0)
}

/// When a whole-line unit ends in line timing.
///
/// The real span wins over every guess: the next line's start, or a published
/// end clamped so it can never run past it. No word-count budget applies here:
/// that cap exists to bound synthesized words, and a line is one unit that owns
/// its whole duration. The last line has no successor, so it keeps the
/// existing bounded guess.
fn line_unit_end_ms(start_ms: u64, next_start_ms: Option<u64>, line_end_ms: Option<u64>) -> u64 {
    let next = next_start_ms.filter(|next| *next > start_ms);
    if let Some(end) = line_end_ms.filter(|end| *end > start_ms) {
        return next.map_or(end, |next| end.min(next));
    }
    match next {
        Some(next) => next,
        None => start_ms + LINE_END_CAP_MS,
    }
}

/// The unit playback is on, and how long it has been on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Active {
    pub index: usize,
    pub age_ms: u64,
}

/// What the kinetic view shows at one instant.
///
/// A pure result of position, play state and the clock's end hold: no
/// hysteresis and no internal time, so a pause or a backward seek lands in
/// exactly the phase playback would have reached.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MotionPhase {
    /// Nothing to show: text hidden, background only.
    Idle,
    /// The next unit is about to start: it fades in while the camera travels.
    PreRoll { index: usize, alpha: f32 },
    /// The active unit is fully lit.
    Active { index: usize, alpha: f32 },
    /// The active unit has ended and fades out.
    FadingOut { index: usize, alpha: f32 },
}

impl MotionPhase {
    /// The unit this phase shows, if any.
    pub fn index(self) -> Option<usize> {
        match self {
            Self::Idle => None,
            Self::PreRoll { index, .. }
            | Self::Active { index, .. }
            | Self::FadingOut { index, .. } => Some(index),
        }
    }

    /// Opacity of the shown unit.
    pub fn alpha(self) -> f32 {
        match self {
            Self::Idle => 0.0,
            Self::PreRoll { alpha, .. }
            | Self::Active { alpha, .. }
            | Self::FadingOut { alpha, .. } => alpha,
        }
    }
}

/// The units one frame draws, in ascending index order with the alpha each is
/// painted at.
///
/// Fixed size on purpose: the window is rebuilt every frame at 60 Hz, so it
/// must not allocate. Four is the most `Track::visible_words` can emit: two
/// trailing units, the centre, and one leading unit.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VisibleWindow {
    items: [(usize, f32); Self::MAX],
    len: usize,
}

impl VisibleWindow {
    /// Capacity: the structural bound on drawn units per frame.
    pub const MAX: usize = 4;

    /// The drawn units, ascending by index.
    pub fn items(&self) -> &[(usize, f32)] {
        &self.items[..self.len]
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Add one unit unless it is invisible or the window is full. The bound is
    /// structural: a caller can never overflow it. An alpha below 0.005 is
    /// indistinguishable from the background, so it is not a drawn unit.
    fn push(&mut self, index: usize, alpha: f32) {
        if alpha < 0.005 || self.len == self.items.len() {
            return;
        }
        self.items[self.len] = (index, alpha);
        self.len += 1;
    }
}

/// The teleprompter's scroll at one instant, for line timing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LineScroll {
    /// The line the stack is scrolling into: the latest line whose scroll
    /// window has begun (`start - LOOKAHEAD_MS`).
    pub into: usize,
    /// Eased progress: 0 = the previous line still centred, 1 = arrived.
    pub progress: f32,
}

/// One line of the teleprompter window.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LineSlot {
    pub index: usize,
    /// Offset from the screen's vertical centre, logical px: -H above, +H below.
    pub dy: f32,
    pub alpha: f32,
}

/// The lines one line-mode frame draws: previous above, current centred, next
/// below. Fixed size like [`VisibleWindow`]: rebuilt every frame, never
/// allocated.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LineWindow {
    slots: [LineSlot; Self::MAX],
    len: usize,
}

impl LineWindow {
    /// Capacity: previous, current and next.
    pub const MAX: usize = 3;

    pub fn items(&self) -> &[LineSlot] {
        &self.slots[..self.len]
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Add one slot unless it is invisible or the window is full.
    fn push(&mut self, index: usize, dy: f32, alpha: f32) {
        if alpha < 0.005 || self.len == self.slots.len() {
            return;
        }
        self.slots[self.len] = LineSlot { index, dy, alpha };
        self.len += 1;
    }
}

/// How present a line still is at `at_ms` after it ended: 1 through the hold,
/// then the 500 ms fade, then gone. The same windows `state` gives the active
/// unit, so the teleprompter's ghost agrees with the phase machine.
fn line_presence(end_ms: u64, at_ms: u64) -> f32 {
    let after = at_ms.saturating_sub(end_ms);
    if after <= HOLD_AFTER_END_MS {
        1.0
    } else if after <= HOLD_AFTER_END_MS + FADE_OUT_MS {
        1.0 - (after - HOLD_AFTER_END_MS) as f32 / FADE_OUT_MS as f32
    } else {
        0.0
    }
}

/// One plane unit: a word when the document has word timings (or synthesized
/// words for LineSync/Estimated), otherwise a line.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Unit {
    start_ms: u64,
    /// When the text stops being on screen.
    end_ms: u64,
    /// Gap to the next unit's start, with a fallback where there is none.
    duration_ms: u64,
    line: usize,
    word: Option<usize>,
    /// Byte range inside `lyrics.lines[line].text` for synthesized word units.
    synth_range: Option<(usize, usize)>,
    /// Deterministic forward-editorial-flow plane coordinates (logical px).
    x: f32,
    y: f32,
}

/// The text of one unit, borrowed from the document it was built from. The
/// one definition shared by the plane's width measurement and the trace.
fn unit_text<'a>(lyrics: &'a Lyrics, unit: &Unit) -> &'a str {
    match (unit.word, unit.synth_range) {
        (Some(w), _) => lyrics
            .words
            .get(unit.line)
            .and_then(|ws| ws.get(w))
            .map_or("", |word| word.text.trim()),
        (None, Some((s, e))) => lyrics
            .lines
            .get(unit.line)
            .and_then(|line| line.text.get(s..e))
            .unwrap_or(""),
        (None, None) => lyrics
            .lines
            .get(unit.line)
            .map_or("", |line| line.text.as_str()),
    }
}

/// Per-word fallback timing coefficients when a LineSync/Estimated line has no
/// published `end_ms`.
const SYNTH_MS_PER_WORD: u64 = 420;
const SYNTH_BASE_MS: u64 = 350;

/// Additional syllable weight added when a word carries a pause punctuation mark
/// (`,`, `;`, or em-dash `—`).
const SYNTH_PUNCT_HOLD: f64 = 0.35;

/// Weight multiplier for short English function words (connectors).
const SYNTH_CONNECTOR_FACTOR: f64 = 0.65;

/// Short 1-2 character English connector words that receive reduced weight.
const SHORT_CONNECTORS: &[&str] = &[
    "a", "i", "of", "to", "in", "on", "at", "by", "as", "an", "or", "is", "it", "be", "we", "me",
    "my", "no", "so", "up", "if", "do", "go",
];

fn is_vowel(c: char) -> bool {
    matches!(c.to_ascii_lowercase(), 'a' | 'e' | 'i' | 'o' | 'u' | 'y')
}

/// Estimate syllable count as contiguous ASCII vowel clusters (minimum 1).
/// Works for English and romanized Indian/international lyrics (e.g. `KALYANI`).
pub fn syllable_estimate(word: &str) -> u32 {
    let mut clusters = 0u32;
    let mut in_vowel = false;
    for ch in word.chars() {
        if !ch.is_alphabetic() {
            continue;
        }
        let v = is_vowel(ch);
        if v && !in_vowel {
            clusters += 1;
        }
        in_vowel = v;
    }
    clusters.max(1)
}

/// Compute the proportional timing weight for one word in a synthesized line.
pub fn word_synth_weight(word: &str) -> f64 {
    let mut weight = f64::from(syllable_estimate(word));
    let cleaned: String = word
        .chars()
        .filter(|c| c.is_alphabetic())
        .flat_map(char::to_lowercase)
        .collect();
    if SHORT_CONNECTORS.contains(&cleaned.as_str()) {
        weight *= SYNTH_CONNECTOR_FACTOR;
    }
    if word.contains(',') || word.contains(';') || word.contains('—') {
        weight += SYNTH_PUNCT_HOLD;
    }
    weight.max(0.01)
}

/// Split a line into non-whitespace byte ranges `(start, end)`.
fn split_word_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if let Some(s) = start.take() {
                ranges.push((s, idx));
            }
        } else if start.is_none() {
            start = Some(idx);
        }
    }
    if let Some(s) = start {
        ranges.push((s, text.len()));
    }
    ranges
}

/// Compute the display end timestamp for a synthesized LineSync/Estimated line.
pub fn synthesized_line_end_ms(
    start_ms: u64,
    line_end_ms: Option<u64>,
    next_line_start_ms: Option<u64>,
    word_count: usize,
) -> u64 {
    if let Some(end) = line_end_ms.filter(|end| *end > start_ms) {
        return end;
    }
    let cap = (word_count as u64)
        .saturating_mul(SYNTH_MS_PER_WORD)
        .saturating_add(SYNTH_BASE_MS);
    let span = match next_line_start_ms {
        Some(next) if next > start_ms => (next - start_ms).min(cap),
        _ => cap,
    };
    start_ms.saturating_add(span)
}

/// Whether a line's word cues cover every word of its text. A line with fewer
/// cues than words is only partially timed, and is drawn whole rather than
/// letting the missing words disappear.
fn words_cover_line(line: &crate::lrc::Line, words: &[crate::lrc::Word]) -> bool {
    words.len() >= line.text.split_whitespace().count()
}

/// The lyrics flattened into the sequence of things the plane animates.
///
/// Line-only documents give one unit per line when synthesis is disabled, or
/// syllable-weighted synthesized word units when synthesis is enabled (default).
/// Word-timed documents give one unit per word; a line that carries no words
/// (an instrumental marker, or a mixed document) is handled as a LineSync line,
/// so the index sequence is total and a seek never lands in a hole.
#[derive(Clone, Debug, Default)]
pub struct Track {
    units: Vec<Unit>,
    word_timed: bool,
    synthesized: bool,
    /// Built as whole-line units (3.6 line timing): neighbours are lines, not
    /// words, and the lookahead applies as it does to words.
    line_units: bool,
}

impl Track {
    pub fn from_lyrics(lyrics: &Lyrics) -> Self {
        Self::from_lyrics_with_synth(lyrics, true)
    }

    pub fn from_lyrics_with_synth(lyrics: &Lyrics, synth_enabled: bool) -> Self {
        Self::from_lyrics_measured(lyrics, synth_enabled, &mut estimated_unit_width)
    }

    /// Like [`Self::from_lyrics_with_synth`], but every unit's drawn width is
    /// measured by `measure` (logical px) instead of estimated. The app passes
    /// the same ladder-sized extent the draw uses, so the plane spaces words by
    /// what is actually painted. Coordinates stay a pure, deterministic
    /// function of the document, the synth switch and the measured widths.
    pub fn from_lyrics_measured(
        lyrics: &Lyrics,
        synth_enabled: bool,
        measure: &mut dyn FnMut(&str) -> f32,
    ) -> Self {
        Self::from_lyrics_measured_mode(lyrics, synth_enabled, false, measure)
    }

    /// The full builder. `line_spans` is the 3.6 line timing: a line-only
    /// document becomes one unit per line, whose end is the real line span
    /// (next start, or a published end clamped to it) rather than the
    /// synthesized word budget. Word-timed documents ignore it: their words
    /// are always the units.
    pub fn from_lyrics_measured_mode(
        lyrics: &Lyrics,
        synth_enabled: bool,
        line_spans: bool,
        measure: &mut dyn FnMut(&str) -> f32,
    ) -> Self {
        // Plain text carries no positions: every line would sit at zero and the
        // plane would pin on the last one. Nothing to animate.
        if !lyrics.is_synced() {
            return Self::default();
        }
        let mut units = Vec::with_capacity(lyrics.lines.len());
        let mut word_timed = false;
        let mut synthesized = false;
        let mut is_synth_unit = Vec::with_capacity(lyrics.lines.len());
        for (line_index, line) in lyrics.lines.iter().enumerate() {
            let words = lyrics.words.get(line_index).map_or(&[][..], Vec::as_slice);
            if lyrics.timing == TimingQuality::WordSync && !words.is_empty() {
                if !words_cover_line(line, words) {
                    // Partial word cues: keep the line intact instead of
                    // dropping its untimed words or inventing a sweep for them.
                    units.push(Unit {
                        start_ms: line.at_ms,
                        end_ms: 0,
                        duration_ms: 0,
                        line: line_index,
                        word: None,
                        synth_range: None,
                        x: 0.0,
                        y: 0.0,
                    });
                    is_synth_unit.push(false);
                    continue;
                }
                word_timed = true;
                for (word_index, word) in words.iter().enumerate() {
                    units.push(Unit {
                        start_ms: word.at_ms,
                        end_ms: 0,
                        duration_ms: 0,
                        line: line_index,
                        word: Some(word_index),
                        synth_range: None,
                        x: 0.0,
                        y: 0.0,
                    });
                    is_synth_unit.push(false);
                }
            } else if line_spans {
                // One unit for the whole line. Its end is filled in below,
                // after the sequence is known.
                units.push(Unit {
                    start_ms: line.at_ms,
                    end_ms: 0,
                    duration_ms: 0,
                    line: line_index,
                    word: None,
                    synth_range: None,
                    x: 0.0,
                    y: 0.0,
                });
                is_synth_unit.push(false);
            } else if synth_enabled {
                let ranges = split_word_ranges(&line.text);
                if ranges.is_empty() {
                    units.push(Unit {
                        start_ms: line.at_ms,
                        end_ms: 0,
                        duration_ms: 0,
                        line: line_index,
                        word: None,
                        synth_range: None,
                        x: 0.0,
                        y: 0.0,
                    });
                    is_synth_unit.push(false);
                } else {
                    synthesized = true;
                    let next_line_start = lyrics.lines.get(line_index + 1).map(|l| l.at_ms);
                    let effective_end = synthesized_line_end_ms(
                        line.at_ms,
                        line.end_ms,
                        next_line_start,
                        ranges.len(),
                    );
                    let span_ms = effective_end.saturating_sub(line.at_ms);
                    let weights: Vec<f64> = ranges
                        .iter()
                        .map(|&(s, e)| word_synth_weight(&line.text[s..e]))
                        .collect();
                    let total_weight: f64 = weights.iter().sum();
                    let mut cum = 0.0;
                    let mut prev_end = line.at_ms;
                    for (k, (&range, &w)) in ranges.iter().zip(weights.iter()).enumerate() {
                        let start_ms = if k == 0 {
                            line.at_ms
                        } else {
                            let raw = line.at_ms
                                + ((span_ms as f64) * (cum / total_weight)).round() as u64;
                            raw.max(prev_end).min(effective_end)
                        };
                        cum += w;
                        let end_ms = if k + 1 == ranges.len() {
                            effective_end
                        } else {
                            let raw = line.at_ms
                                + ((span_ms as f64) * (cum / total_weight)).round() as u64;
                            raw.max(start_ms).min(effective_end)
                        };
                        prev_end = end_ms;
                        units.push(Unit {
                            start_ms,
                            end_ms,
                            duration_ms: 0,
                            line: line_index,
                            word: None,
                            synth_range: Some(range),
                            x: 0.0,
                            y: 0.0,
                        });
                        is_synth_unit.push(true);
                    }
                }
            } else {
                units.push(Unit {
                    start_ms: line.at_ms,
                    end_ms: 0,
                    duration_ms: 0,
                    line: line_index,
                    word: None,
                    synth_range: None,
                    x: 0.0,
                    y: 0.0,
                });
                is_synth_unit.push(false);
            }
        }
        // Duration and end are properties of the sequence, not of one line, so
        // they are filled after the flattening: every unit lasts until the next
        // starts, and stops when its line or its cap says so.
        let fallback_ms = if lyrics.timing == TimingQuality::WordSync || synthesized {
            WORD_FALLBACK_MS
        } else {
            LINE_FALLBACK_MS
        };
        // Each unit is measured once: the plane is a function of the widths,
        // and the closure may be as expensive as a text layout.
        let widths: Vec<f32> = units
            .iter()
            .map(|unit| measure(unit_text(lyrics, unit)).max(0.0))
            .collect();
        let mut x = 0.0f32;
        let mut base_y = 0.0f32;
        let mut prev_line: Option<usize> = None;
        for i in 0..units.len() {
            let line = units[i].line;
            if let Some(pl) = prev_line {
                if line != pl {
                    base_y += LINE_STEP_Y;
                    x += LINE_SWEEP_X;
                } else {
                    x += word_step(widths[i - 1], widths[i]);
                }
            }
            units[i].x = x;
            units[i].y = base_y + stable_jitter_y(i);
            prev_line = Some(line);

            let start_ms = units[i].start_ms;
            let next = units.get(i + 1).map(|u| u.start_ms);
            units[i].duration_ms = unit_duration_ms(start_ms, next, fallback_ms);
            if !is_synth_unit[i] {
                let word = units[i].word;
                let line_end = lyrics.lines.get(line).and_then(|l| l.end_ms);
                let last_in_line = word.is_none_or(|w| {
                    lyrics
                        .words
                        .get(line)
                        .is_none_or(|words| w + 1 >= words.len())
                });
                units[i].end_ms =
                    unit_end_ms(start_ms, next, line_end, last_in_line, word.is_some());
                if line_spans && word.is_none() {
                    // Line timing owns the whole line: no word-budget cap, and
                    // a published end never runs past the next line.
                    units[i].end_ms = line_unit_end_ms(start_ms, next, line_end);
                }
            }
        }
        // The final unit owns the tail of the track. When its line publishes no
        // end, a known track length is the honest end: a reading line paced to
        // the end of a long document must not fade at the 4 s line cap (or at
        // the synthesized word budget) while the clock still holds at the end.
        // An unknown or zero length keeps the bounded guess, and an explicit
        // end still wins.
        if let Some(last) = units.len().checked_sub(1) {
            let start_ms = units[last].start_ms;
            let published = lyrics
                .lines
                .get(units[last].line)
                .and_then(|line| line.end_ms)
                .is_some_and(|end| end > start_ms);
            if !published {
                let duration = lyrics.duration_ms.filter(|d| *d > start_ms);
                units[last].end_ms = duration.unwrap_or(units[last].end_ms);
            }
        }
        Self {
            units,
            word_timed,
            synthesized,
            line_units: line_spans && !word_timed,
        }
    }

    pub fn len(&self) -> usize {
        self.units.len()
    }

    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    /// Whether the plane is animating words from genuine word timestamps.
    pub fn is_word_timed(&self) -> bool {
        self.word_timed
    }

    /// Whether the track contains syllable-weighted synthesized word units.
    pub fn is_synthesized(&self) -> bool {
        self.synthesized
    }

    /// Whether the units are whole lines (3.6 line timing).
    pub fn is_line_units(&self) -> bool {
        self.line_units
    }

    /// The last unit whose start has passed. `None` before the first unit,
    /// exactly like the band's line selection.
    pub fn active(&self, pos_ms: u64) -> Option<Active> {
        // Scanned in document order rather than binary-searched: a provider's
        // word list is *usually* sorted, and a linear scan is correct even when
        // it is not. The list is a few hundred entries.
        let (index, unit) = self
            .units
            .iter()
            .enumerate()
            .rev()
            .find(|(_, u)| u.start_ms <= pos_ms)?;
        Some(Active {
            index,
            age_ms: pos_ms - unit.start_ms,
        })
    }

    /// When unit `index` starts.
    pub fn start_ms(&self, index: usize) -> Option<u64> {
        self.units.get(index).map(|u| u.start_ms)
    }

    /// The ease window for unit `index`, from its own duration.
    pub fn ease_ms(&self, index: usize) -> f32 {
        self.units.get(index).map_or(LINE_FALLBACK_MS as f32, |u| {
            ease_ms(u.duration_ms, self.word_timed || self.synthesized)
        })
    }

    /// The ease window of the unit active at `pos_ms`. Before the first unit it
    /// is the first unit's window: the hold-on-the-first-line frame still fades.
    pub fn ease_ms_for_active(&self, pos_ms: u64) -> f32 {
        self.ease_ms(self.active(pos_ms).map_or(0, |a| a.index))
    }

    /// Deterministic plane coordinates of unit `index` (logical px).
    pub fn point(&self, index: usize) -> (f32, f32) {
        self.units.get(index).map_or((0.0, 0.0), |u| (u.x, u.y))
    }

    /// Where the camera is at `at_ms`, with the WordSync lookahead applied.
    ///
    /// Selection, reveal and the lyric trace stay anchored at `at_ms`; only the
    /// camera leads. Reduced motion has no lookahead and snaps to the selected
    /// unit, leaving the word cross-fade as the only motion.
    pub fn camera_at(&self, at_ms: u64, reduced: bool) -> Camera {
        let index = self.active(at_ms).map_or(0, |a| a.index);
        if reduced {
            let (x, y) = self.point(index);
            return Camera { x, y, settled: 1.0 };
        }
        match self.active(self.camera_pos(at_ms)) {
            Some(a) => {
                let curr = self.point(a.index);
                let prev = self.point(a.index.saturating_sub(1));
                camera_between(prev, curr, a.index == 0, a.age_ms, self.ease_ms(a.index))
            }
            None => {
                // Before the first unit: hold on it, settled and dim.
                let (x, y) = self.point(0);
                Camera { x, y, settled: 1.0 }
            }
        }
    }

    /// The position the camera is evaluated at: `at_ms` plus the WordSync
    /// lookahead, clamped to the track's span so it can never select past the
    /// last unit or run backwards. Line units get the same 30 ms lead: the
    /// camera centres the active line the way it centres a word.
    fn camera_pos(&self, at_ms: u64) -> u64 {
        if !(self.word_timed || self.synthesized || self.line_units) {
            return at_ms;
        }
        let end = self.units.last().map_or(at_ms, |u| u.start_ms);
        at_ms.saturating_add(LOOKAHEAD_MS).min(end).max(at_ms)
    }

    /// When unit `index` stops being on screen.
    pub fn end_ms(&self, index: usize) -> u64 {
        self.units.get(index).map_or(0, |u| u.end_ms)
    }

    /// How far through unit `index` playback is, `0.0..=1.0`: the karaoke
    /// fraction line timing sweeps across the whole line. A unit with no span
    /// reads as complete rather than dividing by zero.
    pub fn unit_fill(&self, index: usize, at_ms: u64) -> f32 {
        match self.units.get(index) {
            Some(unit) if unit.end_ms > unit.start_ms => ((at_ms.saturating_sub(unit.start_ms))
                as f32
                / (unit.end_ms - unit.start_ms) as f32)
                .clamp(0.0, 1.0),
            Some(_) => 1.0,
            None => 0.0,
        }
    }

    /// The lyric line unit `index` belongs to.
    pub fn line(&self, index: usize) -> Option<usize> {
        self.units.get(index).map(|u| u.line)
    }

    /// What to show at `at_ms`.
    ///
    /// `is_playing` is the clock's own "the timeline is advancing", not the
    /// player's claim, so it agrees with the position handed in. `held_at_end`
    /// is the clock's end hold: the bar is finished even though it is not
    /// running, and the lyric must still fade out rather than freeze.
    ///
    /// Precedence, in order: a pause holds any unit up to 2 s past its end;
    /// otherwise a unit is active up to 1.5 s past its end, fades for 500 ms,
    /// and then either pre-rolls the next unit (within 250 ms of its start) or
    /// goes idle. Before the first unit the same 250 ms window pre-rolls it.
    pub fn state(&self, at_ms: u64, is_playing: bool, held_at_end: bool) -> MotionPhase {
        let active = self.active(at_ms);
        // A pause freezes what is on screen: a word that is up never fades out,
        // and a bridge has no word to hold.
        if !is_playing && !held_at_end {
            return match active {
                Some(a) if at_ms <= self.end_ms(a.index).saturating_add(PAUSED_HOLD_MS) => {
                    MotionPhase::Active {
                        index: a.index,
                        alpha: 1.0,
                    }
                }
                _ => MotionPhase::Idle,
            };
        }
        let Some(a) = active else {
            // Pre-intro: roll in the first unit only when it is close.
            let first = self.start_ms(0).unwrap_or(u64::MAX);
            return if first.saturating_sub(at_ms) <= PREROLL_MS {
                MotionPhase::PreRoll {
                    index: 0,
                    alpha: preroll_alpha(first, at_ms),
                }
            } else {
                MotionPhase::Idle
            };
        };
        let after = at_ms.saturating_sub(self.end_ms(a.index));
        if after <= HOLD_AFTER_END_MS {
            return MotionPhase::Active {
                index: a.index,
                alpha: 1.0,
            };
        }
        if after <= HOLD_AFTER_END_MS + FADE_OUT_MS {
            return MotionPhase::FadingOut {
                index: a.index,
                alpha: 1.0 - (after - HOLD_AFTER_END_MS) as f32 / FADE_OUT_MS as f32,
            };
        }
        match self.units.get(a.index + 1) {
            Some(next) if next.start_ms.saturating_sub(at_ms) <= PREROLL_MS => {
                MotionPhase::PreRoll {
                    index: a.index + 1,
                    alpha: preroll_alpha(next.start_ms, at_ms),
                }
            }
            _ => MotionPhase::Idle,
        }
    }

    /// The units to draw at this phase, at most four, with the alpha each is
    /// painted at. The phase comes from `state`: this decides what stays
    /// visible around its centre, never re-derives the phase.
    ///
    /// `cam_settled` is `Camera::settled`. While the camera travels, the unit
    /// it is leaving and the one before it remain as depth cues; once it
    /// arrives they collapse to a single ghost. A leading unit is a neighbour
    /// only when it is close: within 1.5 s of the centre's end for words, or of
    /// the current position for lines (whose end *is* the next start). Beyond
    /// that it is the next lyric, not the tail of this one. `at_ms` is used by
    /// the line rule only; the word window stays a pure function of the phase
    /// and the camera.
    pub fn visible_words(&self, at_ms: u64, phase: MotionPhase, cam_settled: f32) -> VisibleWindow {
        let n = self.units.len();
        let settled = cam_settled.clamp(0.0, 1.0);
        let mut out = VisibleWindow::default();
        let Some(center) = phase.index() else {
            return out; // Idle: text hidden.
        };
        if center >= n {
            return out;
        }
        // The unit after the centre, ONLY if it is a neighbour: same line for
        // words, the following line in line timing, and never across a bridge
        // (> 1500 ms). No forward spoiler across a line break in word mode.
        let next = if center + 1 < n
            && (self.line_units || self.units[center + 1].line == self.units[center].line)
        {
            let next_start = self.start_ms(center + 1).unwrap_or(u64::MAX);
            let gap = if self.line_units {
                next_start.saturating_sub(at_ms)
            } else {
                next_start.saturating_sub(self.end_ms(center))
            };
            Some(if gap > NEIGHBOR_FADE_MS {
                0.0
            } else {
                NEXT_HINT_ALPHA
            })
        } else {
            None
        };
        match phase {
            MotionPhase::Idle => {}
            MotionPhase::PreRoll { .. } => {
                // Only the upcoming unit and its same-line successor.
                out.push(center, phase.alpha());
                if let Some(alpha) = next {
                    out.push(center + 1, alpha);
                }
            }
            MotionPhase::Active { .. } | MotionPhase::FadingOut { .. } => {
                // i-2 and beyond dropped entirely.
                if center >= 1 {
                    out.push(center - 1, previous_alpha(settled));
                }
                out.push(center, phase.alpha());
                if let Some(alpha) = next {
                    out.push(center + 1, alpha);
                }
            }
        }
        out
    }

    /// The teleprompter scroll at `at_ms`: the latest line whose scroll window
    /// has begun, and the eased progress into it.
    ///
    /// Each line's scroll starts 30 ms before its start (the camera's
    /// lookahead) and runs [`LINE_SCROLL_MS`], ease-out cubic. Reduced motion
    /// snaps at the line's start instead: same end states, no travel.
    pub fn line_scroll(&self, at_ms: u64, reduced: bool) -> LineScroll {
        let mut into = 0;
        for (i, unit) in self.units.iter().enumerate() {
            if unit.start_ms.saturating_sub(LOOKAHEAD_MS) <= at_ms {
                into = i;
            } else {
                break;
            }
        }
        let Some(start) = self.start_ms(into) else {
            return LineScroll {
                into: 0,
                progress: 0.0,
            };
        };
        let progress = if reduced {
            if at_ms >= start {
                1.0
            } else {
                0.0
            }
        } else {
            // Short lines: finish before the next line's transition begins
            // instead of stacking two scrolls. The baseline is the cap.
            let span = self.start_ms(into + 1).map_or(LINE_SCROLL_MS, |next| {
                next.saturating_sub(start).min(LINE_SCROLL_MS)
            });
            ease_out(
                at_ms.saturating_sub(start.saturating_sub(LOOKAHEAD_MS)) as f32
                    / span.max(1) as f32,
            )
        };
        LineScroll { into, progress }
    }

    /// The vertical teleprompter window at `at_ms`: previous line above,
    /// current centred, next below, scrolled by the transition into the
    /// current line. Positions are exactly `-H`, `0` and `+H` at rest, with
    /// `H = LINE_STEP_Y`.
    ///
    /// The alpha of a slot is a function of its position: active at the
    /// centre, the existing ghost at `-H`, the next hint at `+H`. A line's own
    /// presence (its hold and 500 ms fade after its end) multiplies in, so a
    /// finished line leaves exactly when the phase machine says it does.
    pub fn line_window(&self, at_ms: u64, reduced: bool) -> LineWindow {
        let mut out = LineWindow::default();
        if self.units.is_empty() {
            return out;
        }
        // Before the first line, nothing until it is a neighbour.
        if self.active(at_ms).is_none()
            && self.start_ms(0).unwrap_or(u64::MAX).saturating_sub(at_ms) > NEIGHBOR_FADE_MS
        {
            return out;
        }
        let LineScroll { into, progress } = self.line_scroll(at_ms, reduced);
        let s = progress.clamp(0.0, 1.0);
        if into >= 1 {
            let presence = line_presence(self.end_ms(into - 1), at_ms);
            let outgoing = 1.0 + (previous_alpha(1.0) - 1.0) * s;
            out.push(into - 1, -LINE_STEP_Y * s, outgoing * presence);
        }
        let incoming = NEXT_HINT_ALPHA + (1.0 - NEXT_HINT_ALPHA) * s;
        out.push(
            into,
            LINE_STEP_Y * (1.0 - s),
            incoming * line_presence(self.end_ms(into), at_ms),
        );
        if into + 1 < self.len()
            && ((s > 0.0 && s < 1.0)
                || self
                    .start_ms(into + 1)
                    .unwrap_or(u64::MAX)
                    .saturating_sub(at_ms)
                    <= NEIGHBOR_FADE_MS)
        {
            out.push(into + 1, LINE_STEP_Y * (2.0 - s), NEXT_HINT_ALPHA);
        }
        out
    }

    /// Camera during pre-roll: travels from the previous point onto `index`
    /// over the pre-roll window. Reduced motion snaps onto the upcoming unit
    /// without travel, while its text still fades in.
    pub fn preroll_camera(&self, at_ms: u64, index: usize, reduced: bool) -> Camera {
        if reduced {
            let (x, y) = self.point(index);
            return Camera { x, y, settled: 1.0 };
        }
        let start = self.start_ms(index).unwrap_or(at_ms);
        let from = start.saturating_sub(PREROLL_MS);
        let curr = self.point(index);
        let prev = self.point(index.saturating_sub(1));
        camera_between(
            prev,
            curr,
            index == 0,
            at_ms.saturating_sub(from),
            PREROLL_MS as f32,
        )
    }

    /// The text of unit `index`, borrowed from the document it was built from.
    pub fn text<'a>(&self, index: usize, lyrics: &'a Lyrics) -> &'a str {
        self.units
            .get(index)
            .map_or("", |unit| unit_text(lyrics, unit))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lrc::Word;

    fn word_doc() -> Lyrics {
        let mut l =
            Lyrics::parse_lrc("[00:01.00]one two three\n[00:09.00]next line\n[00:12.00]third\n")
                .unwrap();
        l.timing = TimingQuality::WordSync;
        l.words = vec![
            vec![
                Word {
                    at_ms: 1_000,
                    text: "one ".into(),
                },
                Word {
                    at_ms: 3_000,
                    text: "two ".into(),
                },
                Word {
                    at_ms: 5_000,
                    text: "three".into(),
                },
            ],
            Vec::new(),
            Vec::new(),
        ];
        l
    }

    #[test]
    fn forward_editorial_flow_moves_right_and_sweeps_down_on_new_line() {
        let l = Lyrics::parse_lrc("[00:01.00]one two three\n[00:05.00]four five\n").unwrap();
        let t = Track::from_lyrics(&l);
        assert_eq!(t.len(), 5);
        // Strictly left → right across every unit (never reverses).
        for i in 0..t.len() - 1 {
            let a = t.point(i);
            let b = t.point(i + 1);
            assert!(
                b.0 > a.0,
                "unit {} x ({}) must be > unit {i} x ({})",
                i + 1,
                b.0,
                a.0
            );
            if t.line(i) == t.line(i + 1) {
                let dx = b.0 - a.0;
                assert!(
                    dx >= WORD_STEP_MIN,
                    "in-line step {dx} below the floor {WORD_STEP_MIN}"
                );
            } else {
                // New-line transition sweeps down and forward.
                assert_eq!(b.0 - a.0, LINE_SWEEP_X);
                assert!(
                    b.1 - a.1 >= LINE_STEP_Y - 64.0,
                    "new-line y drop too small: {} -> {}",
                    a.1,
                    b.1
                );
            }
        }
    }

    /// The overlap fix: adjacent word centres are at least half of both drawn
    /// widths plus the gap apart, whatever the words are.
    #[test]
    fn measured_widths_keep_adjacent_words_apart() {
        let l = Lyrics::parse_lrc("[00:01.00]a b c\n[00:09.00]next\n").unwrap();
        fn measure(text: &str) -> f32 {
            match text {
                "a" => 400.0,
                "b" => 1_200.0,
                "c" => 300.0,
                _ => 100.0,
            }
        }
        let mut m = measure;
        let t = Track::from_lyrics_measured(&l, true, &mut m);
        for (i, (w_a, w_b)) in [(400.0f32, 1_200.0f32), (1_200.0, 300.0)]
            .iter()
            .enumerate()
        {
            let step = t.point(i + 1).0 - t.point(i).0;
            assert!(
                step >= (w_a + w_b) / 2.0 + WORD_GAP_PX,
                "step {step} overlaps {w_a} + {w_b}"
            );
        }
    }

    /// Same document and widths, same coordinates: the plane is pure.
    #[test]
    fn measured_geometry_is_deterministic() {
        let l = Lyrics::parse_lrc("[00:01.00]alpha beta gamma\n[00:04.00]delta\n").unwrap();
        let mut m1 = |t: &str| t.chars().count() as f32 * 111.0;
        let mut m2 = |t: &str| t.chars().count() as f32 * 111.0;
        let a = Track::from_lyrics_measured(&l, true, &mut m1);
        let b = Track::from_lyrics_measured(&l, true, &mut m2);
        assert_eq!(a.len(), b.len());
        for i in 0..a.len() {
            assert_eq!(a.point(i), b.point(i));
        }
    }

    /// The 3.1.1c line: five whitespace-separated words, five synthesized
    /// units, each carrying its own word as text.
    #[test]
    fn the_malayalam_line_splits_into_its_five_words() {
        let l = Lyrics::parse_lrc(
            "[00:10.02]Kaattin Thooval Pole Melle Thazhukaane\n\
             [00:14.47]Moham Poothen Nenchinnullil Mazha Pole\n\
             [00:19.84]Avalude Karimashi Mizhiyundallo\n",
        )
        .unwrap();
        let t = Track::from_lyrics(&l);
        assert!(t.is_synthesized());
        let texts: Vec<&str> = (5..=9).map(|i| t.text(i, &l)).collect();
        assert_eq!(
            texts,
            ["Moham", "Poothen", "Nenchinnullil", "Mazha", "Pole"]
        );
    }

    /// The synthesized span is the word budget, not the whole line: a word is
    /// never stretched across a long line or a bridge.
    #[test]
    fn a_line_span_is_capped_at_the_word_budget() {
        let l = Lyrics::parse_lrc(
            "[00:14.47]Moham Poothen Nenchinnullil Mazha Pole\n[00:19.84]next line\n",
        )
        .unwrap();
        let t = Track::from_lyrics(&l);
        let cap = 5 * SYNTH_MS_PER_WORD + SYNTH_BASE_MS;
        assert_eq!(
            t.end_ms(4),
            14_470 + cap,
            "the Malayalam line caps at 2450 ms"
        );

        let b = Lyrics::parse_lrc("[00:10.00]a b c\n[00:40.00]next\n").unwrap();
        let bt = Track::from_lyrics(&b);
        let cap = 3 * SYNTH_MS_PER_WORD + SYNTH_BASE_MS;
        assert_eq!(bt.end_ms(2), 10_000 + cap, "a 30 s bridge stays capped");
    }

    #[test]
    fn forward_editorial_flow_is_deterministic() {
        let l = Lyrics::parse_lrc("[00:01.00]alpha beta gamma\n[00:04.00]delta epsilon\n").unwrap();
        let a = Track::from_lyrics(&l);
        let b = Track::from_lyrics(&l);
        assert_eq!(a.len(), b.len());
        for i in 0..a.len() {
            assert_eq!(a.point(i), b.point(i));
        }
    }

    #[test]
    fn ease_out_is_monotonic_and_settles() {
        assert_eq!(ease_out(0.0), 0.0);
        assert_eq!(ease_out(1.0), 1.0);
        let mut last = 0.0;
        for i in 0..=20 {
            let v = ease_out(i as f32 / 20.0);
            assert!(v >= last, "ease went backwards at {i}");
            assert!(v >= i as f32 / 20.0, "ease-out must lead linear");
            last = v;
        }
    }

    #[test]
    fn camera_starts_on_the_previous_point_and_arrives() {
        let ease = ease_ms(500, true);
        let prev = (400.0, 10.0);
        let curr = (820.0, -12.0);
        let at_start = camera_between(prev, curr, false, 0, ease);
        assert!((at_start.x - prev.0).abs() < 1e-3 && (at_start.y - prev.1).abs() < 1e-3);
        assert_eq!(at_start.settled, 0.0);

        let settled = camera_between(prev, curr, false, ease as u64, ease);
        assert_eq!(
            settled,
            Camera {
                x: curr.0,
                y: curr.1,
                settled: 1.0
            }
        );

        let half = camera_between(prev, curr, false, (ease / 2.0) as u64, ease);
        assert!(half.x > prev.0 && half.x < curr.0, "camera is between");
        assert!(half.settled > 0.5, "ease-out is past half at half time");
    }

    #[test]
    fn the_first_unit_does_not_slide_in_from_nowhere() {
        let curr = (0.0, -10.0);
        let c = camera_between((999.0, 999.0), curr, true, 0, 100.0);
        assert_eq!((c.x, c.y), curr);
        assert_eq!(c.settled, 1.0);
    }

    #[test]
    fn the_leaving_word_fades_and_the_incoming_one_reveals() {
        let ease = 210.0;
        assert!((previous_alpha(0.0) - 0.71).abs() < 1e-6);
        assert!((previous_alpha(1.0) - 0.13).abs() < 1e-6);
        assert!(previous_alpha(0.5) < previous_alpha(0.0));
        assert_eq!(reveal(0, ease), 0.0);
        assert_eq!(reveal(ease as u64, ease), 1.0);
        assert_eq!(reveal(ease as u64 * 3, ease), 1.0);
        assert!((reveal((ease / 2.0) as u64, ease) - 0.5).abs() < 1e-6);
    }

    /// The adaptive window: tight and bounded for words, lazy and bounded for
    /// lines. These are the acceptance numbers.
    #[test]
    fn ease_follows_the_unit_duration() {
        for (duration, want) in [(100, 75.0), (240, 100.8), (500, 210.0), (1_200, 240.0)] {
            let got = ease_ms(duration, true);
            assert!(
                (got - want).abs() < 1e-3,
                "WordSync {duration} ms -> {got}, want {want}"
            );
        }
        for (duration, want) in [(300, 180.0), (1_000, 280.0), (5_000, 280.0)] {
            let got = ease_ms(duration, false);
            assert!(
                (got - want).abs() < 1e-3,
                "LineSync {duration} ms -> {got}, want {want}"
            );
        }
    }

    #[test]
    fn durations_guard_duplicates_and_fall_back_on_the_last_unit() {
        // `a` and `b` share a start: neither can measure a gap, so both take
        // the fallback. `b` still measures to `c`. (The parser merges equal
        // timestamps, so the duplicate is made here, as a provider could.)
        let mut l = Lyrics::parse_lrc("[00:01.00]a\n[00:05.00]c\n").unwrap();
        l.lines.insert(
            1,
            crate::lrc::Line {
                at_ms: 1_000,
                text: "b".into(),
                end_ms: None,
            },
        );
        let t = Track::from_lyrics_with_synth(&l, false);
        assert_eq!(t.units[0].duration_ms, LINE_FALLBACK_MS);
        assert_eq!(t.units[1].duration_ms, 4_000);
        assert_eq!(t.units[2].duration_ms, LINE_FALLBACK_MS);
        // WordSync's last unit gets the shorter fallback.
        let w = Track::from_lyrics(&word_doc());
        assert_eq!(w.units.last().unwrap().duration_ms, WORD_FALLBACK_MS);
    }

    #[test]
    fn a_frozen_position_gives_the_same_camera_and_reveal() {
        let t = Track::from_lyrics(&word_doc());
        let at = 3_500;
        let active = t.active(at).unwrap();
        let ease = t.ease_ms_for_active(at);
        assert_eq!(ease, t.ease_ms(active.index));
        // No wall clock and no history: a paused player repaints the same frame.
        assert_eq!(t.camera_at(at, false), t.camera_at(at, false));
        assert_eq!(reveal(active.age_ms, ease), reveal(active.age_ms, ease));
    }

    #[test]
    fn a_backward_seek_rewinds_without_history() {
        let t = Track::from_lyrics(&word_doc());
        let late = t.camera_at(5_500, false);
        let early = t.camera_at(1_200, false);
        assert_ne!(early, late);
        // After visiting the late position, the early one is unchanged: the
        // camera is a function of the position, not of the last frame.
        assert_eq!(early, t.camera_at(1_200, false));
    }

    #[test]
    fn reduced_motion_snaps_the_camera_and_skips_the_lookahead() {
        let t = Track::from_lyrics(&word_doc());
        // 30 ms before the second word: the normal camera has already started
        // moving towards it, reduced motion is exactly on the selected one.
        let at = 2_990;
        assert_eq!(t.active(at).unwrap().index, 0);
        let reduced = t.camera_at(at, true);
        assert_eq!(reduced.settled, 1.0);
        assert_eq!((reduced.x, reduced.y), t.point(0));
        let normal = t.camera_at(at, false);
        assert!(normal.settled < 1.0);
        assert_ne!((normal.x, normal.y), t.point(0));
    }

    #[test]
    fn the_word_camera_looks_ahead_but_selection_does_not() {
        let t = Track::from_lyrics(&word_doc());
        let at = 2_990;
        // Selection is still the first word...
        assert_eq!(t.active(at).unwrap().index, 0);
        // ...while the camera is already 30 ms into the second word's travel.
        assert_eq!(
            t.camera_at(at, false),
            camera_between(t.point(0), t.point(1), false, 20, t.ease_ms(1))
        );
        // The lookahead is clamped to the track: past the last start it does
        // not run off the end.
        let last = t.units.last().unwrap().start_ms;
        let last_idx = t.len() - 1;
        assert_eq!(
            t.camera_at(last + 5_000, false),
            camera_between(
                t.point(last_idx - 1),
                t.point(last_idx),
                false,
                5_000,
                t.ease_ms(last_idx)
            )
        );
        // Unsynthesized LineSync has no lookahead.
        let l = Lyrics::parse_lrc("[00:01.00]a\n[00:05.00]b\n[00:09.00]c\n").unwrap();
        let lt = Track::from_lyrics_with_synth(&l, false);
        assert_eq!(
            lt.camera_at(8_990, false),
            camera_between(lt.point(0), lt.point(1), false, 3_990, lt.ease_ms(1))
        );
    }

    /// Two word-timed lines: the first carries a published line end, the second
    /// does not. Units: 1000, 2000 (line 0), 6000, 7000 (line 1).
    fn phase_doc() -> Lyrics {
        let mut l = Lyrics::parse_lrc("[00:01.00]a b\n[00:06.00]c d\n").unwrap();
        l.timing = TimingQuality::WordSync;
        l.words = vec![
            vec![
                Word {
                    at_ms: 1_000,
                    text: "a ".into(),
                },
                Word {
                    at_ms: 2_000,
                    text: "b".into(),
                },
            ],
            vec![
                Word {
                    at_ms: 6_000,
                    text: "c ".into(),
                },
                Word {
                    at_ms: 7_000,
                    text: "d".into(),
                },
            ],
        ];
        l.lines[0].end_ms = Some(3_000);
        l
    }

    #[test]
    fn the_pre_intro_rolls_in_only_when_the_first_unit_is_close() {
        let t = Track::from_lyrics(&phase_doc());
        assert_eq!(t.state(0, true, false), MotionPhase::Idle);
        match t.state(800, true, false) {
            MotionPhase::PreRoll { index: 0, alpha } => assert!((alpha - 0.2).abs() < 1e-4),
            other => panic!("expected pre-roll, got {other:?}"),
        }
    }

    #[test]
    fn a_bridge_goes_active_then_fades_then_idles_then_pre_rolls() {
        let t = Track::from_lyrics(&phase_doc());
        // Unit 1 ends at the published line end, 3000; the next starts at 6000.
        assert_eq!(t.end_ms(1), 3_000);
        assert_eq!(
            t.state(4_400, true, false),
            MotionPhase::Active {
                index: 1,
                alpha: 1.0
            }
        );
        match t.state(4_750, true, false) {
            MotionPhase::FadingOut { index: 1, alpha } => assert!((alpha - 0.5).abs() < 1e-4),
            other => panic!("expected fade-out, got {other:?}"),
        }
        assert_eq!(t.state(5_100, true, false), MotionPhase::Idle);
        match t.state(5_800, true, false) {
            MotionPhase::PreRoll { index: 2, alpha } => assert!((alpha - 0.2).abs() < 1e-4),
            other => panic!("expected pre-roll, got {other:?}"),
        }
    }

    #[test]
    fn a_pause_holds_a_word_and_drops_a_bridge() {
        let t = Track::from_lyrics(&phase_doc());
        // Frozen inside the first word: still lit, however long the pause.
        assert_eq!(
            t.state(1_500, false, false),
            MotionPhase::Active {
                index: 0,
                alpha: 1.0
            }
        );
        // A pure function: ten seconds of wall time is the same at_ms.
        assert_eq!(t.state(1_500, false, false), t.state(1_500, false, false));
        // Paused in the bridge, more than 2 s past the end: nothing to hold.
        assert_eq!(t.state(5_100, false, false), MotionPhase::Idle);
    }

    #[test]
    fn a_held_end_fades_out_like_playback() {
        let t = Track::from_lyrics(&phase_doc());
        let end = t.end_ms(3);
        assert_eq!(end, 8_200, "last word with no line end is capped at 1200");
        match t.state(end + 1_750, false, true) {
            MotionPhase::FadingOut { index: 3, alpha } => assert!((alpha - 0.5).abs() < 1e-4),
            other => panic!("expected fade-out, got {other:?}"),
        }
        assert_eq!(t.state(end + 2_100, false, true), MotionPhase::Idle);
    }

    #[test]
    fn ends_fall_back_to_the_next_start_with_a_cap() {
        // Word: the last word of a line without a published end uses the next
        // unit's start, capped at 1200 ms.
        let mut w = Lyrics::parse_lrc("[00:01.00]a b\n[00:02.80]c\n").unwrap();
        w.timing = TimingQuality::WordSync;
        w.words = vec![
            vec![
                Word {
                    at_ms: 1_000,
                    text: "a ".into(),
                },
                Word {
                    at_ms: 1_500,
                    text: "b".into(),
                },
            ],
            Vec::new(),
        ];
        let t = Track::from_lyrics(&w);
        // The next unit is 1300 ms away, so the cap wins.
        assert_eq!(t.end_ms(1), 1_500 + 1_200);
        // Unsynthesized Line: the same rule with the 4000 ms cap.
        let l = Lyrics::parse_lrc("[00:01.00]a\n[00:05.00]b\n[00:09.00]c\n").unwrap();
        let t = Track::from_lyrics_with_synth(&l, false);
        assert_eq!(t.end_ms(0), 5_000, "the next line is inside the cap");
        assert_eq!(t.end_ms(2), 9_000 + 4_000, "no next line: the cap");
        // A published end wins over the guess.
        let mut l = l;
        l.lines[0].end_ms = Some(4_000);
        let t = Track::from_lyrics_with_synth(&l, false);
        assert_eq!(t.end_ms(0), 4_000);
    }

    #[test]
    fn the_end_does_not_change_the_ease_duration() {
        let t = Track::from_lyrics(&phase_doc());
        assert_eq!(t.units[1].duration_ms, 4_000);
        assert_eq!(t.end_ms(1), 3_000);
    }

    #[test]
    fn the_phase_is_pure_and_a_backward_seek_rewinds_it() {
        let t = Track::from_lyrics(&phase_doc());
        let late = t.state(5_800, true, false);
        let early = t.state(1_200, true, false);
        assert_ne!(early, late);
        // Visiting the late position first changes nothing.
        assert_eq!(early, t.state(1_200, true, false));
    }

    #[test]
    fn reduced_motion_pre_roll_snaps_the_camera_but_keeps_the_fade() {
        let t = Track::from_lyrics(&phase_doc());
        let snapped = t.preroll_camera(5_800, 2, true);
        assert_eq!(snapped.settled, 1.0);
        assert_eq!((snapped.x, snapped.y), t.point(2));
        let travelling = t.preroll_camera(5_800, 2, false);
        assert!(travelling.settled < 1.0, "the pre-roll camera travels");
        // The text fade is the phase's, independent of the camera.
        match t.state(5_800, true, false) {
            MotionPhase::PreRoll { alpha, .. } => assert!(alpha > 0.0 && alpha < 1.0),
            other => panic!("expected pre-roll, got {other:?}"),
        }
    }

    #[test]
    fn line_only_track_selects_lines_by_position() {
        let l = Lyrics::parse_lrc("[00:01.00]a\n[00:05.00]b\n[00:09.00]c\n").unwrap();
        let t = Track::from_lyrics(&l);
        assert_eq!(t.len(), 3);
        assert!(!t.is_word_timed());
        assert_eq!(t.active(999), None);
        assert_eq!(
            t.active(1_000),
            Some(Active {
                index: 0,
                age_ms: 0
            })
        );
        assert_eq!(
            t.active(4_999),
            Some(Active {
                index: 0,
                age_ms: 3_999
            })
        );
        assert_eq!(t.active(5_000).unwrap().index, 1);
        assert_eq!(t.active(9_000).unwrap().index, 2);
        // The last line stays selected after its timestamp.
        assert_eq!(t.active(60_000).unwrap().index, 2);
    }

    /// A line-timing plane: one unit per line, no synthesis.
    fn line_plane(lines: &str) -> Track {
        let l = Lyrics::parse_lrc(lines).unwrap();
        let mut measure = |t: &str| t.chars().count() as f32 * 90.0;
        Track::from_lyrics_measured_mode(&l, false, true, &mut measure)
    }

    /// The scroll curve: starts exactly 30 ms before the line, lasts 500 ms,
    /// monotone, clamped, ease-out cubic. Reduced motion snaps instead.
    #[test]
    fn the_line_scroll_starts_thirty_ms_early_and_takes_500_ms() {
        let t = line_plane("[00:01.00]a\n[00:06.00]b\n[00:08.00]c\n");
        assert!(t.is_line_units());
        assert_eq!(
            t.line_scroll(0, false),
            LineScroll {
                into: 0,
                progress: 0.0
            }
        );
        // 5970 = 6000 - 30: the scroll into line 1 begins exactly there. Just
        // before it, line 0 is settled (progress 1 of its own scroll).
        assert_eq!(
            t.line_scroll(5_969, false),
            LineScroll {
                into: 0,
                progress: 1.0
            }
        );
        assert_eq!(
            t.line_scroll(5_970, false),
            LineScroll {
                into: 1,
                progress: 0.0
            }
        );
        let mid = t.line_scroll(6_220, false);
        assert_eq!(mid.into, 1);
        assert!((mid.progress - ease_out(0.5)).abs() < 1e-6);
        assert!(mid.progress > 0.5, "ease-out leads linear at half time");
        assert_eq!(t.line_scroll(6_470, false).progress, 1.0);
        assert_eq!(t.line_scroll(7_000, false).progress, 1.0);
        // Monotone and clamped across the whole window.
        let mut last = -1.0;
        for at in 5_970..=6_470 {
            let p = t.line_scroll(at, false).progress;
            assert!((0.0..=1.0).contains(&p), "{p} out of range at {at}");
            assert!(p >= last, "went backwards at {at}");
            last = p;
        }
        // Reduced motion snaps at the start: same end states, no travel.
        assert_eq!(t.line_scroll(5_999, true).progress, 0.0);
        assert_eq!(t.line_scroll(6_000, true).progress, 1.0);
    }

    /// Short lines never stack transitions: when the next line starts sooner
    /// than the baseline, the scroll shortens so it finishes exactly where the
    /// next one begins. Selection stays start-inclusive throughout.
    #[test]
    fn short_lines_shorten_the_scroll_instead_of_stacking() {
        let t = line_plane("[00:01.00]a\n[00:04.00]b\n[00:04.30]c\n[00:08.00]d\n");
        // Selection: the last start at or before the position, none skipped.
        assert_eq!(t.active(3_999).unwrap().index, 0);
        assert_eq!(t.active(4_000).unwrap().index, 1);
        assert_eq!(t.active(4_300).unwrap().index, 2);
        // 4000 is only 300 ms before 4300: the scroll into it runs 3970..4270
        // instead of 3970..4470.
        assert_eq!(t.line_scroll(3_969, false).into, 0);
        assert_eq!(t.line_scroll(3_970, false).into, 1);
        let mid = t.line_scroll(4_120, false);
        assert_eq!(mid.into, 1);
        assert!(
            (mid.progress - ease_out(0.5)).abs() < 1e-6,
            "half of the shortened 300 ms"
        );
        assert!(t.line_scroll(4_269, false).progress > 0.999);
        // The next transition starts exactly where the previous finished.
        assert_eq!(
            t.line_scroll(4_270, false),
            LineScroll {
                into: 2,
                progress: 0.0
            }
        );
        // The long gap keeps the 500 ms baseline.
        assert!((t.line_scroll(4_520, false).progress - ease_out(0.5)).abs() < 1e-6);
        assert_eq!(t.line_scroll(4_770, false).progress, 1.0);
    }

    /// Duplicate starts: the later unit owns the instant (the reverse scan
    /// takes the last match). Deterministic, and the same rule in the scroll.
    #[test]
    fn duplicate_starts_tie_to_the_last_unit() {
        let mut l = Lyrics::parse_lrc("[00:01.00]a\n[00:03.00]b\n").unwrap();
        l.lines[1].at_ms = 1_000;
        let t = Track::from_lyrics_with_synth(&l, false);
        assert_eq!(t.len(), 2);
        assert_eq!(
            t.active(1_000),
            Some(Active {
                index: 1,
                age_ms: 0
            })
        );
        assert_eq!(t.line_scroll(1_000, false).into, 1);
        assert_eq!(t.active(999), None);
    }

    /// A jump places the new selection immediately: the teleprompter
    /// re-anchors on the target instead of replaying the lines in between.
    #[test]
    fn a_jump_places_the_new_selection_without_replaying() {
        let t = line_plane("[00:01.00]a\n[00:04.00]b\n[00:04.30]c\n[00:08.00]d\n");
        assert_eq!(t.active(8_000).unwrap().index, 3);
        assert_eq!(t.line_scroll(8_000, false).into, 3);
        let indices: Vec<usize> = t
            .line_window(8_500, false)
            .items()
            .iter()
            .map(|s| s.index)
            .collect();
        assert!(indices.contains(&3));
        assert!(!indices.contains(&0) && !indices.contains(&1));
        // Backward is the same pure answer as forward.
        assert_eq!(t.active(4_100).unwrap().index, 1);
        assert_eq!(t.state(4_100, true, false), t.state(4_100, true, false));
    }

    /// One line and nothing else: the unit holds, fades, goes idle, and a
    /// backward seek replays it exactly.
    #[test]
    fn a_one_line_track_holds_fades_and_replays() {
        let t = line_plane("[00:01.00]only\n");
        assert_eq!(t.len(), 1);
        assert_eq!(t.active(999), None);
        let end = t.end_ms(0);
        assert!(end > 1_000);
        assert!(matches!(
            t.state(1_000, true, false),
            MotionPhase::Active { index: 0, .. }
        ));
        assert!(matches!(
            t.state(end + 1_750, true, false),
            MotionPhase::FadingOut { index: 0, .. }
        ));
        assert_eq!(t.state(end + 2_100, true, false), MotionPhase::Idle);
        // Replay: the same position gives the same phase.
        let first = t.state(1_000, true, false);
        let _ = t.state(end + 2_100, true, false);
        assert_eq!(t.state(1_000, true, false), first);
        // No next line to shorten against: the 500 ms baseline.
        assert_eq!(t.line_scroll(1_470, false).progress, 1.0);
    }

    /// The teleprompter stack: previous at -H, current at 0, next at +H when
    /// settled, and a continuous slide between them.
    #[test]
    fn the_line_window_is_a_teleprompter_stack() {
        let t = line_plane("[00:01.00]a\n[00:06.00]b\n[00:08.00]c\n");
        // Settled on line 1: previous at -H (the existing ghost), current at
        // 0, next at +H (the next hint).
        let w = t.line_window(6_500, false);
        let slots = w.items();
        assert_eq!(slots.len(), 3);
        assert_eq!(
            slots[0],
            LineSlot {
                index: 0,
                dy: -LINE_STEP_Y,
                alpha: previous_alpha(1.0)
            }
        );
        assert_eq!(
            slots[1],
            LineSlot {
                index: 1,
                dy: 0.0,
                alpha: 1.0
            }
        );
        assert_eq!(
            slots[2],
            LineSlot {
                index: 2,
                dy: LINE_STEP_Y,
                alpha: NEXT_HINT_ALPHA
            }
        );
        // Mid-scroll: outgoing slides up and fades, incoming slides in and
        // brightens. Each slot is one unit, so no fill or trail can be drawn.
        let s = ease_out(0.5);
        let mid = t.line_window(6_220, false);
        let m = mid.items();
        assert_eq!(m.len(), 3);
        assert_eq!(m[0].index, 0);
        assert!((m[0].dy + LINE_STEP_Y * s).abs() < 1e-4);
        assert!((m[0].alpha - (1.0 + (previous_alpha(1.0) - 1.0) * s)).abs() < 1e-5);
        assert_eq!(m[1].index, 1);
        assert!((m[1].dy - LINE_STEP_Y * (1.0 - s)).abs() < 1e-4);
        assert!(m[1].alpha > NEXT_HINT_ALPHA && m[1].alpha < 1.0);
    }

    /// No karaoke fill in line mode: the sung fraction sweeps through a line,
    /// but the teleprompter window is a function of position only. Two
    /// instants with very different fills have the exact same window.
    #[test]
    fn the_line_window_never_follows_the_karaoke_fill() {
        let t = line_plane("[00:01.00]a\n[00:06.00]b\n[00:40.00]c\n");
        let (early, late) = (6_600, 7_400);
        assert!(
            t.unit_fill(1, early) < t.unit_fill(1, late),
            "the fill must actually move between the samples"
        );
        assert_eq!(
            t.line_window(early, false),
            t.line_window(late, false),
            "the window must not sweep with the fill"
        );
        // Every slot is a whole unit at one alpha: nothing per-word to fill.
        for slot in t.line_window(8_000, false).items() {
            assert!(slot.alpha > 0.0 && slot.alpha <= 1.0);
        }
    }

    /// The line below is drawn only when it is a neighbour, or once its scroll
    /// has begun.
    #[test]
    fn the_next_line_appears_only_as_a_neighbour() {
        let t = line_plane("[00:01.00]a\n[00:06.00]b\n[00:40.00]c\n");
        // After b settles, c is 33 s away: no next slot.
        assert_eq!(t.line_window(6_500, false).len(), 2);
        // Within 1500 ms it shows as the +H hint.
        let w = t.line_window(38_500, false);
        assert_eq!(w.items().last().unwrap().index, 2);
        assert_eq!(w.items().last().unwrap().dy, LINE_STEP_Y);
        // At the scroll start it is the incoming line, still at +H.
        let w = t.line_window(39_970, false);
        assert_eq!(w.items().last().unwrap().index, 2);
        assert_eq!(w.items().last().unwrap().dy, LINE_STEP_Y);
    }

    /// A finished line holds, fades over 500 ms and leaves; it never pops
    /// back before the next scroll.
    #[test]
    fn a_finished_line_fades_out_of_the_stack() {
        let t = line_plane("[00:01.00]a\n[00:06.00]b\n");
        // b's end is the 4 s cap at 10 s; hold to 11.5 s.
        assert_eq!(t.end_ms(1), 10_000);
        assert!((t.line_window(9_000, false).items()[0].alpha - 1.0).abs() < 1e-5);
        assert!((t.line_window(11_750, false).items()[0].alpha - 0.5).abs() < 1e-5);
        assert!(t.line_window(12_500, false).is_empty());
    }

    #[test]
    fn word_timed_track_gives_every_word_a_unit() {
        let l = word_doc();
        let t = Track::from_lyrics(&l);
        assert!(t.is_word_timed());
        // three genuine words + two synthesized words ("next", "line") + one ("third")
        assert_eq!(t.len(), 6);
        assert_eq!(t.text(0, &l), "one");
        assert_eq!(t.text(1, &l), "two");
        assert_eq!(t.active(2_000).unwrap().index, 0);
        assert_eq!(t.active(3_000).unwrap().index, 1);
        assert_eq!(
            t.active(4_500),
            Some(Active {
                index: 1,
                age_ms: 1_500
            })
        );
        assert_eq!(t.active(5_000).unwrap().index, 2);
        assert_eq!(t.text(3, &l), "next");
        assert_eq!(t.text(4, &l), "line");
        assert_eq!(t.text(5, &l), "third");
        assert_eq!(t.active(9_000).unwrap().index, 3);
        // With synthesis disabled, the exact 6407e54 line-unit fallback remains.
        let off = Track::from_lyrics_with_synth(&l, false);
        assert_eq!(off.len(), 5);
        assert_eq!(off.text(3, &l), "next line");
        assert_eq!(off.active(9_500).unwrap().index, 3);
    }

    #[test]
    fn seeking_backwards_selects_an_earlier_unit() {
        let l = word_doc();
        let t = Track::from_lyrics(&l);
        let late = t.active(5_500).unwrap().index;
        let early = t.active(1_200).unwrap().index;
        assert!(early < late);
        // Same answer as reaching it by playback: no history involved.
        assert_eq!(t.active(1_200).unwrap().index, 0);
    }

    #[test]
    fn an_empty_document_has_no_units() {
        let t = Track::from_lyrics(&Lyrics::default());
        assert!(t.is_empty());
        assert_eq!(t.active(0), None);
        assert_eq!(t.text(0, &Lyrics::default()), "");
        assert_eq!(t.start_ms(0), None);
    }

    /// Ten word units 500 ms apart: enough room on both sides of any centre.
    fn ten_words() -> Track {
        let mut l = Lyrics::parse_lrc("[00:01.00]a b c d e f g h i j\n").unwrap();
        l.timing = TimingQuality::WordSync;
        l.words = vec![(0..10)
            .map(|k| Word {
                at_ms: 1_000 + k as u64 * 500,
                text: format!("w{k} "),
            })
            .collect()];
        Track::from_lyrics(&l)
    }

    fn window(t: &Track, at: u64, phase: MotionPhase, settled: f32) -> Vec<(usize, f32)> {
        t.visible_words(at, phase, settled).items().to_vec()
    }

    fn assert_window(actual: &[(usize, f32)], expected: &[(usize, f32)]) {
        assert_eq!(
            actual.len(),
            expected.len(),
            "got {actual:?}, want {expected:?}"
        );
        for (a, e) in actual.iter().zip(expected) {
            assert_eq!(a.0, e.0, "got {actual:?}, want {expected:?}");
            assert!(
                (a.1 - e.1).abs() < 1e-4,
                "got {actual:?}, want {expected:?}"
            );
        }
    }

    #[test]
    fn the_window_trails_the_camera_and_keeps_one_leading_unit() {
        let t = ten_words();
        let active = MotionPhase::Active {
            index: 5,
            alpha: 1.0,
        };
        // Tightened 3.2 window: i-2 dropped, i-1 uses previous_alpha, i+1 is 0.08 on same line.
        assert_window(
            &window(&t, 3_500, active, 0.0),
            &[(4, 0.71), (5, 1.0), (6, 0.08)],
        );
        assert_window(
            &window(&t, 3_500, active, 1.0),
            &[(4, 0.13), (5, 1.0), (6, 0.08)],
        );
    }

    #[test]
    fn the_window_is_clamped_at_the_ends_of_the_track() {
        let t = ten_words();
        assert_window(
            &window(
                &t,
                1_000,
                MotionPhase::Active {
                    index: 0,
                    alpha: 1.0,
                },
                0.0,
            ),
            &[(0, 1.0), (1, 0.08)],
        );
        assert_window(
            &window(
                &t,
                5_500,
                MotionPhase::Active {
                    index: 9,
                    alpha: 1.0,
                },
                0.0,
            ),
            &[(8, 0.71), (9, 1.0)],
        );
    }

    #[test]
    fn idle_draws_nothing() {
        let t = ten_words();
        assert!(t.visible_words(0, MotionPhase::Idle, 0.0).is_empty());
    }

    #[test]
    fn a_bridge_drops_the_leading_neighbour() {
        let mut l = Lyrics::parse_lrc("[00:01.00]a b\n[00:06.00]c\n").unwrap();
        l.timing = TimingQuality::WordSync;
        l.words = vec![
            vec![
                Word {
                    at_ms: 1_000,
                    text: "a ".into(),
                },
                Word {
                    at_ms: 1_500,
                    text: "b".into(),
                },
            ],
            vec![Word {
                at_ms: 6_000,
                text: "c".into(),
            }],
        ];
        l.lines[0].end_ms = Some(2_000);
        let t = Track::from_lyrics(&l);
        let active = MotionPhase::Active {
            index: 1,
            alpha: 1.0,
        };
        // 6000 - 2000 = 4000 ms and next unit is on a new line: not drawn.
        assert_window(&window(&t, 1_500, active, 0.0), &[(0, 0.71), (1, 1.0)]);
        // Even when gap is exactly 1500 ms, a new-line next unit is NOT drawn (no spoiler).
        l.lines[0].end_ms = Some(4_500);
        let t = Track::from_lyrics(&l);
        assert_window(&window(&t, 1_500, active, 0.0), &[(0, 0.71), (1, 1.0)]);
        // Pre-roll also suppresses a new-line successor.
        let pre = MotionPhase::PreRoll {
            index: 1,
            alpha: 0.4,
        };
        l.lines[0].end_ms = Some(2_000);
        let t = Track::from_lyrics(&l);
        assert_window(&window(&t, 1_400, pre, 0.0), &[(1, 0.4)]);
        // Same-line next unit IS drawn at 0.08 when gap <= 1500 ms.
        let pre0 = MotionPhase::PreRoll {
            index: 0,
            alpha: 0.4,
        };
        assert_window(&window(&t, 900, pre0, 0.0), &[(0, 0.4), (1, 0.08)]);
    }

    #[test]
    fn pre_roll_shows_only_the_upcoming_unit_and_its_successor() {
        let t = ten_words();
        let pre = MotionPhase::PreRoll {
            index: 4,
            alpha: 0.4,
        };
        // No j-1 / j-2: they already faded to Idle in the phase machine.
        assert_window(&window(&t, 3_000, pre, 0.0), &[(4, 0.4), (5, 0.08)]);
    }

    #[test]
    fn fading_out_keeps_the_centre_alpha_and_the_active_neighbours() {
        let t = ten_words();
        let fading = MotionPhase::FadingOut {
            index: 5,
            alpha: 0.5,
        };
        assert_window(
            &window(&t, 3_700, fading, 0.0),
            &[(4, 0.71), (5, 0.5), (6, 0.08)],
        );
    }

    #[test]
    fn the_window_is_bounded_and_ascending_for_every_phase() {
        let t = ten_words();
        let phases = |i: usize| {
            [
                MotionPhase::PreRoll {
                    index: i,
                    alpha: 0.5,
                },
                MotionPhase::Active {
                    index: i,
                    alpha: 1.0,
                },
                MotionPhase::FadingOut {
                    index: i,
                    alpha: 0.3,
                },
            ]
        };
        for i in 0..t.len() {
            for settled in [0.0, 0.5, 1.0] {
                for phase in phases(i) {
                    let w = t.visible_words(0, phase, settled);
                    assert!(w.len() <= 3, "{phase:?} at {i} emitted {} items", w.len());
                    assert!(
                        w.items().windows(2).all(|pair| pair[0].0 < pair[1].0),
                        "ascending: {:?}",
                        w.items()
                    );
                    assert!(w.items().iter().all(|&(_, a)| a >= 0.005));
                }
            }
        }
    }

    #[test]
    fn syllable_estimate_and_weights_cover_english_and_romanized_words() {
        assert_eq!(syllable_estimate("KALYANI"), 3); // A, YA, I clusters (y as vowel)
        assert_eq!(syllable_estimate("hello"), 2);
        assert_eq!(syllable_estimate("the"), 1);
        assert_eq!(syllable_estimate("a"), 1);
        assert_eq!(syllable_estimate("extraordinary"), 5);
        assert_eq!(syllable_estimate("rhythm"), 1);
        assert_eq!(syllable_estimate("..."), 1);

        assert!((word_synth_weight("a") - 0.65).abs() < 1e-6);
        assert!((word_synth_weight("of") - 0.65).abs() < 1e-6);
        assert!((word_synth_weight("the") - 1.0).abs() < 1e-6);
        assert!((word_synth_weight("hello,") - 2.35).abs() < 1e-6);
        assert!((word_synth_weight("wait—") - 1.35).abs() < 1e-6);
    }

    #[test]
    fn linesync_synthesis_is_monotonic_honors_end_and_caps_long_gaps() {
        let mut l = Lyrics::parse_lrc("[00:01.00]one two three\n[00:31.00]next\n").unwrap();
        let t = Track::from_lyrics(&l);
        assert!(!t.is_word_timed());
        assert!(t.is_synthesized());
        assert_eq!(t.len(), 4);

        let expected_end = 1_000 + 3 * SYNTH_MS_PER_WORD + SYNTH_BASE_MS; // 30s gap capped
        assert_eq!(t.end_ms(2), expected_end);
        for k in 0..2 {
            assert!(t.units[k].end_ms >= t.units[k].start_ms);
            assert!(t.units[k + 1].start_ms >= t.units[k].end_ms);
        }

        // Published line.end_ms overrides the fallback cap.
        l.lines[0].end_ms = Some(2_500);
        let t_with_end = Track::from_lyrics(&l);
        assert_eq!(t_with_end.end_ms(2), 2_500);
    }

    #[test]
    fn wordsync_genuine_words_untouched_and_empty_words_synthesized() {
        let w = word_doc();
        let t = Track::from_lyrics(&w);
        assert!(t.is_word_timed());
        assert_eq!(t.start_ms(0), Some(1_000));
        assert_eq!(t.start_ms(1), Some(3_000));
        assert_eq!(t.start_ms(2), Some(5_000));

        // WordSync with no word entries anywhere: word_timed=false, synthesized=true.
        let mut empty_ws = Lyrics::parse_lrc("[00:01.00]one two\n").unwrap();
        empty_ws.timing = TimingQuality::WordSync;
        empty_ws.words = vec![Vec::new()];
        let t_empty = Track::from_lyrics(&empty_ws);
        assert!(!t_empty.is_word_timed());
        assert!(t_empty.is_synthesized());
        assert_eq!(t_empty.len(), 2);
        assert_eq!(t_empty.text(0, &empty_ws), "one");
        assert_eq!(t_empty.text(1, &empty_ws), "two");
    }

    /// A line whose words are only partially timed stays one intact unit: no
    /// invented per-word sweep, no dropped text. The next line's valid cues
    /// rejoin the plane as ordinary word units.
    #[test]
    fn a_partially_timed_line_stays_intact() {
        let mut l =
            Lyrics::parse_lrc("[00:01.00]one two three four\n[00:05.00]five six\n").unwrap();
        l.timing = TimingQuality::WordSync;
        l.words = vec![
            vec![
                Word {
                    at_ms: 1_000,
                    text: "one ".into(),
                },
                Word {
                    at_ms: 1_200,
                    text: "two ".into(),
                },
            ],
            vec![
                Word {
                    at_ms: 4_000,
                    text: "five ".into(),
                },
                Word {
                    at_ms: 4_600,
                    text: "six".into(),
                },
            ],
        ];
        let t = Track::from_lyrics(&l);
        let on_line = |line: usize| -> Vec<usize> {
            (0..t.len()).filter(|&i| t.line(i) == Some(line)).collect()
        };
        // Line 0 is exactly one unit, the whole line, with no synthesized
        // sub-units inside it.
        let first = on_line(0);
        assert_eq!(first.len(), 1, "partial words must not split the line");
        assert_eq!(t.text(first[0], &l), "one two three four");
        assert_eq!(t.units[first[0]].word, None);
        assert_eq!(t.units[first[0]].synth_range, None);
        // Line 1 keeps its genuine word units, in order.
        let second = on_line(1);
        assert_eq!(second.len(), 2);
        assert_eq!(t.text(second[0], &l), "five");
        assert_eq!(t.text(second[1], &l), "six");
        // Selection is total across the seam: no hole between the two lines.
        let mut last = None;
        for at in (1_000..=5_000).step_by(50) {
            let a = t
                .active(at)
                .expect("every position after the first selects");
            assert!(
                last.is_none_or(|p| a.index >= p),
                "selection went backwards"
            );
            last = Some(a.index);
        }
    }

    /// The existing mixed-unit path is not replaced: a WordSync line with no
    /// words at all still synthesizes from its text (or stays a line when
    /// synthesis is off), exactly as before.
    #[test]
    fn a_wordsync_line_with_no_words_keeps_the_mixed_path() {
        let mut l = Lyrics::parse_lrc("[00:01.00]one two\n[00:05.00]three\n").unwrap();
        l.timing = TimingQuality::WordSync;
        l.words = vec![
            Vec::new(),
            vec![Word {
                at_ms: 5_000,
                text: "three".into(),
            }],
        ];
        let t = Track::from_lyrics(&l);
        assert!(t.is_synthesized(), "the untimed line keeps the synth path");
        assert_eq!(t.line(0), Some(0));
        assert_eq!(t.line(1), Some(0));
        assert_eq!(t.line(2), Some(1));
        let off = Track::from_lyrics_with_synth(&l, false);
        assert_eq!(off.len(), 2, "synthesis off: one unit per line");
        assert_eq!(off.text(0, &l), "one two");
    }

    #[test]
    fn synthesized_units_use_word_adaptive_ease_and_kill_switch_restores_lines() {
        let l = Lyrics::parse_lrc("[00:01.00]alpha beta gamma\n[00:04.00]delta\n").unwrap();
        let t = Track::from_lyrics(&l);
        assert!(t.is_synthesized());
        assert!(!t.is_word_timed());
        for i in 0..t.len() {
            let expected = (t.units[i].duration_ms as f32 * 0.42).clamp(75.0, 240.0);
            assert!((t.ease_ms(i) - expected).abs() < 1e-4);
        }

        // Kill switch disables synthesis and restores one unit per line.
        let off = Track::from_lyrics_with_synth(&l, false);
        assert!(!off.is_synthesized());
        assert!(!off.is_word_timed());
        assert_eq!(off.len(), 2);
        assert_eq!(off.text(0, &l), "alpha beta gamma");
    }

    #[test]
    fn kalyani_sample_splits_monotonically_with_non_negative_durations() {
        let l = Lyrics::parse_lrc("[00:10.00]ka li ya ni\n[00:12.00]next\n").unwrap();
        let t = Track::from_lyrics(&l);
        assert_eq!(t.len(), 5);
        assert_eq!(t.text(0, &l), "ka");
        assert_eq!(t.text(1, &l), "li");
        assert_eq!(t.text(2, &l), "ya");
        assert_eq!(t.text(3, &l), "ni");
        assert_eq!(t.start_ms(0), Some(10_000));
        assert_eq!(t.end_ms(3), 12_000);
        for k in 0..3 {
            assert!(t.units[k].end_ms >= t.units[k].start_ms);
            assert!(t.units[k + 1].start_ms >= t.units[k].end_ms);
        }
    }

    // --- 3.6 line timing ---------------------------------------------------

    fn line_track(lyrics: &Lyrics) -> Track {
        let mut measure = |t: &str| t.chars().count() as f32 * 50.0;
        Track::from_lyrics_measured_mode(lyrics, false, true, &mut measure)
    }

    #[test]
    fn line_timing_makes_one_unit_per_line_and_owns_the_real_span() {
        // A 30 s gap: far past the synthesized word budget (3*420+350).
        let l =
            Lyrics::parse_lrc("[00:01.00]one two three\n[00:31.00]next\n[00:40.00]last\n").unwrap();
        let t = line_track(&l);
        assert!(t.is_line_units());
        assert!(!t.is_word_timed());
        assert!(!t.is_synthesized());
        assert_eq!(t.len(), 3);
        assert_eq!(t.text(0, &l), "one two three", "the whole line is one unit");
        assert_eq!(t.start_ms(0), Some(1_000));
        assert_eq!(t.end_ms(0), 31_000, "the line spans to the next line");
        assert_eq!(t.end_ms(1), 40_000);
        assert_eq!(t.end_ms(2), 44_000, "the last line keeps the bounded guess");
        // The word-count budget would have ended line 0 at 1000 + 3*420 + 350.
        assert!(t.end_ms(0) > 1_000 + 3 * SYNTH_MS_PER_WORD + SYNTH_BASE_MS);
    }

    #[test]
    fn a_published_line_end_is_clamped_to_the_next_start() {
        let mut l = Lyrics::parse_lrc("[00:01.00]a\n[00:04.00]b\n[00:20.00]c\n").unwrap();
        l.lines[0].end_ms = Some(2_500);
        l.lines[1].end_ms = Some(99_000);
        let t = line_track(&l);
        assert_eq!(t.end_ms(0), 2_500, "an LRC end tag inside the line wins");
        assert_eq!(
            t.end_ms(1),
            20_000,
            "an end tag never runs past the next line"
        );
        // An end before the start is ignored rather than making a negative span.
        l.lines[0].end_ms = Some(10);
        let t = line_track(&l);
        assert_eq!(t.end_ms(0), 4_000);
    }

    /// A known track length is the last line's real end: the 4 s cap and the
    /// word budget bound guesses, not a length the document actually knows.
    #[test]
    fn the_last_line_holds_to_a_known_track_duration() {
        let mut l = Lyrics::parse_lrc("[00:01.00]first\n[00:40.00]last line\n").unwrap();
        l.duration_ms = Some(60_000);
        let t = line_track(&l);
        assert_eq!(t.end_ms(1), 60_000, "the last line ends with the track");
        assert_eq!(
            t.state(59_000, true, false),
            MotionPhase::Active {
                index: 1,
                alpha: 1.0
            }
        );
        // The clock's end hold: still the line, not Idle, at the duration.
        assert_eq!(
            t.state(60_000, false, true),
            MotionPhase::Active {
                index: 1,
                alpha: 1.0
            }
        );
        // Then the unchanged hold + 500 ms fade.
        match t.state(61_750, false, true) {
            MotionPhase::FadingOut { index: 1, alpha } => assert!((alpha - 0.5).abs() < 1e-4),
            other => panic!("expected fade-out, got {other:?}"),
        }
        assert_eq!(t.state(62_100, false, true), MotionPhase::Idle);
    }

    #[test]
    fn the_last_line_keeps_the_cap_when_the_duration_is_unknown_or_zero() {
        let l = Lyrics::parse_lrc("[00:01.00]first\n[00:40.00]last line\n").unwrap();
        assert_eq!(l.duration_ms, None);
        let t = line_track(&l);
        assert_eq!(t.end_ms(1), 44_000, "unknown length keeps the 4 s guess");
        assert_eq!(t.state(46_100, false, true), MotionPhase::Idle);

        let mut zero = l;
        zero.duration_ms = Some(0);
        let t = line_track(&zero);
        assert_eq!(t.end_ms(1), 44_000, "a zero length is not an end");
    }

    #[test]
    fn a_known_duration_does_not_move_a_non_last_line() {
        let mut l =
            Lyrics::parse_lrc("[00:01.00]first\n[00:20.00]second\n[00:40.00]last\n").unwrap();
        l.duration_ms = Some(60_000);
        let t = line_track(&l);
        assert_eq!(
            t.end_ms(0),
            20_000,
            "a non-last line ends at the next start"
        );
        assert_eq!(t.end_ms(1), 40_000);
        assert_eq!(t.end_ms(2), 60_000, "only the last unit takes the duration");
    }

    #[test]
    fn an_explicit_end_on_the_last_line_still_wins() {
        let mut l = Lyrics::parse_lrc("[00:01.00]first\n[00:40.00]last\n").unwrap();
        l.duration_ms = Some(60_000);
        l.lines[1].end_ms = Some(50_000);
        let t = line_track(&l);
        assert_eq!(t.end_ms(1), 50_000, "a published end is not overridden");
    }

    /// The same tail rule for synthesized word units: the last word's end is
    /// the line's effective end, so it takes the duration too.
    #[test]
    fn a_synthesized_last_line_holds_to_a_known_duration() {
        let mut l = Lyrics::parse_lrc("[00:01.00]one two three\n").unwrap();
        l.duration_ms = Some(20_000);
        let t = Track::from_lyrics(&l);
        assert!(t.is_synthesized());
        assert_eq!(t.end_ms(t.len() - 1), 20_000);
    }

    #[test]
    fn line_fill_is_monotonic_and_clamped() {
        let l = Lyrics::parse_lrc("[00:10.00]a b c d\n[00:20.00]next\n").unwrap();
        let t = line_track(&l);
        assert_eq!(t.unit_fill(0, 0), 0.0);
        assert_eq!(t.unit_fill(0, 10_000), 0.0);
        assert!((t.unit_fill(0, 15_000) - 0.5).abs() < 1e-6);
        assert_eq!(t.unit_fill(0, 20_000), 1.0);
        assert_eq!(t.unit_fill(0, 999_000), 1.0, "never past 1");
        let mut last = 0.0;
        for at in 10_000..=20_000 {
            let f = t.unit_fill(0, at);
            assert!(f >= last, "went backwards at {at}");
            last = f;
        }
        assert_eq!(t.unit_fill(99, 1), 0.0, "no unit, no fill");
    }

    #[test]
    fn word_timed_documents_ignore_line_spans() {
        let w = word_doc();
        let t = line_track(&w);
        assert!(t.is_word_timed());
        assert!(!t.is_line_units());
        assert_eq!(t.start_ms(0), Some(1_000), "words stay the units");
        assert_eq!(t.start_ms(1), Some(3_000));
    }

    #[test]
    fn line_mode_shows_the_next_line_only_as_a_near_neighbour() {
        let l = Lyrics::parse_lrc("[00:01.00]a\n[00:03.00]b\n[00:20.00]c\n").unwrap();
        let t = line_track(&l);
        let active = MotionPhase::Active {
            index: 0,
            alpha: 1.0,
        };
        // 3 s next start, 0.5 s from the last sample before it: neighbour.
        assert_window(&window(&t, 2_000, active, 1.0), &[(0, 1.0), (1, 0.08)]);
        // A bridge to 20 s: the next line is not a neighbour.
        let second = MotionPhase::Active {
            index: 1,
            alpha: 1.0,
        };
        assert_window(&window(&t, 3_500, second, 1.0), &[(0, 0.13), (1, 1.0)]);
    }
}
