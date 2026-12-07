//! Lyrics for whatever SMTC says is playing: an LRCLIB lookup, a disk cache so
//! a track is fetched once, and a worker thread so the lookup never blocks a
//! frame.
//!
//! The split matters: parsing lives in island_core::lrc and is already tested
//! there; this module owns transport, matching and the cache, and the app owns
//! which line is current.

use crate::net;
use island_core::lrc::Lyrics;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};

/// What to look up. 'tag' comes back verbatim so the UI thread can drop a
/// result that arrived after the track changed.
#[derive(Clone, Debug)]
pub struct Query {
    pub tag: String,
    pub artist: String,
    pub title: String,
    pub album: String,
    pub duration_ms: f64,
}

pub struct Fetched {
    pub tag: String,
    pub lyrics: Option<Lyrics>,
}

/// Start the worker. Requests queue on a channel; a failed spawn simply leaves
/// a receiver whose sender errors, which the caller already ignores.
pub fn spawn() -> (Sender<Query>, Receiver<Fetched>) {
    let (req_tx, req_rx) = channel::<Query>();
    let (res_tx, res_rx) = channel::<Fetched>();
    let _ = std::thread::Builder::new()
        .name("lyrics".into())
        .spawn(move || {
            for q in req_rx {
                let lyrics = lookup(&q);
                if res_tx.send(Fetched { tag: q.tag, lyrics }).is_err() {
                    break;
                }
            }
        });
    (req_tx, res_rx)
}

/// Cache first, network second. A cache file only exists once a lookup
/// succeeded, so a hit is authoritative and a miss costs one request.
fn lookup(q: &Query) -> Option<Lyrics> {
    load_or_fetch(cache_path(&q.artist, &q.title, q.duration_ms), || fetch(q))
}

/// The cache half of a lookup, with the fetch passed in so it can be tested
/// without a network or an environment variable.
fn load_or_fetch(path: PathBuf, fetch: impl FnOnce() -> Option<String>) -> Option<Lyrics> {
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Some(lyrics) = parse(&text) {
            return Some(lyrics);
        }
    }
    let text = fetch()?;
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, text.as_bytes());
    parse(&text)
}

/// Read and parse a lyric document from disk, the one route both the cache and
/// the `--lyrics-file` sidecar take.
pub fn parse_file(path: &std::path::Path) -> Option<Lyrics> {
    let text = std::fs::read_to_string(path).ok()?;
    parse(&text)
}

/// The exact endpoint knows about duration and album, so it either hits the
/// right recording or nothing.
fn exact_url(q: &Query) -> String {
    let duration = q.duration_ms.max(0.0).round() as i64;
    format!(
        "https://lrclib.net/api/get?artist_name={}&track_name={}&album_name={}&duration={duration}",
        enc(&q.artist),
        enc(&q.title),
        enc(&q.album)
    )
}

fn search_url(q: &Query) -> String {
    format!(
        "https://lrclib.net/api/search?q={}",
        enc(format!("{} {}", q.artist, q.title).trim())
    )
}

/// Exact lookup first, then a free-text search.
fn fetch(q: &Query) -> Option<String> {
    if let Some(body) = net::get(&exact_url(q), 4000) {
        if let Some(text) = text_from_json(&body) {
            return Some(text);
        }
    }
    let body = net::get(&search_url(q), 4000)?;
    text_from_json(&body)
}

/// Diagnostic entry point for `--lyrics`: one lookup, narrating each step so a
/// network failure is visible instead of looking like "this song has none".
pub fn probe(q: &Query) -> Option<Lyrics> {
    let path = cache_path(&q.artist, &q.title, q.duration_ms);
    println!("[lyrics] cache {}", path.display());
    if let Ok(text) = std::fs::read_to_string(&path) {
        println!("[lyrics] cache hit ({} bytes)", text.len());
        return parse(&text);
    }
    let exact = exact_url(q);
    let mut text = None;
    match net::get(&exact, 4000) {
        Some(body) => {
            println!("[lyrics] get {} bytes", body.len());
            println!("[lyrics] head {}", body.chars().take(96).collect::<String>().replace('\n', " "));
            text = text_from_json(&body);
            println!("[lyrics] exact match: {}", text.is_some());
        }
        None => println!("[lyrics] get failed"),
    }
    if text.is_none() {
        let search = search_url(q);
        println!("[lyrics] search {search}");
        match net::get(&search, 4000) {
            Some(body) => {
                println!("[lyrics] search {} bytes", body.len());
                text = text_from_json(&body);
                println!("[lyrics] search match: {}", text.is_some());
            }
            None => println!("[lyrics] search failed"),
        }
    }
    let lyrics = text.as_deref().and_then(parse);
    if lyrics.is_some() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&path, text.as_deref().unwrap_or(""));
    }
    lyrics
}

