//! LRC parsing and playback-position → lyric resolution.
//!
//! Handles what real `.lrc` files actually contain: multiple timestamps per
//! line, `hh:mm:ss` forms, comma decimals, `[offset:…]`, metadata tags, and
//! bilingual files where two lines share a timestamp.

/// One lyric line. `at_ms` is absolute milliseconds from track start.
///
/// `end_ms` is only set when the source document carries it: LRCLIB's
/// `lyricsfile` field does, plain `syncedLyrics` (LRC) does not. The workspace
/// has no serde, and the disk cache stores the raw payload text, so an older
/// cache simply re-parses to `None` here.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub at_ms: u64,
    pub text: String,
    pub end_ms: Option<u64>,
}

/// One timed word inside a line. `text` keeps its trailing space so the words
/// rebuild the line by concatenation.
#[derive(Clone, Debug, PartialEq)]
pub struct Word {
    pub at_ms: u64,
    pub text: String,
}

/// The word a playback position lands in, as returned by [`Lyrics::word_at`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WordAt {
    /// Index into the line's `words`.
    pub index: usize,
    /// Progress through that word, `0.0..=1.0`.
    pub progress: f32,
    /// When the word started.
    pub start_ms: u64,
    /// When the next word starts, or `None` for the last word of the line.
    pub next_ms: Option<u64>,
}

/// What the timings in a lyric document are actually good for.
///
/// This is deliberately explicit: the karaoke fill is only allowed to sweep
/// *within* a line when the words themselves carry timestamps. A line-level
/// document can say which line is being sung, never which word, and pretending
/// otherwise is what made the blue fill disagree with the vocals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TimingQuality {
    /// Genuine per-word timestamps.
    WordSync,
    /// Line timestamps only.
    LineSync,
    /// Line timestamps that do not belong to this recording (for example a
    /// different-duration version), so they may be shifted or drift.
    Estimated,
    /// Plain text with no timestamps at all.
    #[default]
    Plain,
}

impl TimingQuality {
    pub fn label(self) -> &'static str {
        match self {
            TimingQuality::WordSync => "words",
            TimingQuality::LineSync => "lines",
            TimingQuality::Estimated => "estimated",
            TimingQuality::Plain => "plain",
        }
    }

    pub fn is_synced(self) -> bool {
        self != TimingQuality::Plain
    }

    /// The inverse of [`label`](Self::label); unknown labels are `None`.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "words" => Some(TimingQuality::WordSync),
            "lines" => Some(TimingQuality::LineSync),
            "estimated" => Some(TimingQuality::Estimated),
            "plain" => Some(TimingQuality::Plain),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Lyrics {
    pub lines: Vec<Line>,
    pub timing: TimingQuality,
    /// Word timings parallel to `lines`; an empty vector for a line without
    /// genuine word timestamps.
    pub words: Vec<Vec<Word>>,
    /// Track length, when known. Only used to time the final line.
    pub duration_ms: Option<u64>,
}

impl Lyrics {
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    /// True when the document carries positions of any kind.
    pub fn is_synced(&self) -> bool {
        self.timing.is_synced()
    }

