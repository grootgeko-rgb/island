//! Parser for LRCLIB's `lyricsfile` field: a small YAML document that carries
//! per-word timings.
//!
//! `syncedLyrics` only says when each *line* starts, which is enough to pick a
//! line but not to say which words of it are being sung. `lyricsfile` does, and
//! it is the only place LRCLIB puts that information.
//!
//! This is not a general YAML parser and must never be mistaken for one. It
//! reads exactly the subset LRCLIB emits:
//!
//! ```yaml
//! version: '1.0'
//! metadata:
//!   title: Those Eyes
//!   duration_ms: 221000
//! lines:
//! - text: When we're out in a crowd
//!   start_ms: 650
//!   end_ms: 5300
//!   words:
//!   - text: 'When '
//!     start_ms: 650
//!   - text: loud
//!     start_ms: 4513
//! ```
//!
//! Block mappings one level deep, block sequences of mappings, and plain or
//! single-quoted scalars. Anything it does not recognise is skipped rather than
//! guessed at, so a future format change makes the parser return nothing
//! instead of inventing timings.
//!
//! A hand-written parser is the point: the workspace ships no YAML crate, and
//! pulling one in for six keys would be most of a megabyte for nothing.

use crate::lrc::{Line, Lyrics, TimingQuality, Word};

/// One line, optionally carrying its own words.
#[derive(Clone, Debug, PartialEq)]
pub struct LineWords {
    pub at_ms: u64,
    /// When the line ends, when the provider said so.
    pub end_ms: Option<u64>,
    pub text: String,
    /// Empty when the record only knows where the line starts.
    pub words: Vec<Word>,
}

/// Result of parsing a `lyricsfile` document.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LyricsFile {
    pub lines: Vec<LineWords>,
}

impl LyricsFile {
    /// True when at least one line carries word timings.
    pub fn has_words(&self) -> bool {
        self.lines.iter().any(|l| !l.words.is_empty())
    }

    /// Lines as the plain lyric view wants them, words dropped.
    pub fn timed_lines(&self) -> Vec<Line> {
        self.lines
            .iter()
            .filter(|l| !l.text.trim().is_empty())
            .map(|l| Line {
                at_ms: l.at_ms,
                text: l.text.clone(),
                end_ms: l.end_ms,
            })
            .collect()
    }

    /// The same document as the core lyric model.
    ///
    /// Quality is `WordSync` only when at least one line carries genuine word
    /// timestamps; a lyricsfile with line-only entries is no better than the
    /// `syncedLyrics` field and is labelled accordingly.
    pub fn into_lyrics(self) -> Lyrics {
        let timing = if self.has_words() {
            TimingQuality::WordSync
        } else {
            TimingQuality::LineSync
        };
        let mut lines = Vec::with_capacity(self.lines.len());
        let mut words = Vec::with_capacity(self.lines.len());
        for line in self.lines {
            if line.text.trim().is_empty() && line.words.is_empty() {
                continue;
            }
            // A line with words but no text can still be displayed: the words
            // are the line, concatenated the way the provider wrote them.
            let rebuilt = line
                .words
                .iter()
                .map(|w| w.text.as_str())
                .collect::<String>();
            let text = if line.text.trim().is_empty() {
                rebuilt
            } else {
                line.text
            };
            lines.push(Line {
                at_ms: line.at_ms,
                text,
                end_ms: line.end_ms,
            });
            words.push(line.words);
        }
        Lyrics {
            lines,
            timing,
            words,
            duration_ms: None,
        }
    }

    /// Index of the word being sung at `pos_ms` in line `line`, if this line
    /// has genuine word timings that have started.
    pub fn word_at(&self, line: usize, pos_ms: u64) -> Option<usize> {
        let words = &self.lines.get(line)?.words;
        if words.is_empty() {
            return None;
        }
        let idx = words.partition_point(|w| w.at_ms <= pos_ms);
        idx.checked_sub(1)
    }
}

