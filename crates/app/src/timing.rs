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
/// words. `Auto` and `ForcedWords` are the same for a line document today
/// (syllable-weighted synthesis); `Auto` exists so a future heuristic can
/// change its mind without the user having chosen anything.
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
                TimingMode::Line => RenderMode::Line,
                TimingMode::Auto | TimingMode::ForcedWords if synth_available => RenderMode::Forced,
                // No synthesis: the line is the only honest unit.
                TimingMode::Auto | TimingMode::ForcedWords => RenderMode::Line,
            },
            // Plain text has no positions; nothing is animated from it. The
            // fullscreen says so instead of drawing a pinned line.
            TimingQuality::Plain => RenderMode::Line,
        }
    }

    /// The explicit preference the timing button should switch to, given the
    /// mode in effect now. A no-op for word-timed documents: there is nothing
    /// to choose.
    pub fn toggled(self, quality: TimingQuality, synth_available: bool) -> Self {
        match self.resolve(quality, synth_available) {
            RenderMode::Forced => TimingMode::Line,
            RenderMode::Line => TimingMode::ForcedWords,
            RenderMode::Word => self,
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
    /// One unit per line, swept as one continuous fill.
    Line,
}

impl RenderMode {
    /// The `[trace] lyric` field value.
    pub fn label(self) -> &'static str {
        match self {
            RenderMode::Word => "word",
            RenderMode::Forced => "forced",
            RenderMode::Line => "line",
        }
    }

    /// The button text, or `None` when there is no choice to offer
    /// (word-timed documents).
    pub fn timing_label(self) -> Option<&'static str> {
        match self {
            RenderMode::Word => None,
            RenderMode::Forced => Some("Timing: Forced words"),
            RenderMode::Line => Some("Timing: Line"),
        }
    }

    /// The `(synth_enabled, line_spans)` flags the plane builder takes.
    pub fn plane_flags(self) -> (bool, bool) {
        match self {
            // Word-timed documents ignore the synth flag; words are units
            // either way.
            RenderMode::Word => (true, false),
            RenderMode::Forced => (true, false),
            RenderMode::Line => (false, true),
        }
    }

    pub fn key(self) -> u8 {
        match self {
            RenderMode::Word => 0,
            RenderMode::Forced => 1,
            RenderMode::Line => 2,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn line_sync_auto_and_forced_synthesize_but_line_does_not() {
        for quality in [TimingQuality::LineSync, TimingQuality::Estimated] {
            assert_eq!(TimingMode::Auto.resolve(quality, true), RenderMode::Forced);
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
        assert_eq!(TimingMode::Auto.toggled(q, true), TimingMode::Line);
        assert_eq!(TimingMode::ForcedWords.toggled(q, true), TimingMode::Line);
        assert_eq!(TimingMode::Line.toggled(q, true), TimingMode::ForcedWords);
        // Round trip: two toggles from the default land back in a forced mode.
        let once = TimingMode::Auto.toggled(q, true);
        assert_eq!(once.toggled(q, true), TimingMode::ForcedWords);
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
}