    /// Parse an LRC document. Returns `None` if it contains no timestamps at
    /// all — the caller then falls back to [`Lyrics::plain`].
    pub fn parse_lrc(raw: &str) -> Option<Lyrics> {
        let mut offset_ms: i64 = 0;
        let mut entries: Vec<Line> = Vec::new();

        for raw_line in raw.lines() {
            let mut rest = raw_line.trim_start();
            let mut stamps: Vec<u64> = Vec::new();
            let mut is_metadata = false;

            while rest.starts_with('[') {
                let Some(close) = rest.find(']') else { break };
                let tag = rest[1..close].trim();
                rest = &rest[close + 1..];

                if let Some(off) = tag.strip_prefix("offset:") {
                    if let Ok(v) = off.trim().parse::<i64>() {
                        offset_ms = v;
                    }
                    continue;
                }

                match parse_timestamp(tag) {
                    Some(ms) => stamps.push(ms),
                    // `[ar:…]`, `[ti:…]`, `[by:…]` etc. — drop the whole line.
                    None => {
                        is_metadata = true;
                        break;
                    }
                }
            }

            if is_metadata || stamps.is_empty() {
                continue;
            }
            let mut text = rest.trim().to_string();
            // Enhanced LRC puts an end tag after the text: `[00:10.00]line
            // <00:12.50>`. It is the line's published end when there is one;
            // line timing clamps it to the next line anyway. Anything that is
            // not a trailing timestamp is lyric text and stays verbatim.
            let mut end_ms: Option<u64> = None;
            if text.ends_with('>') {
                if let Some(open) = text.rfind('<') {
                    if let Some(ms) = parse_timestamp(&text[open + 1..text.len() - 1]) {
                        end_ms = Some((ms as i64 + offset_ms).max(0) as u64);
                        text.truncate(open);
                        text = text.trim_end().to_string();
                    }
                }
            }
            if text.is_empty() {
                continue;
            }
            for ms in stamps {
                let adjusted = (ms as i64 + offset_ms).max(0) as u64;
                entries.push(Line {
                    at_ms: adjusted,
                    text: text.clone(),
                    end_ms,
                });
            }
        }

        if entries.is_empty() {
            return None;
        }

        entries.sort_by_key(|l| l.at_ms);

        // Bilingual lyric files repeat a line at the identical timestamp.
        // Joining them keeps one karaoke line instead of a zero-length one.
        let mut merged: Vec<Line> = Vec::with_capacity(entries.len());
        for entry in entries {
            match merged.last_mut() {
                Some(last) if last.at_ms == entry.at_ms => {
                    if !last.text.is_empty() {
                        last.text.push(' ');
                    }
                    last.text.push_str(&entry.text);
                    // Two uploads of one timestamp: the earlier end is the one
                    // that cannot overrun either line.
                    last.end_ms = match (last.end_ms, entry.end_ms) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                }
                _ => merged.push(entry),
            }
        }

        let words = vec![Vec::new(); merged.len()];
        Some(Lyrics {
            lines: merged,
            timing: TimingQuality::LineSync,
            words,
            duration_ms: None,
        })
    }

    /// Plain, untimed lyrics. The view slow-scrolls these instead of
    /// karaoke-filling them.
    pub fn plain(raw: &str) -> Lyrics {
        let lines: Vec<Line> = raw
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .map(|l| Line {
                at_ms: 0,
                text: l.to_string(),
                end_ms: None,
            })
            .collect();
        let words = vec![Vec::new(); lines.len()];
        Lyrics {
            lines,
            timing: TimingQuality::Plain,
            words,
            duration_ms: None,
        }
    }

    /// Last line whose timestamp has passed. `None` before the first line.
    pub fn index_at(&self, pos_ms: u64) -> Option<usize> {
        if self.lines.is_empty() {
            return None;
        }
        let idx = self.lines.partition_point(|l| l.at_ms <= pos_ms);
        if idx == 0 {
            None
        } else {
            Some(idx - 1)
        }
    }

    /// The word being sung inside line `idx` at `pos_ms`, with how far through
    /// it playback is.
    ///
    /// This is the word-level query the karaoke fill computes internally but
    /// does not expose: a caller that wants to place or size the *active word*
    /// (kinetic typography) needs the word, not just the aggregate fraction.
    /// `None` before the line's first word and for lines without word timings.
    pub fn word_at(&self, idx: usize, pos_ms: u64) -> Option<WordAt> {
        let words = self.words.get(idx)?;
        if words.is_empty() {
            return None;
        }
        let started = words.partition_point(|w| w.at_ms <= pos_ms);
        if started == 0 {
            return None;
        }
        let index = started - 1;
        let word = &words[index];
        let next_ms = words.get(index + 1).map(|w| w.at_ms);
        let progress = match next_ms {
            Some(next) if next > word.at_ms => ((pos_ms.saturating_sub(word.at_ms)) as f32
                / (next - word.at_ms) as f32)
                .clamp(0.0, 1.0),
            // The last word has no successor to interpolate against; treat it as
            // complete rather than dividing by zero.
            _ => 1.0,
        };
        Some(WordAt {
            index,
            progress,
            start_ms: word.at_ms,
            next_ms,
        })
    }

    pub fn next_index(&self, idx: usize) -> Option<usize> {
        if idx + 1 < self.lines.len() {
            Some(idx + 1)
        } else {
            None
        }
    }

    /// Fraction of the line that should be karaoke-filled, `0.0..=1.0`.
    ///
    /// This is the *estimated* sweep: it assumes the line is sung evenly from
    /// its timestamp to the next one. It is kept for callers that only have
    /// line timings, but it must never be presented as word synchronization.
    pub fn progress(&self, idx: usize, pos_ms: u64) -> f32 {
        let Some(line) = self.lines.get(idx) else {
            return 0.0;
        };
        if !self.is_synced() {
            return 0.0;
        }
        let start = line.at_ms;
        let end = self
            .lines
            .get(idx + 1)
            .map(|l| l.at_ms)
            .or(self.duration_ms)
            .unwrap_or(start + 4_000);
        if end <= start {
            return 1.0;
        }
        let p = (pos_ms.saturating_sub(start)) as f32 / (end - start) as f32;
        p.clamp(0.0, 1.0)
    }