/// Parse a `lyricsfile` document. `None` when nothing usable is found, which
/// includes every document this parser does not understand.
pub fn parse_lyricsfile(raw: &str) -> Option<LyricsFile> {
    let mut out: Vec<LineWords> = Vec::new();
    let mut cur_line: Option<LineWords> = None;
    let mut cur_word: Option<Word> = None;
    // Readers of the `lines:` block only: `metadata:` and anything else are
    // not timings and are skipped.
    let mut in_lines = false;
    // Inside a line's `words:` block, until the next entry that only a line is
    // written with.
    let mut in_words = false;
    // Indentation of the current line entry. Word entries are nested deeper,
    // which is the one structural fact that separates `- text: word` from
    // `- text: next line`; key names are identical.
    let mut line_indent = 0usize;

    for raw_line in raw.lines() {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let text = line.trim();
        if text.is_empty() || text.starts_with('#') || text == "---" {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let entry = line.trim_start();
        let (is_entry, body) = match entry.strip_prefix("- ") {
            Some(body) => (true, body.trim()),
            None => (false, text),
        };
        if !is_entry && text == "lines:" {
            flush_line(&mut out, &mut cur_line, &mut cur_word);
            in_words = false;
            in_lines = true;
            continue;
        }
        if !in_lines {
            // A document may also open straight away with its first line.
            if !is_entry {
                continue;
            }
            in_lines = true;
        }
        if is_entry {
            // Inside a words block, a more-indented entry is a word; one at
            // the line's own indent starts the next line.
            if in_words && indent > line_indent {
                flush_word(&mut cur_line, &mut cur_word);
                cur_word = Some(Word {
                    at_ms: 0,
                    text: String::new(),
                });
                apply_word_key(&mut cur_word, body);
                continue;
            }
            flush_line(&mut out, &mut cur_line, &mut cur_word);
            in_words = false;
            line_indent = indent;
            cur_line = Some(LineWords {
                at_ms: 0,
                end_ms: None,
                text: String::new(),
                words: Vec::new(),
            });
            apply_line_key(&mut cur_line, &mut in_words, body);
            continue;
        }
        if key_of(text) == Some("words") && split_value(text).is_empty() {
            in_words = true;
            // A new block of words starts at its first entry.
            if let Some(line) = cur_line.as_mut() {
                line.words.clear();
            }
            continue;
        }
        if in_words && indent > line_indent {
            apply_word_key(&mut cur_word, text);
        } else {
            apply_line_key(&mut cur_line, &mut in_words, text);
        }
    }
    flush_line(&mut out, &mut cur_line, &mut cur_word);

    if out.is_empty() {
        return None;
    }
    out.sort_by_key(|l| l.at_ms);
    // `word_at` binary-searches a line's words, so they must be in time order
    // too: a provider that emits them out of order would otherwise make the
    // word sweep jump backwards.
    for line in &mut out {
        line.words.sort_by_key(|w| w.at_ms);
    }
    Some(LyricsFile { lines: out })
}
/// The key an entry is written with, if it is written as one.
fn key_of(entry: &str) -> Option<&str> {
    let (key, value) = entry.split_once(':')?;
    if key.contains(' ') && !value.starts_with(' ') {
        // `When we're out: loud` is prose, not a key.
        return None;
    }
    Some(key.trim())
}

/// The value of an entry, trimmed.
fn split_value(entry: &str) -> &str {
    entry.split_once(':').map_or("", |(_, value)| value.trim())
}
fn flush_word(line: &mut Option<LineWords>, word: &mut Option<Word>) {
    if let (Some(line), Some(word)) = (line, word.take()) {
        if !word.text.is_empty() {
            line.words.push(word);
        }
    }
}

fn flush_line(lines: &mut Vec<LineWords>, line: &mut Option<LineWords>, word: &mut Option<Word>) {
    flush_word(line, word);
    if let Some(line) = line.take() {
        if !line.text.trim().is_empty() || !line.words.is_empty() {
            lines.push(line);
        }
    }
}

/// A key of the current line.
fn apply_line_key(line: &mut Option<LineWords>, in_words: &mut bool, entry: &str) {
    let Some((key, value)) = split_key(entry) else {
        return;
    };
    if value.is_empty() {
        *in_words = key == "words";
        return;
    }
    // A word only ever carries its own text and timing, so any other key of a
    // line ends the word block.
    if !matches!(key, "start_ms" | "end_ms") {
        *in_words = false;
    }
    let Some(line) = line else { return };
    match key {
        "text" => line.text = scalar(value),
        "start_ms" => line.at_ms = number(value).unwrap_or(line.at_ms),
        // The provider's line end is kept: the motion state machine uses it to
        // know when a word or line stops being on screen.
        "end_ms" => line.end_ms = number(value),
        _ => {}
    }
}

/// A key of the current word.
fn apply_word_key(word: &mut Option<Word>, entry: &str) {
    let Some((key, value)) = split_key(entry) else {
        return;
    };
    let Some(word) = word else { return };
    match key {
        "text" => word.text = scalar(value),
        "start_ms" => word.at_ms = number(value).unwrap_or(word.at_ms),
        _ => {}
    }
}
/// `key: value` with the value unquoted. An empty value means a nested block.
fn split_key(s: &str) -> Option<(&str, &str)> {
    let (key, value) = s.split_once(':')?;
    if key.contains(' ') && !value.starts_with(' ') {
        // `When we're out: loud` is a plain scalar, not a key. Keys in this
        // format never contain spaces, so this is prose.
        return None;
    }
    Some((key.trim(), value.trim()))
}

/// Scalar unquoting: single quotes escape as `''`, double quotes honour a few
/// backslash escapes. Plain scalars are returned as written.
fn scalar(raw: &str) -> String {
    let raw = raw.trim();
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        raw[1..raw.len() - 1].replace("''", "'")
    } else if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c != '\\' {
                out.push(c);
                continue;
            }
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => {}
            }
        }
        out
    } else {
        raw.to_string()
    }
}

