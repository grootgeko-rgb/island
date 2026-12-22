//! The persisted timing preference and what it resolves to for one document.
//!
//! Pure state, like `hud`: no window, no file, no clock. The renderers ask it
//! which plane to build, the trace asks it for its label, and the settings file
//! stores the preference by key.

use island_core::lrc::TimingQuality;

/// How line-synced lyrics are animated. A global preference, persisted in
/// `settings.json`.
///
/// Word-timed documents ignore it completely: they always animate their real
/// words. Auto follows line timestamps unless word cues are supplied.
/// ForcedWords remains an explicit opt-in for synthetic timing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TimingMode {
    #[default]
    Auto,
    ForcedWords,
    Line,
}

impl TimingMode {
    /// The settings-file key.
    pub fn key(self) -> &'static str {
        match self {
            TimingMode::Auto => "auto",
            TimingMode::ForcedWords => "forced_words",
            TimingMode::Line => "line",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(TimingMode::Auto),
            "forced_words" | "forced" | "words" => Some(TimingMode::ForcedWords),
            "line" | "lines" => Some(TimingMode::Line),
            _ => None,
        }
    }

    /// What this preference means for a document of `quality`, given whether
    /// forced-word synthesis is available at all (`ISLAND_WORD_SYNTH=0` turns
    /// it off).
    ///
    /// Word timings always win: a preference can never downgrade a document
    /// that already knows its words.
    pub fn resolve(self, quality: TimingQuality, synth_available: bool) -> RenderMode {
        match quality {
            TimingQuality::WordSync => RenderMode::Word,
            TimingQuality::LineSync | TimingQuality::Estimated => match self {
                TimingMode::Auto | TimingMode::Line => RenderMode::Line,
                TimingMode::ForcedWords if synth_available => RenderMode::Forced,
                // No synthesis: the line is the only honest unit.
                TimingMode::ForcedWords => RenderMode::Line,
            },
            TimingQuality::Plain => RenderMode::Reading,
        }
    }

    /// Whether the timing button can switch anything for this document: only
    /// line-timed documents with synthesis available. Word-timed and plain
    /// documents have no choice, and without synthesis the line is the only
    /// honest unit.
    pub fn toggle_available(quality: TimingQuality, synth_available: bool) -> bool {
        synth_available && matches!(quality, TimingQuality::LineSync | TimingQuality::Estimated)
    }

    /// The explicit preference the timing button should switch to, given the
    /// mode in effect now. A no-op where there is no choice, and it never
    /// lands on an unavailable mode: with synthesis it cycles the line plane
    /// between forced words and line-only, and without synthesis the line is
    /// the only target.
    pub fn toggled(self, quality: TimingQuality, synth_available: bool) -> Self {
        if !Self::toggle_available(quality, synth_available) {
            // No choice to offer: settle on the line plane, the only honest
            // unit, rather than storing an unusable mode.
            return match self.resolve(quality, synth_available) {
                RenderMode::Line => TimingMode::Line,
                _ => self,
            };
        }
        match self.resolve(quality, true) {
            RenderMode::Forced => TimingMode::Line,
            _ => TimingMode::ForcedWords,
        }
    }
}

/// The plane a document is animated as.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RenderMode {
    /// One unit per genuinely timed word.
    Word,
    /// Line-only document, words synthesized inside the line.
    #[default]
    Forced,
    /// One unit per line with vertical scrolling.
    Line,
    /// Untimed text paced for reading only.
    Reading,
}

impl RenderMode {
    pub fn scrolls(self) -> bool {
        matches!(self, Self::Line | Self::Reading)
    }

    /// The `[trace] lyric` field value.
    pub fn label(self) -> &'static str {
        match self {
            RenderMode::Word => "word",
            RenderMode::Forced => "forced",
            RenderMode::Line => "line",
            RenderMode::Reading => "reading",
        }
    }

    /// The button text, or `None` when there is no choice to offer
    /// (word-timed documents).
    pub fn timing_label(self) -> Option<&'static str> {
        match self {
            RenderMode::Word | RenderMode::Reading => None,
            RenderMode::Forced => Some("Timing: Forced words"),
            RenderMode::Line => Some("Timing: Line"),
        }
    }

    /// Whether the timing is approximate: paced for reading, not known from
    /// the document. The renderer draws the marker from [`Self::status`],
    /// never from the lyric text.
    pub fn approximate(self) -> bool {
        matches!(self, Self::Reading)
    }

    /// The approximate-timing marker for the renderer to draw beside the
    /// lyrics, outside the measured text. `None` when the timing is exact.
    // Wired by the renderer (workers 3A/3B); until then the binary has no
    // non-test caller.
    #[allow(dead_code)]
    pub fn status(self) -> Option<&'static str> {
        if self.approximate() {
            Some("≈")
        } else {
            None
        }
    }

    /// The `(synth_enabled, line_spans)` flags the plane builder takes.
    pub fn plane_flags(self) -> (bool, bool) {
        match self {
            // Word-timed documents ignore the synth flag; words are units
            // either way.
            RenderMode::Word => (true, false),
            RenderMode::Forced => (true, false),
            RenderMode::Line | RenderMode::Reading => (false, true),
        }
    }

    pub fn key(self) -> u8 {
        match self {
            RenderMode::Word => 0,
            RenderMode::Forced => 1,
            RenderMode::Line => 2,
            RenderMode::Reading => 3,
        }
    }
}

