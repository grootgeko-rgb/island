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

/// Which script the listener wants to read.
///
/// A Tamil or Devanagari recording usually has two uploads: the original script
/// and a romanised one. Picking whichever came back first is how a song whose
/// words the listener reads as "Nee enna" arrived on the island as Tamil script.
///
/// This is a preference between comparable candidates, not a filter — timings
/// still win, because a karaoke band with no timestamps is not a karaoke band.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Script {
    /// Prefer romanised lyrics. The default, because the island's own UI is
    /// English.
    #[default]
    Latin,
    /// Prefer the original script.
    Native,
    /// No opinion; identity and timing alone decide.
    Any,
}

impl Script {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "native" | "original" => Script::Native,
            "any" | "off" => Script::Any,
            _ => Script::Latin,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Script::Latin => "latin",
            Script::Native => "native",
            Script::Any => "any",
        }
    }
}

/// What to look up. 'tag' comes back verbatim so the UI thread can drop a
/// result that arrived after the track changed.
#[derive(Clone, Debug)]
pub struct Query {
    pub tag: String,
    pub artist: String,
    pub title: String,
    pub album: String,
    pub duration_ms: f64,
    pub script: Script,
}

pub struct Fetched {
    pub tag: String,
    pub lyrics: Option<Lyrics>,
}

/// One record from LRCLIB, with enough context to judge whether it is the
/// recording the user is actually hearing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Candidate {
    pub track: String,
    pub artist: String,
    pub album: String,
    /// Length in ms; `0` when the record does not say.
    pub duration_ms: f64,
    pub synced: Option<String>,
    pub plain: Option<String>,
}

impl Candidate {
    /// Timed lyrics win over plain ones: the island's lyric band is a karaoke
    /// band, and a line with no position has nowhere to go.
    pub fn text(&self) -> Option<&str> {
        self.synced
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.plain.as_deref().filter(|s| !s.trim().is_empty()))
    }
}

/// A candidate below this is not worth showing: wrong song, wrong recording, or
/// both. Showing nothing lets a future run retry; showing the wrong words does
/// not.
const MIN_SCORE: f32 = 1.0;
/// What a timed version is worth on its own. High enough that it beats an
/// untimed translation of the same song, which is the trade the island wants:
/// no timings, no karaoke band.
const SCORE_SYNCED: f32 = 10.0;

/// Lowercase alphanumerics only, so `"Nee Enna?"` and `"nee enna"` compare equal.
fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// What fraction of the letters in this text are ASCII?
///
/// A fraction rather than a yes/no because LRCLIB's uploads are not cleanly
/// split: a Tamil song often has a "romanised" version that is really Tamil
/// script with English words in it ("Hey என்க கோலி soda'வே"). Calling that
/// Latin because it happens to be 51 % ASCII would prefer it over a properly
/// romanised file. Only a clearly-Latin document counts.
pub fn latin_ratio(text: &str) -> f32 {
    let (mut latin, mut other) = (0usize, 0usize);
    for ch in text.chars() {
        if !ch.is_alphabetic() {
            continue;
        }
        if ch.is_ascii_alphabetic() {
            latin += 1;
        } else {
            other += 1;
        }
    }
    let total = latin + other;
    if total == 0 {
        0.0
    } else {
        latin as f32 / total as f32
    }
}

/// Clearly romanised: 85 % of the letters are ASCII. Below that the text is
/// mixed or native, and the script preference has no opinion.
pub fn is_latin(text: &str) -> bool {
    latin_ratio(text) >= LATIN_MIN
}

/// Above this, a lyric document reads as Latin text.
const LATIN_MIN: f32 = 0.85;
/// Below this, it is unambiguously the original script.
const NATIVE_MAX: f32 = 0.15;