fn parse(text: &str) -> Option<Lyrics> {
    if let Some(lyrics) = Lyrics::parse_lrc(text) {
        return Some(lyrics);
    }
    let plain = Lyrics::plain(text);
    (!plain.is_empty()).then_some(plain)
}

/// Prefer timed lyrics; fall back to the plain ones LRCLIB also stores.
pub fn text_from_json(json: &str) -> Option<String> {
    json_string_field(json, "syncedLyrics")
        .filter(|s| !s.trim().is_empty())
        .or_else(|| json_string_field(json, "plainLyrics").filter(|s| !s.trim().is_empty()))
}

/// First string value for 'key'. Later occurrences are tried too: a search
/// response is an array, and the first match may carry a null syncedLyrics.
pub fn json_string_field(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut from = 0usize;
    while let Some(offset) = json[from..].find(&needle) {
        let after = from + offset + needle.len();
        from = after;
        let rest = json[after..].trim_start();
        let Some(rest) = rest.strip_prefix(':') else {
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('"') else {
            continue;
        };
        if let Some(value) = decode_string(rest) {
            return Some(value);
        }
    }
    None
}

/// Decode a JSON string body, stopping at the closing quote.
fn decode_string(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'u' => {
                    let high = hex4(&mut chars)?;
                    let code = if (0xD800..0xDC00).contains(&high) {
                        if chars.next()? != '\\' || chars.next()? != 'u' {
                            return None;
                        }
                        let low = hex4(&mut chars)?;
                        if !(0xDC00..0xE000).contains(&low) {
                            return None;
                        }
                        0x1_0000 + ((high - 0xD800) << 10) + (low - 0xDC00)
                    } else {
                        high
                    };
                    out.push(char::from_u32(code)?);
                }
                _ => return None,
            },
            c => out.push(c),
        }
    }
    None
}

fn hex4(chars: &mut std::str::Chars<'_>) -> Option<u32> {
    let mut value = 0u32;
    for _ in 0..4 {
        value = value * 16 + chars.next()?.to_digit(16)?;
    }
    Some(value)
}

/// Percent-encode a query parameter. Only the unreserved set survives.
fn enc(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len() + 16);
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => {
                out.push('%');
                out.push(HEX[(byte >> 4) as usize] as char);
                out.push(HEX[(byte & 0x0F) as usize] as char);
            }
        }
    }
    out
}

fn cache_dir() -> PathBuf {
    match std::env::var("LOCALAPPDATA") {
        Ok(base) if !base.is_empty() => PathBuf::from(base).join("island").join("lyrics"),
        _ => std::env::temp_dir().join("island-lyrics"),
    }
}

/// One file per (artist, title, length). The length is in the key on purpose:
/// the same song has album cuts, live takes and remasters that differ by
/// seconds, and their timings must not be mixed.
pub fn cache_path(artist: &str, title: &str, duration_ms: f64) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    let seconds = (duration_ms.max(0.0) / 1000.0).round() as i64;
    format!(
        "{}|{}|{seconds}",
        artist.trim().to_lowercase(),
        title.trim().to_lowercase()
    )
    .hash(&mut hasher);
    let slug = slug(&format!("{artist}-{title}"));
    cache_dir().join(format!("{slug}-{:016x}.lrc", hasher.finish()))
}