    /// What to paint for the active line at `pos_ms`.
    ///
    /// Genuine word timestamps win: they sweep to the word being sung, which is
    /// the only fill that can be right on purpose. Without them the line-level
    /// estimate sweeps the line from its timestamp to the next one - it is
    /// approximate, but it is what the band had before M1.5 and a still line is
    /// not a lyric line. It is only ever shown for `LineSync`/`Estimated`, never
    /// announced as word timing.
    ///
    /// Never `1.0` for a line that is merely active: painting the whole line the
    /// moment it starts is the "blue colour is just applied" regression, and it
    /// also threw away the sweep for every line-only document.
    pub fn fill(&self, idx: usize, pos_ms: u64) -> f32 {
        match self.timing {
            TimingQuality::WordSync => self.word_fill(idx, pos_ms).unwrap_or(1.0),
            TimingQuality::LineSync | TimingQuality::Estimated => self.progress(idx, pos_ms),
            TimingQuality::Plain => 0.0,
        }
    }

    /// Fraction of the line's characters whose words have started, with the
    /// current word partially filled by elapsed time.
    pub fn word_fill(&self, idx: usize, pos_ms: u64) -> Option<f32> {
        let words = self.words.get(idx)?;
        if words.is_empty() {
            return None;
        }
        let total: usize = words.iter().map(|w| w.text.chars().count()).sum();
        if total == 0 {
            return None;
        }
        let active = words.partition_point(|w| w.at_ms <= pos_ms);
        if active == 0 {
            return Some(0.0);
        }
        // Characters of words that have fully started, plus the fraction of
        // the word now being sung. The current word is not "done" yet.
        let done: usize = words[..active - 1]
            .iter()
            .map(|w| w.text.chars().count())
            .sum();
        let current = &words[active - 1];
        let current_chars = current.text.chars().count();
        let next = words.get(active).map(|w| w.at_ms);
        let within = match next {
            Some(next) if next > current.at_ms => {
                let p =
                    (pos_ms.saturating_sub(current.at_ms)) as f32 / (next - current.at_ms) as f32;
                p.clamp(0.0, 1.0)
            }
            _ => 1.0,
        };
        let filled = done as f32 + current_chars as f32 * within;
        Some((filled / total as f32).clamp(0.0, 1.0))
    }
}

/// `mm:ss`, `mm:ss.xx`, `hh:mm:ss.xxx`. Returns milliseconds.
fn parse_timestamp(tag: &str) -> Option<u64> {
    let parts: Vec<&str> = tag.split(':').collect();
    match parts.len() {
        2 => {
            let mins: u64 = parts[0].trim().parse().ok()?;
            secs_ms(parts[1]).map(|ms| mins * 60_000 + ms)
        }
        3 => {
            let hours: u64 = parts[0].trim().parse().ok()?;
            let mins: u64 = parts[1].trim().parse().ok()?;
            secs_ms(parts[2]).map(|ms| hours * 3_600_000 + mins * 60_000 + ms)
        }
        _ => None,
    }
}