/// Every top-level JSON object in `json`, as a slice each.
///
/// `/api/get` answers with one object and `/api/search` with an array of them,
/// and both need the same treatment. String literals are tracked so a brace in
/// a lyric cannot end an object early — which matters here, because the payload
/// *is* the lyrics.
pub fn json_objects(json: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, b) in json.bytes().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => {
                if depth == 0 {
                    start = i;
                }
                depth += 1;
            }
            b'}' => {
                if depth == 1 {
                    // ASCII braces, so both ends are char boundaries.
                    out.push(&json[start..=i]);
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    out
}

/// First number value for 'key'. LRCLIB reports duration as seconds.
pub fn json_number_field(json: &str, key: &str) -> Option<f64> {
    let needle = format!("\"{key}\"");
    let at = json.find(&needle)?;
    let rest = json[at + needle.len()..].trim_start().strip_prefix(':')?;
    let rest = rest.trim_start();
    let end = rest
        .find(|c: char| {
            !(c.is_ascii_digit() || c == '.' || c == '-' || c == 'e' || c == 'E' || c == '+')
        })
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// Parse a response into candidates, dropping records that carry no lyrics at
/// all — an instrumental is not a match to be scored, it is a miss.
pub fn candidates(json: &str) -> Vec<Candidate> {
    json_objects(json)
        .into_iter()
        .filter_map(|obj| {
            let c = Candidate {
                track: json_string_field(obj, "trackName").unwrap_or_default(),
                artist: json_string_field(obj, "artistName").unwrap_or_default(),
                album: json_string_field(obj, "albumName").unwrap_or_default(),
                duration_ms: json_number_field(obj, "duration")
                    .map(|s| s * 1000.0)
                    .unwrap_or(0.0),
                synced: json_string_field(obj, "syncedLyrics").filter(|s| !s.trim().is_empty()),
                plain: json_string_field(obj, "plainLyrics").filter(|s| !s.trim().is_empty()),
            };
            (c.synced.is_some() || c.plain.is_some()).then_some(c)
        })
        .collect()
}

/// How well a candidate answers the query. Deliberately readable rather than
/// clever: each term is evidence, and the weights say how much each is worth.
///
/// The identity terms (length, title, artist) are summed first so the script
/// preference can be applied only when there is an identity to prefer *within*.
/// Without that, a script bonus was enough to smuggle in a record that matched
/// on nothing else.
fn score(c: &Candidate, q: &Query) -> f32 {
    let mut identity = 0.0;

    // Length is the strongest single piece of evidence that this is the same
    // recording rather than a live take, a remaster or a cover.
    if q.duration_ms > 0.0 && c.duration_ms > 0.0 {
        let d = (c.duration_ms - q.duration_ms).abs() / 1000.0;
        identity += if d <= 2.0 {
            6.0
        } else if d <= 5.0 {
            4.0
        } else if d <= 10.0 {
            2.0
        } else {
            0.0
        };
        // Thirty seconds out is not the same recording, whatever it is called.
        if d > 30.0 {
            identity -= 14.0;
        }
    }

    let (qt, qa) = (norm(&q.title), norm(&q.artist));
    let (ct, ca) = (norm(&c.track), norm(&c.artist));
    if !qt.is_empty() && !ct.is_empty() {
        identity += if ct == qt {
            5.0
        } else if ct.contains(&qt) || qt.contains(&ct) {
            2.5
        } else {
            0.0
        };
    }
    if !qa.is_empty() && !ca.is_empty() {
        identity += if ca == qa {
            4.0
        } else if ca.contains(&qa) || qa.contains(&ca) {
            2.0
        } else {
            0.0
        };
    }
    // The album is what separates the language versions of a film song: a
    // search for "Rowdy Baby" returns the Tamil, Telugu and Malayalam uploads,
    // and their album names are the only field that says which is which.
    let qal = norm(&q.album);
    let cal = norm(&c.album);
    if !qal.is_empty() && !cal.is_empty() {
        identity += if cal == qal {
            5.0
        } else if cal.contains(&qal) || qal.contains(&cal) {
            2.5
        } else {
            0.0
        };
    }

    let mut s = identity;
    if c.synced.is_some() {
        s += SCORE_SYNCED;
    }
    if q.script != Script::Any && identity > 0.0 {
        if let Some(t) = c.text() {
            let ratio = latin_ratio(t);
            // Three bands, not two. "Romanised" and "original script" are nudged
            // apart; a mixed upload is left alone rather than being classified
            // by whichever side happens to have one more letter.
            let wants_latin = q.script == Script::Latin;
            if ratio >= LATIN_MIN {
                s += if wants_latin { 4.0 } else { -4.0 };
            } else if ratio <= NATIVE_MAX {
                s += if wants_latin { -4.0 } else { 4.0 };
            }
        }
    }
    s
}

/// Does this text satisfy the listener's script preference? Used to decide
/// whether a search result is allowed to *replace* a known-good record.
fn acceptable(text: &str, script: Script) -> bool {
    match script {
        Script::Latin => is_latin(text),
        Script::Native => latin_ratio(text) <= NATIVE_MAX,
        Script::Any => true,
    }
}

/// The best candidate's lyrics, or nothing.
///
/// Ties keep the earlier candidate on purpose: the exact endpoint is queried
/// first, so when a search result merely matches it the exact one wins.
pub fn pick(cands: &[Candidate], q: &Query) -> Option<String> {
    let mut best: Option<(f32, &Candidate)> = None;
    for c in cands.iter().filter(|c| c.text().is_some()) {
        let s = score(c, q);
        if best.is_none_or(|(bs, _)| s > bs) {
            best = Some((s, c));
        }
    }
    let (s, c) = best?;
    (s >= MIN_SCORE).then(|| c.text().unwrap_or_default().to_string())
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
    load_or_fetch(
        cache_path(&q.artist, &q.title, q.duration_ms, q.script),
        || fetch(q),
    )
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

/// Exact lookup first, then a search whose results are scored.
///
/// The exact endpoint is keyed by artist, title, album *and* length, so a hit
/// there is the right recording and no search can improve on it — unless the
/// record is written in a script the listener does not read, which is the only
/// reason to spend a second request.
///
/// That second request is filtered hard: it may only *replace* a known-good
/// record with a romanised one. A free-text search for an Indian film song
/// returns the same song in every language it was dubbed into, so accepting any
/// higher-scoring result there would trade Tamil lyrics for Telugu ones — worse
/// than doing nothing.
fn fetch(q: &Query) -> Option<String> {
    let exact = net::get(&exact_url(q), 4000)
        .map(|body| candidates(&body))
        .unwrap_or_default();
    // Cheap path: the exact record answers the question on its own, so the
    // search is never requested.
    if let Some(text) = pick(&exact, q) {
        if acceptable(&text, q.script) {
            return Some(text);
        }
    }
    choose(&exact, &search(q), q)
}

/// The decision, separated from the requests that feed it, so the diagnostic can
/// narrate the same logic the app uses instead of a near-copy of it.
fn choose(exact: &[Candidate], found: &[Candidate], q: &Query) -> Option<String> {
    let exact_text = pick(exact, q);
    match exact_text {
        Some(text) if acceptable(&text, q.script) => Some(text),
        Some(text) => {
            // Keep the known-good record unless the search turns up one that
            // satisfies the preference. Anything else is a different language's
            // version of the same song.
            let usable: Vec<Candidate> = found
                .iter()
                .filter(|c| c.text().is_some_and(|t| acceptable(t, q.script)))
                .cloned()
                .collect();
            pick(&usable, q).or(Some(text))
        }
        None => pick(found, q),
    }
}

fn search(q: &Query) -> Vec<Candidate> {
    net::get(&search_url(q), 4000)
        .map(|body| candidates(&body))
        .unwrap_or_default()
}

/// Diagnostic entry point for `--lyrics`: one lookup, narrating each step so a
/// network failure is visible instead of looking like "this song has none", and
/// showing which candidate won and in what script.
pub fn probe(q: &Query) -> Option<Lyrics> {
    let path = cache_path(&q.artist, &q.title, q.duration_ms, q.script);
    println!("[lyrics] cache {}", path.display());
    if let Ok(text) = std::fs::read_to_string(&path) {
        println!("[lyrics] cache hit ({} bytes)", text.len());
        return parse(&text);
    }

    let exact = net::get(&exact_url(q), 4000)
        .map(|body| candidates(&body))
        .unwrap_or_default();
    println!("[lyrics] exact: {} candidate(s)", exact.len());
    for c in &exact {
        println!(
            "[lyrics]   {:?} — {:?} {:.0}s latin={:.2} synced={} score={:.1}",
            c.track,
            c.artist,
            c.duration_ms / 1000.0,
            latin_ratio(c.text().unwrap_or("")),
            c.synced.is_some(),
            score(c, q)
        );
    }

    let found = search(q);
    println!("[lyrics] search: {} candidate(s)", found.len());
    for c in &found {
        println!(
            "[lyrics]   {:?} — {:?} {:.0}s latin={:.2} synced={} score={:.1}",
            c.track,
            c.artist,
            c.duration_ms / 1000.0,
            latin_ratio(c.text().unwrap_or("")),
            c.synced.is_some(),
            score(c, q)
        );
    }

    let text = choose(&exact, &found, q);
    println!(
        "[lyrics] chosen: {:?}",
        text.as_deref()
            .map(|t| t.chars().take(48).collect::<String>())
    );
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
/// Kept as the one-record accessor the tests read through.
#[cfg(test)]
pub fn text_from_json(json: &str) -> Option<String> {
    candidates(json)
        .into_iter()
        .find_map(|c| c.text().map(str::to_string))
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

/// One file per (artist, title, length, script). The length is in the key on
/// purpose: the same song has album cuts, live takes and remasters that differ
/// by seconds, and their timings must not be mixed. The script is in the key
/// too, so a cached Tamil-script file cannot satisfy a request for romanised
/// lyrics — the cache is authoritative, so it has to answer the question that
/// was asked.
pub fn cache_path(artist: &str, title: &str, duration_ms: f64, script: Script) -> PathBuf {
    let mut hasher = DefaultHasher::new();
    let seconds = (duration_ms.max(0.0) / 1000.0).round() as i64;
    format!(
        "{}|{}|{seconds}|{}",
        artist.trim().to_lowercase(),
        title.trim().to_lowercase(),
        script.key()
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
        assert_eq!(
            json_string_field(body, "trackName").as_deref(),
            Some("A \"B\"")
        );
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
        let a = cache_path("Sushin Shyam", "Rathinamo", 189_000.0, Script::Latin);
        let b = cache_path("sushin shyam ", "RATHINAMO", 189_000.0, Script::Latin);
        assert_eq!(a, b, "case and padding must not split the cache");
        let live = cache_path("Sushin Shyam", "Rathinamo", 240_000.0, Script::Latin);
        assert_ne!(a, live, "a different length is a different recording");
        let native = cache_path("Sushin Shyam", "Rathinamo", 189_000.0, Script::Native);
        assert_ne!(
            a, native,
            "a different script is a different answer to fetch"
        );

        let name = a.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.ends_with(".lrc"));
        assert!(
            name.starts_with("sushin-shyam-rathinamo-"),
            "readable prefix, got {name}"
        );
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

    fn q(script: Script) -> Query {
        Query {
            tag: "t".into(),
            artist: "Anirudh Ravichander".into(),
            title: "Nee Enna".into(),
            album: "Album".into(),
            duration_ms: 194_000.0,
            script,
        }
    }

    /// A brace inside a lyric must not end the record early — the payload *is*
    /// the lyrics, so this is not a theoretical parser nicety.
    #[test]
    fn objects_are_split_without_being_confused_by_braces_in_lyrics() {
        let json =
            r#"[{"trackName":"A","syncedLyrics":"[00:01.00]a {brace} here"},{"trackName":"B"}]"#;
        let objs = json_objects(json);
        assert_eq!(objs.len(), 2, "got {objs:?}");
        assert!(
            objs[0].contains("brace"),
            "the lyric must stay inside its object"
        );

        // A single object (what /api/get answers) parses the same way.
        let one = r#"{"trackName":"A","syncedLyrics":"x"}"#;
        assert_eq!(json_objects(one).len(), 1);
    }

    #[test]
    fn latin_script_is_detected_from_letters_only() {
        assert!(is_latin("Nee enna solla"));
        assert!(is_latin("[00:12.34]Nee enna"));
        assert!(!is_latin("[00:12.34]நீ என்ன"));
        assert!(!is_latin("あなたの名前"));
        // Punctuation and digits alone say nothing either way.
        assert!(!is_latin("[00:01.00] "));
        // Mixed is not Latin: this is what LRCLIB actually serves for a Tamil
        // song, and treating it as romanised is how a mixed upload beat a clean
        // native one for no reason.
        assert!(!is_latin("Hey என்க கோலி soda'வே"));
        assert!(latin_ratio("Hey என்க கோலி soda'வே") < 0.85);
    }

    /// The property that makes the script preference safe to ship. LRCLIB
    /// returns every language a film song was dubbed into, so a search result
    /// may only *replace* a known-good record with a romanised one — never with
    /// a different language's version of the same tune.
    #[test]
    fn a_search_result_never_downgrades_the_record_it_replaced() {
        let cand = |text: &str| Candidate {
            track: "Rowdy Baby".into(),
            artist: "Dhanush".into(),
            album: String::new(),
            duration_ms: 281_000.0,
            synced: Some(text.to_string()),
            plain: None,
        };
        let tamil = cand("[00:33.00]என் கோலி சோடாவே");
        let telugu = cand("[00:33.00]నా కోలి సోడా");
        let roman = cand("[00:33.00]En koli sodavae");
        // A query for the song these candidates are, not the fixture above.
        let rq = Query {
            tag: "t".into(),
            artist: "Dhanush".into(),
            title: "Rowdy Baby".into(),
            album: String::new(),
            duration_ms: 281_000.0,
            script: Script::Latin,
        };

        // Only a dub turned up: keep what we already had.
        let got = choose(
            std::slice::from_ref(&tamil),
            std::slice::from_ref(&telugu),
            &rq,
        )
        .expect("a pick");
        assert!(
            got.contains("என்"),
            "must not trade Tamil for Telugu, got {got:?}"
        );

        // A romanised version is exactly what the preference asked for.
        let got = choose(std::slice::from_ref(&tamil), &[roman], &rq).expect("a pick");
        assert!(
            got.contains("En koli"),
            "expected the romanised version, got {got:?}"
        );

        // With no exact record at all, the search is the only evidence there is.
        let got = choose(&[], &[telugu], &rq).expect("a pick");
        assert!(got.contains("నా"), "a search-only match is still a match");
    }

    #[test]
    fn candidates_are_parsed_with_their_metadata() {
        let json = r#"[
            {"trackName":"Nee Enna","artistName":"Anirudh","duration":194.0,
             "syncedLyrics":"[00:01.00]one","plainLyrics":null},
            {"trackName":"Other","artistName":"Someone","duration":240.0,
             "syncedLyrics":null,"plainLyrics":null}
        ]"#;
        let c = candidates(json);
        assert_eq!(
            c.len(),
            1,
            "a record with no lyrics is a miss, not a candidate"
        );
        assert_eq!(c[0].track, "Nee Enna");
        assert_eq!(c[0].duration_ms, 194_000.0);
        assert!(c[0].synced.is_some());
    }

    /// The bug this scoring exists for: the same recording uploaded twice, once
    /// in Tamil script and once romanised. The first one in the response used to
    /// win, which is how a Tamil song arrived as Tamil script on an English UI.
    #[test]
    fn romanised_lyrics_win_over_the_original_script() {
        let tamil = Candidate {
            track: "Nee Enna".into(),
            artist: "Anirudh Ravichander".into(),
            album: String::new(),
            duration_ms: 194_000.0,
            synced: Some("[00:12.00]நீ என்ன சொல்ல".into()),
            plain: None,
        };
        let roman = Candidate {
            track: "Nee Enna".into(),
            artist: "Anirudh Ravichander".into(),
            album: String::new(),
            duration_ms: 194_000.0,
            synced: Some("[00:12.00]Nee enna solla".into()),
            plain: None,
        };
        // Same evidence, so only the script can separate them.
        let picked = pick(&[tamil.clone(), roman.clone()], &q(Script::Latin)).expect("a pick");
        assert!(
            picked.contains("Nee enna"),
            "expected romanised, got {picked:?}"
        );

        // With the preference off, the first candidate stands.
        let native = pick(&[tamil.clone(), roman.clone()], &q(Script::Any)).expect("a pick");
        assert!(
            native.contains("நீ"),
            "native preference must not reorder, got {native:?}"
        );

        // The preference is a tie-break, not a filter: if only the original
        // script exists, it is still better than no lyrics at all.
        let only = pick(&[tamil], &q(Script::Latin)).expect("a pick");
        assert!(only.contains("நீ"));
    }

    /// A timed version beats an untimed translation, because the island's lyric
    /// band needs positions to move.
    #[test]
    fn timings_outrank_the_script_preference() {
        let timed_native = Candidate {
            track: "Nee Enna".into(),
            artist: "Anirudh Ravichander".into(),
            album: String::new(),
            duration_ms: 194_000.0,
            synced: Some("[00:12.00]நீ என்ன".into()),
            plain: None,
        };
        let untimed_latin = Candidate {
            track: "Nee Enna".into(),
            artist: "Anirudh Ravichander".into(),
            album: String::new(),
            duration_ms: 194_000.0,
            synced: None,
            plain: Some("Nee enna solla".into()),
        };
        let picked = pick(&[timed_native, untimed_latin], &q(Script::Latin)).expect("a pick");
        assert!(
            picked.starts_with("[00:12.00]"),
            "timings must win, got {picked:?}"
        );
    }

    /// Duration is the strongest evidence about *which recording* this is: a
    /// live take three minutes longer is not the track that is playing.
    #[test]
    fn a_wrong_length_loses_to_the_right_one() {
        let right = Candidate {
            track: "Nee Enna".into(),
            artist: "Anirudh Ravichander".into(),
            album: String::new(),
            duration_ms: 194_000.0,
            synced: Some("[00:01.00]right".into()),
            plain: None,
        };
        let live = Candidate {
            track: "Nee Enna (Live)".into(),
            artist: "Anirudh Ravichander".into(),
            album: String::new(),
            duration_ms: 380_000.0,
            synced: Some("[00:01.00]live".into()),
            plain: None,
        };
        // Listed first, so only scoring can reject it.
        let picked = pick(&[live, right], &q(Script::Latin)).expect("a pick");
        assert!(
            picked.contains("right"),
            "the album cut should win, got {picked:?}"
        );
    }

    /// The album is what tells a Tamil upload from a Telugu one: same song,
    /// same length, same singer, different language. Nothing else in the record
    /// distinguishes them.
    #[test]
    fn the_album_separates_language_versions_of_the_same_song() {
        let cand = |album: &str, text: &str| Candidate {
            track: "Rowdy Baby".into(),
            artist: "Dhanush".into(),
            album: album.into(),
            duration_ms: 281_000.0,
            synced: Some(text.to_string()),
            plain: None,
        };
        let tamil = cand(
            r#"Rowdy Baby (From "Maari 2 [Tamil]")"#,
            "[00:33.00]என் கோலி",
        );
        let telugu = cand(r#"Rowdy Baby (From "Maari 2 [Telugu]")"#, "[00:33.00]నా కోలి");
        let q = Query {
            tag: "t".into(),
            artist: "Dhanush".into(),
            title: "Rowdy Baby".into(),
            album: "Maari 2 (Tamil)".into(),
            duration_ms: 281_000.0,
            script: Script::Native,
        };
        // The dub is listed first, so only the album can reject it.
        let got = pick(&[telugu, tamil], &q).expect("a pick");
        assert!(
            got.contains("என்"),
            "the album should choose the Tamil upload, got {got:?}"
        );
    }

    /// A single unrelated record must not be shown just because it exists.
    #[test]
    fn an_unrelated_record_is_rejected_rather_than_shown() {
        let wrong = Candidate {
            track: "Something Else Entirely".into(),
            artist: "Another Band".into(),
            album: String::new(),
            duration_ms: 60_000.0,
            synced: Some("[00:01.00]nope".into()),
            plain: None,
        };
        assert_eq!(
            pick(&[wrong], &q(Script::Latin)),
            None,
            "wrong song, wrong length, no title match"
        );
    }
}