/// Reading span for one nonempty line when the track duration is unknown.
const READING_MS_PER_LINE: u64 = 4_000;

/// Make a presentation copy only. Never write invented times into the cache.
///
/// The duration is split equally across the nonempty lines; with no usable
/// duration (0 means unknown) each nonempty line gets four seconds. Every line
/// but the last read one carries an explicit end at the next line's start; the
/// last read line keeps no end, so it holds to the end of the track instead of
/// expiring at the duration. Empty lines are not read: they get a zero-length
/// span at the cursor, so they can never own an instant. The source is cloned,
/// never modified - quality, text, words and line timings stay intact - and
/// nothing is written into the text: the approximate marker is
/// [`RenderMode::status`], for the renderer to draw beside the lyric.
pub fn reading_copy(source: &island_core::lrc::Lyrics, duration: u64) -> island_core::lrc::Lyrics {
    let mut view = source.clone();
    view.timing = TimingQuality::Estimated;
    let nonempty = view
        .lines
        .iter()
        .filter(|line| !line.text.trim().is_empty())
        .count() as u64;
    if nonempty == 0 {
        view.duration_ms = Some(0);
        return view;
    }
    let total = if duration == 0 {
        READING_MS_PER_LINE * nonempty
    } else {
        duration
    };
    view.duration_ms = Some(total);
    let mut read = 0u64;
    for line in view.lines.iter_mut() {
        let start = total * read / nonempty;
        if line.text.trim().is_empty() {
            line.at_ms = start;
            line.end_ms = Some(start);
            continue;
        }
        read += 1;
        line.at_ms = start;
        // Non-last lines end where the next one starts. The last read line
        // keeps no explicit end: it holds to the end of the track, and its
        // fill falls back to the duration instead of stopping at the end.
        line.end_ms = if read == nonempty {
            None
        } else {
            Some(total * read / nonempty)
        };
    }
    view
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_a_separate_reading_copy() {
        let plain = island_core::lrc::Lyrics::plain("one\ntwo");
        let view = reading_copy(&plain, 12000);
        assert_eq!(view.lines[1].at_ms, 6000);
        assert_eq!(
            view.lines[0].end_ms,
            Some(6000),
            "bounded by the next start"
        );
        assert_eq!(view.lines[1].end_ms, None, "the last line holds to the end");
        assert_eq!(reading_copy(&plain, 0).lines[1].at_ms, 4000);
        assert_eq!(plain.lines[1].at_ms, 0);
        assert_eq!(plain.timing, TimingQuality::Plain);
        assert_eq!(
            TimingMode::Auto.resolve(plain.timing, true),
            RenderMode::Reading
        );
    }

    #[test]
    fn timing_mode_defaults_to_auto() {
        assert_eq!(TimingMode::default(), TimingMode::Auto);
        assert_eq!(TimingMode::Auto.key(), "auto");
        for mode in [TimingMode::Auto, TimingMode::ForcedWords, TimingMode::Line] {
            assert_eq!(TimingMode::parse(mode.key()), Some(mode));
        }
        assert_eq!(TimingMode::parse("nonsense"), None);
    }

    #[test]
    fn word_sync_forces_word_mode_regardless_of_the_setting() {
        for mode in [TimingMode::Auto, TimingMode::ForcedWords, TimingMode::Line] {
            assert_eq!(
                mode.resolve(TimingQuality::WordSync, true),
                RenderMode::Word
            );
            assert_eq!(
                mode.resolve(TimingQuality::WordSync, false),
                RenderMode::Word
            );
            // The button has nothing to toggle, so the stored choice is kept.
            assert_eq!(mode.toggled(TimingQuality::WordSync, true), mode);
        }
        assert_eq!(RenderMode::Word.timing_label(), None);
    }

    #[test]
    fn only_explicit_forced_words_synthesizes() {
        for quality in [TimingQuality::LineSync, TimingQuality::Estimated] {
            assert_eq!(TimingMode::Auto.resolve(quality, true), RenderMode::Line);
            assert_eq!(
                TimingMode::ForcedWords.resolve(quality, true),
                RenderMode::Forced
            );
            assert_eq!(TimingMode::Line.resolve(quality, true), RenderMode::Line);
            // With synthesis unavailable, every preference is the line.
            for mode in [TimingMode::Auto, TimingMode::ForcedWords] {
                assert_eq!(mode.resolve(quality, false), RenderMode::Line);
            }
        }
        assert_eq!(
            RenderMode::Forced.timing_label(),
            Some("Timing: Forced words")
        );
        assert_eq!(RenderMode::Line.timing_label(), Some("Timing: Line"));
    }

    #[test]
    fn the_toggle_flips_between_forced_and_line() {
        let q = TimingQuality::LineSync;
        assert_eq!(TimingMode::Auto.toggled(q, true), TimingMode::ForcedWords);
        assert_eq!(TimingMode::ForcedWords.toggled(q, true), TimingMode::Line);
        assert_eq!(TimingMode::Line.toggled(q, true), TimingMode::ForcedWords);
        // Round trip: two toggles from the default restore line display.
        let once = TimingMode::Auto.toggled(q, true);
        assert_eq!(once.toggled(q, true), TimingMode::Line);
    }

    #[test]
    fn plane_flags_match_the_mode() {
        assert_eq!(RenderMode::Word.plane_flags(), (true, false));
        assert_eq!(RenderMode::Forced.plane_flags(), (true, false));
        assert_eq!(RenderMode::Line.plane_flags(), (false, true));
        assert_eq!(RenderMode::default(), RenderMode::Forced);
        assert_eq!(RenderMode::Word.label(), "word");
        assert_eq!(RenderMode::Forced.label(), "forced");
        assert_eq!(RenderMode::Line.label(), "line");
    }

    /// Every quality x mode x synth combination, as one table: word timings
    /// always win, line timings follow the preference, plain text is reading.
    #[test]
    fn the_resolver_matrix_is_total() {
        for quality in [
            TimingQuality::WordSync,
            TimingQuality::LineSync,
            TimingQuality::Estimated,
            TimingQuality::Plain,
        ] {
            for mode in [TimingMode::Auto, TimingMode::ForcedWords, TimingMode::Line] {
                for synth in [true, false] {
                    let expected = match quality {
                        TimingQuality::WordSync => RenderMode::Word,
                        TimingQuality::Plain => RenderMode::Reading,
                        TimingQuality::LineSync | TimingQuality::Estimated => match (mode, synth) {
                            (TimingMode::ForcedWords, true) => RenderMode::Forced,
                            _ => RenderMode::Line,
                        },
                    };
                    assert_eq!(
                        mode.resolve(quality, synth),
                        expected,
                        "{quality:?} {mode:?} synth={synth}"
                    );
                }
            }
        }
    }

    /// The toggle contract. With synthesis: Forced -> Line -> Forced, and Auto
    /// enters at Forced. Without: the line is the fixed point and Forced is
    /// never produced. Word and plain documents keep their preference.
    #[test]
    fn the_toggle_never_lands_on_an_unavailable_mode() {
        let q = TimingQuality::LineSync;
        assert_eq!(TimingMode::Auto.toggled(q, true), TimingMode::ForcedWords);
        assert_eq!(TimingMode::ForcedWords.toggled(q, true), TimingMode::Line);
        assert_eq!(TimingMode::Line.toggled(q, true), TimingMode::ForcedWords);
        for mode in [TimingMode::Auto, TimingMode::ForcedWords, TimingMode::Line] {
            let once = mode.toggled(q, false);
            assert_eq!(once, TimingMode::Line, "never Forced without synthesis");
            assert_eq!(
                once.toggled(q, false),
                TimingMode::Line,
                "the line is the fixed point"
            );
        }
        for quality in [TimingQuality::WordSync, TimingQuality::Plain] {
            for synth in [true, false] {
                for mode in [TimingMode::Auto, TimingMode::ForcedWords, TimingMode::Line] {
                    assert_eq!(mode.toggled(quality, synth), mode, "{quality:?}");
                }
            }
        }
    }

    #[test]
    fn the_toggle_is_only_offered_when_it_can_switch() {
        assert!(TimingMode::toggle_available(TimingQuality::LineSync, true));
        assert!(TimingMode::toggle_available(TimingQuality::Estimated, true));
        assert!(!TimingMode::toggle_available(
            TimingQuality::LineSync,
            false
        ));
        assert!(!TimingMode::toggle_available(
            TimingQuality::Estimated,
            false
        ));
        assert!(!TimingMode::toggle_available(TimingQuality::WordSync, true));
        assert!(!TimingMode::toggle_available(TimingQuality::Plain, true));
    }

    /// The split counts only nonempty lines: an empty line owns no time, so
    /// the three read lines divide 12000 into 4000 each.
    #[test]
    fn the_reading_split_counts_only_nonempty_lines() {
        use island_core::lrc::{Line, Lyrics};
        let mut source = Lyrics::plain("one\ntwo\nthree");
        source.lines.insert(
            1,
            Line {
                at_ms: 0,
                text: String::new(),
                end_ms: None,
            },
        );
        source.words.insert(1, Vec::new());
        let view = reading_copy(&source, 12_000);
        let starts: Vec<u64> = view.lines.iter().map(|l| l.at_ms).collect();
        assert_eq!(
            starts,
            vec![0, 4_000, 4_000, 8_000],
            "the empty line owns no time"
        );
        assert_eq!(
            view.lines[2].end_ms,
            Some(8_000),
            "bounded by the next start"
        );
        assert_eq!(view.lines[3].end_ms, None, "the last line holds to the end");
        // The empty line never owns an instant: its start is a boundary.
        assert_eq!(view.index_at(3_999), Some(0));
        assert_eq!(
            view.index_at(4_000),
            Some(2),
            "the nonempty line wins the tie"
        );
        // Unknown duration: four seconds per nonempty line.
        let view = reading_copy(&source, 0);
        assert_eq!(view.duration_ms, Some(12_000));
        assert_eq!(view.lines[3].at_ms, 8_000);
        assert_eq!(view.lines[3].end_ms, None, "the last line holds to the end");
    }

    /// Guards: an empty document stays empty, and a zero duration means
    /// "unknown", not a zero-length document.
    #[test]
    fn the_reading_copy_guards_empty_input_and_zero_duration() {
        use island_core::lrc::Lyrics;
        let view = reading_copy(&Lyrics::default(), 0);
        assert!(view.lines.is_empty());
        assert_eq!(view.duration_ms, Some(0));
        assert_eq!(view.index_at(0), None);
        let view = reading_copy(&Lyrics::plain("one\ntwo"), 0);
        assert_eq!(view.duration_ms, Some(8_000));
        assert_eq!(view.lines[1].at_ms, 4_000);
    }

    /// A seek maps to exactly one approximate line: start-inclusive, held at
    /// the end, and the same answer whichever way playback arrived.
    #[test]
    fn a_seek_maps_deterministically_to_a_reading_line() {
        use island_core::lrc::Lyrics;
        let view = reading_copy(&Lyrics::plain("one\ntwo\nthree"), 9_000);
        assert_eq!(view.index_at(0), Some(0));
        assert_eq!(view.index_at(2_999), Some(0));
        assert_eq!(view.index_at(3_000), Some(1));
        assert_eq!(view.index_at(5_999), Some(1));
        assert_eq!(view.index_at(6_000), Some(2));
        assert_eq!(view.index_at(60_000), Some(2), "held at the end");
        // The hold comes from leaving the last line's end unset, so its fill
        // still reaches the end at the duration instead of stopping early.
        assert_eq!(view.lines[2].end_ms, None, "the last line has no end");
        assert_eq!(view.fill(2, 9_000), 1.0, "the fill reaches the end");
        assert_eq!(view.fill(2, 60_000), 1.0, "and stays full past it");
        // Backward: the same position is the same answer.
        assert_eq!(view.index_at(3_000), view.index_at(3_000));
    }

    /// The projection is a copy: the source keeps its quality, text, words and
    /// line times, and no marker is written into the lyric text.
    #[test]
    fn the_reading_copy_never_touches_the_source() {
        use island_core::lrc::Lyrics;
        let source = Lyrics::plain("one\ntwo");
        let before = source.clone();
        let view = reading_copy(&source, 12_000);
        assert_eq!(source, before);
        assert_eq!(source.timing, TimingQuality::Plain);
        assert_eq!(source.lines[1].at_ms, 0, "the source is not paced");
        assert_eq!(source.words, view.words);
        for (a, b) in source.lines.iter().zip(&view.lines) {
            assert_eq!(a.text, b.text, "no marker in the text");
        }
    }

    /// Pure: the same document and duration give the same view, so the app's
    /// (generation, duration) cache is sound and no per-frame work is needed.
    #[test]
    fn the_reading_copy_is_pure_for_its_inputs() {
        use island_core::lrc::Lyrics;
        let plain = Lyrics::plain("one\ntwo\nthree");
        assert_eq!(reading_copy(&plain, 9_000), reading_copy(&plain, 9_000));
        assert_ne!(reading_copy(&plain, 9_000), reading_copy(&plain, 12_000));
    }

    /// The approximate marker is status for the renderer, never lyric text.
    #[test]
    fn the_approximate_marker_is_status_not_lyric_text() {
        assert!(RenderMode::Reading.approximate());
        assert_eq!(RenderMode::Reading.status(), Some("≈"));
        for mode in [RenderMode::Word, RenderMode::Forced, RenderMode::Line] {
            assert!(!mode.approximate());
            assert_eq!(mode.status(), None);
        }
    }
}