fn secs_ms(s: &str) -> Option<u64> {
    let s = s.trim().replace(',', ".");
    let (whole, frac) = match s.split_once('.') {
        Some((w, f)) => (w, f),
        None => (s.as_str(), ""),
    };
    let secs: u64 = whole.trim().parse().ok()?;
    if secs >= 60 {
        return None;
    }
    let mut frac_ms = 0u64;
    if !frac.is_empty() {
        let digits: String = frac.chars().take(3).collect();
        if !digits.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let v: u64 = digits.parse().ok()?;
        frac_ms = match digits.len() {
            1 => v * 100,
            2 => v * 10,
            _ => v,
        };
    }
    Some(secs * 1000 + frac_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
[ar:Some Artist]
[ti:A Song]
[00:00.00] 
[00:12.40]First line here
[00:18.00]Second line here
[00:23.55]Third line here
";

    #[test]
    fn parses_timings_and_skips_metadata() {
        let l = Lyrics::parse_lrc(SAMPLE).expect("should parse");
        assert!(l.is_synced());
        assert_eq!(l.timing, TimingQuality::LineSync);
        assert_eq!(l.len(), 3, "blank and metadata lines dropped");
        assert_eq!(l.lines[0].at_ms, 12_400);
        assert_eq!(l.lines[0].text, "First line here");
        assert_eq!(l.lines[2].at_ms, 23_550);
    }

    #[test]
    fn resolves_active_line() {
        let l = Lyrics::parse_lrc(SAMPLE).unwrap();
        assert_eq!(l.index_at(0), None);
        assert_eq!(l.index_at(12_399), None);
        assert_eq!(l.index_at(12_400), Some(0));
        assert_eq!(l.index_at(17_999), Some(0));
        assert_eq!(l.index_at(18_000), Some(1));
        assert_eq!(l.index_at(9_999_999), Some(2));
    }

    #[test]
    fn line_progress_is_relative_to_next_line() {
        let l = Lyrics::parse_lrc(SAMPLE).unwrap();
        // 12.400s → 18.000s is a 5.6s line.
        assert!((l.progress(0, 12_400) - 0.0).abs() < 1e-6);
        assert!((l.progress(0, 15_200) - 0.5).abs() < 1e-4);
        assert!((l.progress(0, 60_000) - 1.0).abs() < 1e-6);
    }

    /// The sweep for line-only lyrics is the *estimated* one: it advances across
    /// the line from its timestamp to the next one instead of jumping to a full
    /// fill the moment the line starts. Word timings are preferred where they
    /// exist; see `word_timings_fill_only_up_to_the_sung_word`.
    #[test]
    fn line_timings_sweep_the_line_instead_of_highlighting_it_at_once() {
        let l = Lyrics::parse_lrc(SAMPLE).unwrap();
        // 12.400s → 18.000s is a 5.6s line.
        assert_eq!(l.fill(0, 12_400), 0.0, "an active line starts unfilled");
        assert!((l.fill(0, 15_200) - 0.5).abs() < 1e-4);
        assert_eq!(l.fill(0, 18_000), 1.0, "the next line's timestamp ends it");
        assert_eq!(l.fill(0, 60_000), 1.0);
        assert_eq!(l.word_fill(0, 15_200), None, "no word timings to sweep");
    }

    #[test]
    fn word_timings_fill_only_up_to_the_sung_word() {
        let mut l = Lyrics::parse_lrc("[00:01.00]one two three\n[00:09.00]next\n").unwrap();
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
        ];
        // 13 characters total: "one " 4, "two " 4, "three" 5.
        assert_eq!(l.fill(0, 500), 0.0, "before the line, nothing is filled");
        assert_eq!(l.fill(0, 1_000), 0.0, "first word starts at its timestamp");
        assert!(
            (l.fill(0, 2_000) - 2.0 / 13.0).abs() < 1e-6,
            "half of 'one '"
        );
        assert!((l.fill(0, 3_000) - 4.0 / 13.0).abs() < 1e-6);
        assert!((l.fill(0, 4_000) - 6.0 / 13.0).abs() < 1e-6);
        assert_eq!(l.fill(0, 9_000), 1.0);
    }

    #[test]
    fn word_at_names_the_sung_word_and_its_progress() {
        let mut l = Lyrics::parse_lrc("[00:01.00]one two three\n[00:09.00]next\n").unwrap();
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
        ];
        assert_eq!(l.word_at(0, 500), None, "nothing has started yet");
        let first = l.word_at(0, 1_000).unwrap();
        assert_eq!(
            (first.index, first.start_ms, first.next_ms),
            (0, 1_000, Some(3_000))
        );
        assert_eq!(first.progress, 0.0);
        let half = l.word_at(0, 2_000).unwrap();
        assert_eq!(half.index, 0);
        assert!((half.progress - 0.5).abs() < 1e-6);
        let second = l.word_at(0, 3_500).unwrap();
        assert_eq!(second.index, 1);
        assert!((second.progress - 0.25).abs() < 1e-6);
        // The last word has no next one: it reads as complete.
        let last = l.word_at(0, 6_000).unwrap();
        assert_eq!(last.index, 2);
        assert_eq!(last.next_ms, None);
        assert_eq!(last.progress, 1.0);
        // A line without word timings has no word answer.
        assert_eq!(l.word_at(1, 9_500), None);
        assert_eq!(l.word_at(7, 9_500), None);
    }

    #[test]
    fn supports_multi_timestamp_and_hours() {
        let raw = "[00:10.00][00:20.00]Chorus\n[01:02:03.50]Late line\n";
        let l = Lyrics::parse_lrc(raw).unwrap();
        assert_eq!(l.len(), 3);
        assert_eq!(l.lines[0].at_ms, 10_000);
        assert_eq!(l.lines[1].at_ms, 20_000);
        assert_eq!(l.lines[2].at_ms, 3_723_500);
    }

    #[test]
    fn applies_offset_tag() {
        let raw = "[offset:-500]\n[00:10.00]Shifted\n";
        let l = Lyrics::parse_lrc(raw).unwrap();
        assert_eq!(l.lines[0].at_ms, 9_500);
    }

    /// Enhanced LRC carries an explicit end tag after the text. It is kept as
    /// the line's published end, the offset applies to it like any timestamp,
    /// and a `<` that is not a timestamp stays verbatim in the lyric.
    #[test]
    fn parses_enhanced_lrc_end_tags() {
        let raw = "[00:10.00]hello there <00:12.50>\n[00:14.00]next <not a time>\n[00:18.00]tag first <00:20.00>\n";
        let l = Lyrics::parse_lrc(raw).unwrap();
        assert_eq!(l.lines[0].text, "hello there");
        assert_eq!(l.lines[0].end_ms, Some(12_500));
        assert_eq!(l.lines[1].text, "next <not a time>");
        assert_eq!(l.lines[1].end_ms, None);
        assert_eq!(l.lines[2].text, "tag first");
        assert_eq!(l.lines[2].end_ms, Some(20_000));

        // The offset shifts the end too, and the merge keeps the earlier end.
        let raw = "[offset:500]\n[00:10.00]a <00:12.00>\n[00:10.00]b <00:11.00>\n";
        let l = Lyrics::parse_lrc(raw).unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l.lines[0].text, "a b");
        assert_eq!(l.lines[0].end_ms, Some(11_500));
    }

    #[test]
    fn merges_bilingual_duplicate_timestamps() {
        let raw = "[00:05.00]Hello\n[00:05.00]Bonjour\n";
        let l = Lyrics::parse_lrc(raw).unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l.lines[0].text, "Hello Bonjour");
    }

    #[test]
    fn comma_decimals_and_missing_fraction() {
        let raw = "[00:07,25]Comma\n[01:08]No fraction\n";
        let l = Lyrics::parse_lrc(raw).unwrap();
        assert_eq!(l.lines[0].at_ms, 7_250);
        assert_eq!(l.lines[1].at_ms, 68_000);
    }

    /// Providers do publish `[03:08.32] ` as the last line of a document. A
    /// blank line that survives is an active lyric line with nothing in it, and
    /// it pushes the line actually being sung into the "next" row.
    #[test]
    fn a_timestamped_blank_line_is_not_a_lyric_line() {
        let raw = "[00:01.00]a\n[03:08.32] \n[00:05.00]b\n";
        let l = Lyrics::parse_lrc(raw).unwrap();
        assert_eq!(
            l.len(),
            2,
            "the whitespace-only line was kept: {:?}",
            l.lines
        );
        assert_eq!(l.lines[1].text, "b");
    }

    /// The language invariant: text is what the source supplied. No
    /// transliteration, no script conversion, no normalising one script into
    /// another - Latin, Malayalam and Devanagari all survive byte for byte.
    #[test]
    fn lyric_text_is_kept_verbatim_in_every_script() {
        let latin = "Moham Poothen Nenchinnullil Mazha Pole";
        let malayalam = "മോഹം പൂത്തേൻ നെഞ്ചിന്നുള്ളിൽ മഴ പോലെ";
        let hindi = "मोहम पूतें नेंचिन्नुल्लिल मज़ा पोले";
        let raw = format!("[00:01.00]{latin}\n[00:02.00]{malayalam}\n[00:03.00]{hindi}\n");
        let l = Lyrics::parse_lrc(&raw).unwrap();
        assert_eq!(l.lines[0].text, latin);
        assert_eq!(l.lines[1].text, malayalam);
        assert_eq!(l.lines[2].text, hindi);
        // The active unit is the line itself, text unchanged.
        let t = crate::motion::Track::from_lyrics_with_synth(&l, false);
        assert_eq!(t.text(1, &l), malayalam);
    }

    #[test]
    fn rejects_documents_without_timestamps() {
        assert!(Lyrics::parse_lrc("just some words\nno timings at all\n").is_none());
        let plain = Lyrics::plain("line one\n\nline two\n");
        assert!(!plain.is_synced());
        assert_eq!(plain.timing, TimingQuality::Plain);
        assert_eq!(plain.len(), 2);
        assert_eq!(plain.progress(0, 5_000), 0.0);
    }
}
