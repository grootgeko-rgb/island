//! LRC parsing and playback-position → lyric resolution.
//!
//! Handles what real `.lrc` files actually contain: multiple timestamps per
//! line, `hh:mm:ss` forms, comma decimals, `[offset:…]`, metadata tags, and
//! bilingual files where two lines share a timestamp.

/// One lyric line. `at_ms` is absolute milliseconds from track start.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub at_ms: u64,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Lyrics {
    pub lines: Vec<Line>,
    /// False for plain-text lyrics that carry no timings.
    pub synced: bool,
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
            let text = rest.trim().to_string();
            if text.is_empty() {
                continue;
            }
            for ms in stamps {
                let adjusted = (ms as i64 + offset_ms).max(0) as u64;
                entries.push(Line {
                    at_ms: adjusted,
                    text: text.clone(),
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
                }
                _ => merged.push(entry),
            }
        }

        Some(Lyrics {
            lines: merged,
            synced: true,
            duration_ms: None,
        })
    }

    /// Plain, untimed lyrics. The view slow-scrolls these instead of
    /// karaoke-filling them.
    pub fn plain(raw: &str) -> Lyrics {
        let lines = raw
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .map(|l| Line {
                at_ms: 0,
                text: l.to_string(),
            })
            .collect();
        Lyrics {
            lines,
            synced: false,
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

    pub fn next_index(&self, idx: usize) -> Option<usize> {
        if idx + 1 < self.lines.len() {
            Some(idx + 1)
        } else {
            None
        }
    }

    /// Fraction of the line that should be karaoke-filled, `0.0..=1.0`.
    pub fn progress(&self, idx: usize, pos_ms: u64) -> f32 {
        let Some(line) = self.lines.get(idx) else {
            return 0.0;
        };
        if !self.synced {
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
        assert!(l.synced);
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

    #[test]
    fn rejects_documents_without_timestamps() {
        assert!(Lyrics::parse_lrc("just some words\nno timings at all\n").is_none());
        let plain = Lyrics::plain("line one\n\nline two\n");
        assert!(!plain.synced);
        assert_eq!(plain.len(), 2);
        assert_eq!(plain.progress(0, 5_000), 0.0);
    }
}
