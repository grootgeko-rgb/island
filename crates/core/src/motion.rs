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

/// How long the camera takes to travel from one plane point to the next. The
/// same window the word reveal uses, so the incoming word has arrived exactly
/// when the camera settles under it.
pub const TRAVEL_MS: u64 = 340;

/// Units per row of the plane ribbon.
pub const ROW_UNITS: usize = 4;
/// Horizontal pitch between plane points, logical px.
pub const UNIT_X: f32 = 460.0;
/// Vertical pitch between ribbon rows, logical px.
pub const UNIT_Y: f32 = 280.0;

/// Deterministic plane position of lyric unit `index`.
///
/// A boustrophedon ("ox-plough") ribbon: units run along a row, the next row
/// runs back the other way, and so on. Consecutive units are always exactly one
/// pitch apart, which keeps the camera travel between them short and legible.
/// A straight track grows without bound in one direction over a long song; a
/// spiral doubles back through the middle and makes adjacent words collide.
/// Four units per row keeps a whole verse within a screen or two of the
/// current point, so the low-alpha neighbours read as depth rather than noise.
pub fn plane_point(index: usize) -> (f32, f32) {
    let row = index / ROW_UNITS;
    let col = index % ROW_UNITS;
    // Odd rows run right-to-left, so index 4 follows index 3 rather than
    // jumping back across the row.
    let col = if row % 2 == 0 {
        col
    } else {
        ROW_UNITS - 1 - col
    };
    (col as f32 * UNIT_X, row as f32 * UNIT_Y)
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

/// Camera for a unit that started `age_ms` ago.
///
/// The first unit has no previous point, so it starts settled instead of
/// sliding in from nowhere.
pub fn camera(index: usize, age_ms: u64) -> Camera {
    let (cx, cy) = plane_point(index);
    let (px, py) = if index == 0 {
        (cx, cy)
    } else {
        plane_point(index - 1)
    };
    // The first unit has nowhere to travel from: start settled rather than
    // fading in from a point that does not exist.
    let e = if index == 0 {
        1.0
    } else {
        ease_out(age_ms as f32 / TRAVEL_MS as f32)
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

/// Alpha of the incoming unit: the whole-word reveal, linear over the same
/// 340 ms window. Deliberately not a per-character sweep.
pub fn reveal(age_ms: u64) -> f32 {
    (age_ms as f32 / TRAVEL_MS as f32).clamp(0.0, 1.0)
}

/// The unit playback is on, and how long it has been on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Active {
    pub index: usize,
    pub age_ms: u64,
}

/// One plane unit: a word when the document has word timings, otherwise a line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Unit {
    start_ms: u64,
    line: usize,
    word: Option<usize>,
}

/// The lyrics flattened into the sequence of things the plane animates.
///
/// Line-only documents give one unit per line. Word-timed documents give one
/// unit per word; a line that carries no words (an instrumental marker, or a
/// mixed document) still gets one unit, so the index sequence is total and a
/// seek never lands in a hole.
#[derive(Clone, Debug, Default)]
pub struct Track {
    units: Vec<Unit>,
    word_timed: bool,
}

impl Track {
    pub fn from_lyrics(lyrics: &Lyrics) -> Self {
        // Plain text carries no positions: every line would sit at zero and the
        // plane would pin on the last one. Nothing to animate.
        if !lyrics.is_synced() {
            return Self::default();
        }
        let mut units = Vec::with_capacity(lyrics.lines.len());
        let mut word_timed = false;
        for (line_index, line) in lyrics.lines.iter().enumerate() {
            let words = lyrics.words.get(line_index).map_or(&[][..], Vec::as_slice);
            if lyrics.timing == TimingQuality::WordSync && !words.is_empty() {
                word_timed = true;
                for (word_index, word) in words.iter().enumerate() {
                    units.push(Unit {
                        start_ms: word.at_ms,
                        line: line_index,
                        word: Some(word_index),
                    });
                }
            } else {
                units.push(Unit {
                    start_ms: line.at_ms,
                    line: line_index,
                    word: None,
                });
            }
        }
        Self { units, word_timed }
    }

    pub fn len(&self) -> usize {
        self.units.len()
    }

    pub fn is_empty(&self) -> bool {
        self.units.is_empty()
    }

    /// Whether the plane is animating words rather than whole lines.
    pub fn is_word_timed(&self) -> bool {
        self.word_timed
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

    /// The text of unit `index`, borrowed from the document it was built from.
    pub fn text<'a>(&self, index: usize, lyrics: &'a Lyrics) -> &'a str {
        let Some(unit) = self.units.get(index) else {
            return "";
        };
        match unit.word {
            Some(w) => lyrics
                .words
                .get(unit.line)
                .and_then(|ws| ws.get(w))
                .map_or("", |word| word.text.trim()),
            None => lyrics
                .lines
                .get(unit.line)
                .map_or("", |line| line.text.as_str()),
        }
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
    fn plane_is_a_serpentine_ribbon() {
        assert_eq!(plane_point(0), (0.0, 0.0));
        assert_eq!(plane_point(1), (UNIT_X, 0.0));
        assert_eq!(plane_point(3), (3.0 * UNIT_X, 0.0));
        // The next row runs back the other way.
        assert_eq!(plane_point(4), (3.0 * UNIT_X, UNIT_Y));
        assert_eq!(plane_point(5), (2.0 * UNIT_X, UNIT_Y));
        assert_eq!(plane_point(8), (0.0, 2.0 * UNIT_Y));
    }

    #[test]
    fn consecutive_units_are_always_one_pitch_apart() {
        for i in 0..64 {
            let a = plane_point(i);
            let b = plane_point(i + 1);
            let (dx, dy) = ((a.0 - b.0).abs(), (a.1 - b.1).abs());
            assert!(
                (dx - UNIT_X).abs() < 1e-3 && dy < 1e-3 || (dy - UNIT_Y).abs() < 1e-3 && dx < 1e-3,
                "units {i} and {} jumped: {a:?} -> {b:?}",
                i + 1
            );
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
        let at_start = camera(3, 0);
        let (px, py) = plane_point(2);
        assert!((at_start.x - px).abs() < 1e-3 && (at_start.y - py).abs() < 1e-3);
        assert_eq!(at_start.settled, 0.0);

        let settled = camera(3, TRAVEL_MS);
        assert_eq!(
            settled,
            Camera {
                x: plane_point(3).0,
                y: plane_point(3).1,
                settled: 1.0
            }
        );

        let half = camera(3, TRAVEL_MS / 2);
        assert!(
            half.x > px && half.x < plane_point(3).0,
            "camera is between"
        );
        assert!(half.settled > 0.5, "ease-out is past half at half time");
    }

    #[test]
    fn the_first_unit_does_not_slide_in_from_nowhere() {
        let c = camera(0, 0);
        assert_eq!((c.x, c.y), plane_point(0));
        assert_eq!(c.settled, 1.0);
    }

    #[test]
    fn the_leaving_word_fades_and_the_incoming_one_reveals() {
        assert!((previous_alpha(0.0) - 0.71).abs() < 1e-6);
        assert!((previous_alpha(1.0) - 0.13).abs() < 1e-6);
        assert!(previous_alpha(0.5) < previous_alpha(0.0));
        assert_eq!(reveal(0), 0.0);
        assert_eq!(reveal(TRAVEL_MS), 1.0);
        assert_eq!(reveal(TRAVEL_MS * 3), 1.0);
        assert!((reveal(TRAVEL_MS / 2) - 0.5).abs() < 1e-6);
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

    #[test]
    fn word_timed_track_gives_every_word_a_unit() {
        let l = word_doc();
        let t = Track::from_lyrics(&l);
        assert!(t.is_word_timed());
        // three words + the two lines that carry no words
        assert_eq!(t.len(), 5);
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
        assert_eq!(t.text(3, &l), "next line");
        assert_eq!(t.active(9_500).unwrap().index, 3);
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
}