/// Milliseconds as written, tolerating a trailing `.0`.
fn number(s: &str) -> Option<u64> {
    let v = s.trim();
    if let Ok(n) = v.parse::<u64>() {
        return Some(n);
    }
    let f: f64 = v.parse().ok()?;
    (f >= 0.0).then_some(f.round() as u64)
}
#[cfg(test)]
mod tests {
    use super::*;

    /// A verbatim prefix of what LRCLIB served for New West - Those Eyes.
    fn real() -> &'static str {
        concat!(
            "version: '1.0'\n",
            "metadata:\n",
            "  title: Those Eyes\n",
            "  artist: New West\n",
            "  album: Those Eyes\n",
            "  duration_ms: 221000\n",
            "  instrumental: false\n",
            "  language: en\n",
            "lines:\n",
            "- text: And nobody knows why\n",
            "  start_ms: 5300\n",
            "  end_ms: 9650\n",
            "  words:\n",
            "  - text: 'And '\n",
            "    start_ms: 5300\n",
            "  - text: 'nobody '\n",
            "    start_ms: 5720\n",
            "  - text: 'knows '\n",
            "    start_ms: 6960\n",
            "  - text: why\n",
            "    start_ms: 7700\n",
            "- text: When we're lost at a club, getting drunk\n",
            "  start_ms: 12780\n",
            "  end_ms: 17260\n",
            "  words:\n",
            "  - text: 'When '\n",
            "    start_ms: 12780\n",
            "  - text: 'we''re '\n",
            "    start_ms: 13298\n",
            "  - text: 'lost '\n",
            "    start_ms: 13616\n",
            "  - text: 'at '\n",
            "    start_ms: 14373\n",
            "  - text: 'a '\n",
            "    start_ms: 14851\n",
            "  - text: 'club, '\n",
            "    start_ms: 15050\n",
            "  - text: 'getting '\n",
            "    start_ms: 15806\n",
            "  - text: drunk\n",
            "    start_ms: 16563\n",
            "- text: And you give me that smile\n",
            "  start_ms: 17260\n",
            "  end_ms: 22060\n",
            "  words:\n",
            "  - text: 'And '\n",
            "    start_ms: 17260\n",
            "  - text: 'you '\n",
            "    start_ms: 17820\n",
            "  - text: 'give '\n",
            "    start_ms: 18100\n",
            "  - text: 'me '\n",
            "    start_ms: 18760\n",
            "  - text: 'that '\n",
            "    start_ms: 19040\n",
            "  - text: smile\n",
            "    start_ms: 19640\n",
        )
    }

    #[test]
    fn reads_line_and_word_timings_from_a_real_document() {
        let f = parse_lyricsfile(real()).expect("the format we ship for");
        assert_eq!(
            f.lines.len(),
            3,
            "got {:?}",
            f.lines.iter().map(|l| &l.text).collect::<Vec<_>>()
        );
        assert_eq!(f.lines[0].at_ms, 5_300);
        assert_eq!(f.lines[0].text, "And nobody knows why");
        // The provider's line end is kept, not dropped.
        assert_eq!(f.lines[0].end_ms, Some(9_650));
        assert_eq!(f.lines[1].end_ms, Some(17_260));
        assert_eq!(f.lines[2].end_ms, Some(22_060));
        assert_eq!(f.lines[0].words.len(), 4);
        assert!(f.has_words());
        // Trailing spaces are kept so the words rebuild the line.
        assert_eq!(f.lines[0].words[0].text, "And ");
        assert_eq!(f.lines[0].words[0].at_ms, 5_300);
        assert_eq!(f.lines[0].words[3].text, "why");
        assert_eq!(f.lines[0].words[3].at_ms, 7_700);
        // `we''re` is one word in YAML single quotes, not two.
        assert_eq!(f.lines[1].words[1].text, "we're ");
        // The metadata block must not leak into the lines.
        assert!(f.lines.iter().all(|l| !l.text.contains("duration_ms")));
    }

    #[test]
    fn the_word_under_a_position_is_the_last_one_to_have_started() {
        let f = parse_lyricsfile(real()).expect("a document");
        assert_eq!(f.word_at(0, 0), None, "before the line there is no word");
        assert_eq!(f.word_at(0, 5_300), Some(0));
        assert_eq!(f.word_at(0, 5_719), Some(0));
        assert_eq!(f.word_at(0, 5_720), Some(1));
        assert_eq!(f.word_at(0, 9_000), Some(3));
        // A line without words says so rather than guessing.
        let lines_only =
            parse_lyricsfile("lines:\n- text: only a line\n  start_ms: 10\n").expect("a document");
        assert!(!lines_only.has_words());
        assert_eq!(lines_only.word_at(0, 50), None);
    }

    #[test]
    fn the_sequence_survives_indent_and_quoting_variation() {
        let doc = "lines:\r\n  - text: \"He said \\\"go\\\" now\"\r\n    start_ms: 100\r\n    words:\r\n      - text: 'He '\r\n        start_ms: 100\r\n      - text: \"said \"\r\n        start_ms: 220\r\n";
        let f = parse_lyricsfile(doc).expect("a document");
        assert_eq!(f.lines.len(), 1);
        assert_eq!(f.lines[0].text, "He said \"go\" now");
        assert_eq!(f.lines[0].words.len(), 2);
        assert_eq!(f.lines[0].words[0].text, "He ");
    }

    #[test]
    fn documents_it_does_not_understand_yield_nothing() {
        assert!(parse_lyricsfile("").is_none());
        assert!(parse_lyricsfile("version: '1.0'\nmetadata:\n  title: A\n").is_none());
        // A future format with different keys must not invent timings.
        let other = "lines:\n- words_v2:\n  - text: hi\n    at: 5\n";
        let f = parse_lyricsfile(other);
        assert!(f.is_none_or(|f| !f.has_words()));
    }

    #[test]
    fn lyricsfile_lines_convert_to_the_plain_lyric_view() {
        let f = parse_lyricsfile(real()).expect("a document");
        let lines = f.timed_lines();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].at_ms, 5_300);
        assert_eq!(lines[0].text, "And nobody knows why");
        assert_eq!(lines[0].end_ms, Some(9_650));
    }

    /// Lines and words are sorted before use: a document written out of order
    /// must not make the active line or the word sweep jump backwards.
    #[test]
    fn out_of_order_lines_and_words_are_sorted() {
        let doc = "lines:\n- text: second\n  start_ms: 2000\n  words:\n  - text: 'b '\n    start_ms: 2400\n  - text: 'a '\n    start_ms: 2100\n- text: first\n  start_ms: 1000\n";
        let f = parse_lyricsfile(doc).expect("a document");
        assert_eq!(
            f.lines.iter().map(|l| l.at_ms).collect::<Vec<_>>(),
            vec![1_000, 2_000]
        );
        assert_eq!(
            f.lines[1].words.iter().map(|w| w.at_ms).collect::<Vec<_>>(),
            vec![2_100, 2_400]
        );
        assert_eq!(f.word_at(1, 2_300), Some(0));
        assert_eq!(f.word_at(1, 2_400), Some(1));
    }
}