/// Filename-safe fragment: a readable prefix for humans poking at the cache.
fn slug(s: &str) -> String {
    let mut out = String::new();
    let mut pending_dash = false;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            out.push(c.to_ascii_lowercase());
            pending_dash = false;
        } else {
            pending_dash = true;
        }
    }
    out.chars().take(48).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_parameters_are_escaped() {
        assert_eq!(enc("Sushin Shyam"), "Sushin%20Shyam");
        assert_eq!(enc("A&B=C"), "A%26B%3DC");
        // Non-ASCII is encoded as its UTF-8 bytes, which is what LRCLIB wants.
        assert_eq!(enc("Paava"), "Paava");
        assert_eq!(enc("\u{e9}"), "%C3%A9");
    }

    #[test]
    fn json_fields_are_decoded() {
        let body = r#"{"id":1,"trackName":"A \"B\"","syncedLyrics":"[00:01.00]one\n[00:02.00]two","plainLyrics":null}"#;
        assert_eq!(json_string_field(body, "trackName").as_deref(), Some("A \"B\""));
        assert_eq!(
            json_string_field(body, "syncedLyrics").as_deref(),
            Some("[00:01.00]one\n[00:02.00]two")
        );
        // A null is not a value: the search continues, then gives up.
        assert_eq!(json_string_field(body, "plainLyrics"), None);
        assert_eq!(json_string_field(body, "missing"), None);
    }

    #[test]
    fn unicode_escapes_survive_including_surrogate_pairs() {
        let body = r#"{"syncedLyrics":"\u0b89\u0ba9\u0bcd \u4f60\u597d \ud83c\udfa7"}"#;
        assert_eq!(
            json_string_field(body, "syncedLyrics").as_deref(),
            Some("\u{b89}\u{ba9}\u{bcd} \u{4f60}\u{597d} \u{1f3a7}")
        );
    }

    #[test]
    fn search_results_skip_null_entries() {
        // The first hit is instrumental (null), the second has plain lyrics.
        let body = r#"[{"syncedLyrics":null,"plainLyrics":null},{"syncedLyrics":null,"plainLyrics":"line one\nline two"}]"#;
        assert_eq!(
            text_from_json(body).as_deref(),
            Some("line one\nline two"),
            "a null in the first hit must not end the search"
        );
    }

    #[test]
    fn synced_lyrics_win_over_plain() {
        let body = r#"{"syncedLyrics":"[00:01.00]timed","plainLyrics":"untimed"}"#;
        assert_eq!(text_from_json(body).as_deref(), Some("[00:01.00]timed"));
    }

    #[test]
    fn parsing_falls_back_to_plain_text() {
        let synced = parse("[00:01.00]a\n[00:05.00]b").expect("timed lyrics");
        assert!(synced.synced);
        assert_eq!(synced.lines.len(), 2);

        let plain = parse("just\nwords").expect("plain lyrics");
        assert!(!plain.synced);
        assert_eq!(plain.lines.len(), 2);

        assert!(parse("   \n ").is_none());
    }

    #[test]
    fn cache_keys_separate_tracks_and_versions() {
        let a = cache_path("Sushin Shyam", "Rathinamo", 189_000.0);
        let b = cache_path("sushin shyam ", "RATHINAMO", 189_000.0);
        assert_eq!(a, b, "case and padding must not split the cache");
        let live = cache_path("Sushin Shyam", "Rathinamo", 240_000.0);
        assert_ne!(a, live, "a different length is a different recording");

        let name = a.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.ends_with(".lrc"));
        assert!(name.starts_with("sushin-shyam-rathinamo-"), "readable prefix, got {name}");
        assert!(name.is_ascii(), "cache names stay ASCII: {name}");
    }

    #[test]
    fn a_lookup_is_cached_and_read_back_without_the_network() {
        // A name no other run can collide with: tests run concurrently, and a
        // fixed pid-based name makes this test fail only when both cache tests
        // happen to overlap.
        let dir = scratch_dir().join(format!(
            "island-lyrics-test-{}-{:x}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let path = dir.join("cache.lrc");
        let _ = std::fs::remove_dir_all(&dir);
        let doc = "[00:01.00]first\n[00:02.00]second";
        let first = load_or_fetch(path.clone(), || Some(doc.to_string())).expect("fresh lookup");
        assert_eq!(first.lines.len(), 2);
        // The second pass must not call the fetcher at all.
        let second = load_or_fetch(path.clone(), || panic!("cache hit must not fetch"));
        assert_eq!(second.expect("cached lookup").lines.len(), 2);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }

    /// The cache tests need somewhere writable. `CARGO_TARGET_TMPDIR` is set by
    /// cargo for integration tests only, so fall back to a directory next to the
    /// test binary — the system temp dir is refused on some hardened setups.
    fn scratch_dir() -> std::path::PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("island-test-scratch")))
            .unwrap_or_else(|| std::env::temp_dir().join("island-test-scratch"))
    }

    #[test]
    fn a_failed_lookup_writes_nothing() {
        let dir = scratch_dir().join(format!("island-lyrics-miss-{}", std::process::id()));
        let path = dir.join("miss.lrc");
        assert!(load_or_fetch(path.clone(), || None).is_none());
        assert!(!path.exists(), "a miss must not poison the cache");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn slugs_stay_short_and_printable() {
        assert_eq!(slug("A: B / C?"), "a-b-c");
        assert_eq!(slug("!!!"), "");
        assert!(slug(&"x".repeat(200)).len() <= 48);
    }
}
