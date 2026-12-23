//! Lyrics for whatever SMTC says is playing: an LRCLIB lookup, a disk cache so
//! a track is fetched once, and a worker thread so the lookup never blocks a
//! frame.
//!
//! The split matters: parsing lives in island_core::lrc and is already tested
//! there; this module owns transport, matching and the cache, and the app owns
//! which line is current.

use crate::net;
use island_core::lrc::{Lyrics, TimingQuality};
use island_core::lyricsfile;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::{Duration, Instant};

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
/// result that arrived after the track changed; `generation` does the same for
/// two requests of the *same* track (a refresh) so an older reply cannot
/// replace a newer one.
#[derive(Clone, Debug)]
pub struct Query {
    pub tag: String,
    pub artist: String,
    pub title: String,
    pub album: String,
    pub duration_ms: f64,
    pub script: Script,
    /// Bypass the disk cache. User corrections are still honoured: they are a
    /// deliberate answer, not a cache entry.
    pub refresh: bool,
    pub generation: u64,
}

/// What a lookup concluded. Only `Found` may be cached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Found,
    /// The provider answered and has nothing for this track.
    Unavailable,
    /// The provider could not be asked, or failed. Nothing may be concluded
    /// about the track, and nothing may be cached.
    Failed,
}

impl Outcome {
    /// Only a real answer with lyrics may be written to disk. In particular a
    /// timeout must never be remembered as "this song has none".
    pub fn cacheable(self) -> bool {
        self == Outcome::Found
    }
}

pub struct Fetched {
    pub tag: String,
    pub generation: u64,
    pub lyrics: Option<Lyrics>,
    pub outcome: Outcome,
}

/// May this reply be shown? It must belong to the track that is still current
/// *and* to the newest request made for it. Without the generation check a slow
/// refresh of track A could land after a fast one and replace newer lyrics.
pub fn is_current(fetched: &Fetched, pending_tag: &str, generation: u64) -> bool {
    fetched.tag == pending_tag && fetched.generation == generation
}

/// One record from LRCLIB, with enough context to judge whether it is the
/// recording the user is actually hearing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Candidate {
    /// LRCLIB record id, for diagnostics and for picking one record by hand.
    pub id: Option<u64>,
    pub track: String,
    pub artist: String,
    pub album: String,
    /// Length in ms; `0` when the record does not say.
    pub duration_ms: f64,
    pub synced: Option<String>,
    pub plain: Option<String>,
    /// The provider's word-timing document, when it has one.
    pub lyricsfile: Option<String>,
    /// The provider's own claim about word timing. The document decides: a
    /// `true` here with no usable words is still line-level.
    pub has_word_sync: bool,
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

    /// Genuine word timing: the document must actually parse into words.
    pub fn word_lines(&self) -> Option<lyricsfile::LyricsFile> {
        let file = lyricsfile::parse_lyricsfile(self.lyricsfile.as_deref()?)?;
        file.has_words().then_some(file)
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

/// Body caps per endpoint: `/api/get` is one record, `/api/search` an array.
const EXACT_BODY_LIMIT: usize = net::MAX_BODY;
const SEARCH_BODY_LIMIT: usize = net::SEARCH_MAX_BODY;
/// One LRCLIB request's budget. The worker is retried separately.
const REQUEST_TIMEOUT_MS: i32 = 4000;
/// One lookup's total budget, shared by every tier and retry: exact, the
/// album-less retry and all search variants. Without a shared deadline each
/// request could spend the full per-request timeout and a four-tier search
/// could hold the worker for tens of seconds while the listener is already on
/// the next track.
const LOOKUP_DEADLINE_MS: u64 = 9_000;
/// LRCLIB validates `duration` to 1..=3600 seconds. A longer track is not a
/// validation error to send: the parameter is simply omitted.
const MAX_API_DURATION_MS: f64 = 3_600_000.0;
/// One lookup is tried this many times when the failure was transient.
const LOOKUP_ATTEMPTS: u32 = 2;
/// Backoff before the retry. Bounded: a queued track must not wait behind a
/// long ladder.
const RETRY_BACKOFF_MS: u64 = 750;
/// How many tracks the in-memory lyric cache keeps. Small on purpose: it is
/// there to make an immediate A -> B -> A skip free, not to be a second disk
/// cache.
pub const MEMORY_CACHE_TRACKS: usize = 32;

/// The wall-clock budget of one lookup, checked before every tier and every
/// attempt and handed to the blocking reads through the `obsolete` closure.
#[derive(Clone, Copy, Debug)]
struct Deadline {
    end: Instant,
}

impl Deadline {
    fn in_ms(ms: u64) -> Self {
        Deadline {
            end: Instant::now() + Duration::from_millis(ms),
        }
    }

    /// Time left, or `None` once the budget is spent.
    fn remaining(&self) -> Option<Duration> {
        let now = Instant::now();
        (now < self.end).then(|| self.end - now)
    }

    fn expired(&self) -> bool {
        self.remaining().is_none()
    }

    /// The timeout for one request: the smaller of what is left and the
    /// per-request cap. `None` when there is no usable time left.
    fn timeout_ms(&self, cap: i32) -> Option<i32> {
        let ms = self.remaining()?.as_millis().min(cap.max(0) as u128) as i32;
        (ms > 0).then_some(ms)
    }
}

/// Lowercase alphanumerics only, so `"Nee Enna?"` and `"nee enna"` compare equal.
/// Accented Latin letters fold to their base letter so an NFC "Café" and an
/// NFD "Cafe\u{301}" from different providers compare equal.
fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .map(fold_accent)
        .collect()
}

/// Fold the accented Latin letters SMTC and LRCLIB spell differently. Nothing
/// outside Latin is touched, so Tamil, Devanagari and CJK keep their identity.
fn fold_accent(c: char) -> char {
    match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => 'a',
        'ç' => 'c',
        'è' | 'é' | 'ê' | 'ë' => 'e',
        'ì' | 'í' | 'î' | 'ï' => 'i',
        'ñ' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' => 'o',
        'ù' | 'ú' | 'û' | 'ü' => 'u',
        'ý' | 'ÿ' => 'y',
        other => other,
    }
}

/// Identity of a track in the in-memory lyric cache. Normalized text, the
/// length rounded to seconds (the same recording is reported with a few ms of
/// drift between players) and the script preference, which changes which
/// document is wanted.
pub fn memory_key(
    artist: &str,
    title: &str,
    duration_ms: f64,
    album: &str,
    script: Script,
) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        norm(artist),
        norm(title),
        (duration_ms.max(0.0) / 1000.0).round() as i64,
        norm(album),
        script.key()
    )
}

/// A small in-memory LRU of loaded lyric documents.
///
/// The disk cache already answers a repeated track, but it is still a file
/// read and a parse on the UI thread's poll. Spotify -> YouTube -> Spotify
/// within a few seconds should restore the words instantly, with no disk or
/// network at all. Capacity is bounded so a long session cannot grow it.
#[derive(Debug)]
pub struct MemoryCache {
    /// Most recently used first.
    entries: Vec<(String, Lyrics)>,
    capacity: usize,
}

impl MemoryCache {
    pub fn new(capacity: usize) -> Self {
        MemoryCache {
            entries: Vec::new(),
            capacity: capacity.max(1),
        }
    }

    /// The document for `key`, moved to the front when found.
    pub fn get(&mut self, key: &str) -> Option<Lyrics> {
        let index = self.entries.iter().position(|(k, _)| k == key)?;
        let entry = self.entries.remove(index);
        let lyrics = entry.1.clone();
        self.entries.insert(0, entry);
        Some(lyrics)
    }

    /// Remember `lyrics` for `key`, replacing an older copy of it.
    pub fn put(&mut self, key: String, lyrics: Lyrics) {
        self.entries.retain(|(k, _)| *k != key);
        self.entries.insert(0, (key, lyrics));
        self.entries.truncate(self.capacity);
    }
}

impl Default for MemoryCache {
    fn default() -> Self {
        MemoryCache::new(MEMORY_CACHE_TRACKS)
    }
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

/// First boolean value for 'key'.
pub fn json_bool_field(json: &str, key: &str) -> Option<bool> {
    let needle = format!("\"{key}\"");
    let at = json.find(&needle)?;
    let rest = json[at + needle.len()..].trim_start().strip_prefix(':')?;
    let rest = rest.trim_start();
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

/// Parse a response into candidates, dropping records that carry no lyrics at
/// all — an instrumental is not a match to be scored, it is a miss.
pub fn candidates(json: &str) -> Vec<Candidate> {
    json_objects(json)
        .into_iter()
        .filter_map(|obj| {
            let c = Candidate {
                id: json_number_field(obj, "id").map(|n| n.max(0.0) as u64),
                track: json_string_field(obj, "trackName").unwrap_or_default(),
                artist: json_string_field(obj, "artistName").unwrap_or_default(),
                album: json_string_field(obj, "albumName").unwrap_or_default(),
                duration_ms: json_number_field(obj, "duration")
                    .map(|s| s * 1000.0)
                    .unwrap_or(0.0),
                synced: json_string_field(obj, "syncedLyrics").filter(|s| !s.trim().is_empty()),
                plain: json_string_field(obj, "plainLyrics").filter(|s| !s.trim().is_empty()),
                lyricsfile: json_string_field(obj, "lyricsfile").filter(|s| !s.trim().is_empty()),
                has_word_sync: json_bool_field(obj, "hasWordSync").unwrap_or(false),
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
/// Markers of a *different recording* of the same song. They matter because a
/// 193 s radio edit and a 220 s album cut share a title, an artist and often an
/// album; their lyric timings do not.
const VARIANT_TAGS: [&str; 13] = [
    "live",
    "cover",
    "remix",
    "acoustic",
    "instrumental",
    "karaoke",
    "demo",
    "sped up",
    "nightcore",
    "8d audio",
    "tribute",
    "orchestral",
    "reverb",
];

/// Split a title at its last dash separator: the tail is a provider
/// annotation ("Remastered 2011", "Live"), not part of the name. Hyphen, en
/// dash and em dash all occur in real metadata.
fn dash_split(title: &str) -> Option<(&str, &str)> {
    let mut found: Option<(usize, usize)> = None;
    for sep in [" - ", " – ", " — "] {
        if let Some(i) = title.rfind(sep) {
            if found.is_none_or(|(j, _)| i > j) {
                found = Some((i, sep.len()));
            }
        }
    }
    found.map(|(i, len)| (&title[..i], &title[i + len..]))
}

/// The title with parenthetical and dashed decoration removed, as text. Used
/// for identity checks and for the loosest search variant.
fn title_core_text(title: &str) -> String {
    let mut out = String::new();
    let mut depth = 0u32;
    for ch in title.chars() {
        match ch {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    let base = dash_split(&out).map(|(head, _)| head).unwrap_or(&out);
    base.trim()
        .trim_end_matches(['-', '–', '—'])
        .trim()
        .to_string()
}

/// The normalized title without decoration, for identity comparisons.
fn title_core(title: &str) -> String {
    norm(&title_core_text(title))
}

/// The bracketed and dashed tails of a title: `(Cover)`, `[Live]`, `- Remix`.
fn title_segments(title: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0u32;
    for ch in title.chars() {
        match ch {
            '(' | '[' => {
                depth += 1;
                cur.clear();
            }
            ')' | ']' => {
                if depth > 0 {
                    out.push(cur.clone());
                    cur.clear();
                    depth -= 1;
                }
            }
            _ if depth > 0 => cur.push(ch),
            _ => {}
        }
    }
    if let Some((_, suffix)) = dash_split(title) {
        out.push(suffix.to_string());
    }
    out
}

fn variants(title: &str) -> Vec<&'static str> {
    let segments: Vec<String> = title_segments(title)
        .iter()
        .map(|s| s.to_lowercase())
        .collect();
    VARIANT_TAGS
        .iter()
        .copied()
        .filter(|tag| segments.iter().any(|s| s.contains(tag)))
        .collect()
}

/// Can this record possibly be the recording that is playing? A known length
/// more than 15 s away is a different cut, and showing its lyrics is worse than
/// showing none: every line would be early or late by a growing amount.
fn recording_compatible(c: &Candidate, q: &Query) -> bool {
    if q.duration_ms <= 0.0 || c.duration_ms <= 0.0 {
        return true;
    }
    (c.duration_ms - q.duration_ms).abs() <= 15_000.0
}

/// Title evidence. An exact match is full weight. A containment only counts
/// when the shared text is a significant part of the longer title: a candidate
/// that merely contains a fragment of the query ("Sera" for "Katchi Sera")
/// earns nothing, instead of riding the script bonus past the exact match.
fn title_overlap(qt: &str, ct: &str) -> f32 {
    if qt == ct {
        return 5.0;
    }
    let (short, long) = if qt.chars().count() <= ct.chars().count() {
        (qt, ct)
    } else {
        (ct, qt)
    };
    if !long.contains(short) {
        return 0.0;
    }
    let (s, l) = (short.chars().count(), long.chars().count());
    if s >= 3 && s * 2 >= l {
        2.5
    } else {
        0.0
    }
}

fn score(c: &Candidate, q: &Query) -> f32 {
    let mut identity = 0.0;

    // Length is the strongest single piece of evidence that this is the same
    // recording rather than a live take, a remaster or a cover.
    if q.duration_ms > 0.0 && c.duration_ms > 0.0 {
        let d = (c.duration_ms - q.duration_ms).abs() / 1000.0;
        identity += if d <= 2.0 {
            8.0
        } else if d <= 5.0 {
            4.0
        } else if d <= 10.0 {
            // A different edit, not a rounding difference: do not reward it.
            -2.0
        } else {
            // 10-15 s is still "compatible" (a remaster, a cold intro), but it
            // must lose to anything closer and never be chosen on timings.
            -8.0
        };
    }

    let (qt, qa) = (norm(&q.title), norm(&q.artist));
    let (ct, ca) = (norm(&c.track), norm(&artist_core(&c.artist)));
    let mut title_points = 0.0;
    if !qt.is_empty() && !ct.is_empty() {
        title_points = title_overlap(&qt, &ct);
        identity += title_points;
    }
    if !qa.is_empty() && !ca.is_empty() {
        identity += if ca == qa {
            4.0
        } else if ca.starts_with(&qa) || qa.starts_with(&ca) {
            3.0
        } else if ca.contains(&qa) || qa.contains(&ca) {
            1.5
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

    // A cover, live take or sped-up edit is a different recording even when
    // every text field matches. The title is where those words live.
    let qv = variants(&q.title);
    let cv = variants(&c.track);
    for tag in &cv {
        if !qv.contains(tag) {
            identity -= 6.0;
        }
    }
    for tag in &qv {
        if cv.contains(tag) {
            identity += 2.0;
        } else {
            identity -= 2.0;
        }
    }

    let mut s = identity;
    if c.synced.is_some() {
        s += SCORE_SYNCED;
    }
    if c.word_lines().is_some() {
        // Genuine word timing is a real improvement over a line-level file,
        // but only a tie-breaker: it cannot outvote a wrong recording.
        s += 1.0;
    }
    if q.script != Script::Any && identity > 0.0 {
        // The script preference is a tie-break between records that already
        // share a significant title token. Applying it to a fragment is how a
        // Latin-script near-miss used to outrank the exact record.
        if title_points > 0.0 || qt.is_empty() {
            if let Some(t) = c.text() {
                let ratio = latin_ratio(t);
                // Three bands, not two. "Romanised" and "original script" are
                // nudged apart; a mixed upload is left alone rather than being
                // classified by whichever side happens to have one more letter.
                let wants_latin = q.script == Script::Latin;
                // Full weight only when the query title is actually present in
                // the candidate title; a partial overlap gets a nudge.
                let bonus = if ct.contains(&qt) { 4.0 } else { 1.0 };
                if ratio >= LATIN_MIN {
                    s += if wants_latin { bonus } else { -bonus };
                } else if ratio <= NATIVE_MAX {
                    s += if wants_latin { -bonus } else { bonus };
                }
            }
        }
    }
    s
}

/// The artist without provider decoration ("• 20M plays", "feat. …").
fn artist_core(artist: &str) -> String {
    let mut s = artist.split('•').next().unwrap_or(artist);
    for marker in [" feat. ", " feat ", " featuring ", " ft. ", " ft "] {
        if let Some((head, _)) = s.split_once(marker) {
            s = head;
        }
    }
    s.trim().to_string()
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

/// The best candidate, or nothing.
///
/// Ties keep the earlier candidate on purpose: the exact endpoint is queried
/// first, so when a search result merely matches it the exact one wins.
///
/// A record whose known length is far from the track's is not a candidate at
/// all. LRCLIB is full of the same song at every length (a 25 s record carrying
/// three minutes of lyrics), and no text score can separate those: the length
/// is the only field that can.
pub fn pick<'a>(cands: &'a [Candidate], q: &Query) -> Option<&'a Candidate> {
    let mut best: Option<(f32, &Candidate)> = None;
    for c in cands
        .iter()
        .filter(|c| c.text().is_some() && recording_compatible(c, q))
    {
        let s = score(c, q);
        if best.is_none_or(|(bs, _)| s > bs) {
            best = Some((s, c));
        }
    }
    let (s, c) = best?;
    (s >= MIN_SCORE).then_some(c)
}

/// Skip superseded requests between blocking network operations.
///
/// `wake` is the UI window (as a raw handle value, 0 before one exists): when a
/// reply is ready the worker posts [`crate::WM_APP_LYRICS`] so the UI drains it
/// immediately instead of waiting up to one poll interval.
pub fn spawn_with_trace(
    trace: impl Fn(&str) + Send + 'static,
    current: std::sync::Arc<std::sync::atomic::AtomicU64>,
    wake: std::sync::Arc<std::sync::atomic::AtomicIsize>,
) -> (Sender<Query>, Receiver<Fetched>) {
    let (req_tx, req_rx) = channel::<Query>();
    let (res_tx, res_rx) = channel::<Fetched>();
    let _ = std::thread::Builder::new()
        .name("lyrics".into())
        .spawn(move || {
            while let Ok(first) = req_rx.recv() {
                // Latest wins: everything already queued behind this request
                // is obsolete (a newer track or a newer generation).
                let picked = Instant::now();
                let (q, dropped) = latest(&req_rx, first);
                trace(&format!(
                    "queue drained={} kept_gen={} queue_ms={}",
                    dropped,
                    q.generation,
                    picked.elapsed().as_millis()
                ));
                let started = Instant::now();
                let obsolete =
                    || current.load(std::sync::atomic::Ordering::Acquire) != q.generation;
                if obsolete() {
                    continue;
                }
                let result = lookup_with_retry(&q, &trace, &obsolete);
                if obsolete() {
                    continue;
                }
                trace(&format!(
                    "request tag={:?} gen={} total_ms={} outcome={:?} failure={}",
                    q.tag,
                    q.generation,
                    started.elapsed().as_millis(),
                    result.outcome,
                    result.failure.map(|k| k.label()).unwrap_or("none")
                ));
                let fetched = Fetched {
                    tag: q.tag,
                    generation: q.generation,
                    lyrics: result.lyrics,
                    outcome: result.outcome,
                };
                if res_tx.send(fetched).is_err() {
                    break;
                }
                // Wake the UI now: the poll timer may be up to 500 ms away, and
                // a finished lookup should reach the band on the next message.
                let hwnd = wake.load(std::sync::atomic::Ordering::Acquire);
                if hwnd != 0 {
                    unsafe {
                        windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                            hwnd as *mut std::ffi::c_void,
                            crate::WM_APP_LYRICS,
                            0,
                            0,
                        );
                    }
                }
            }
        });
    (req_tx, res_rx)
}

/// Latest wins: while a lookup is about to start, every request already queued
/// behind it is obsolete - the user is on a newer track or a newer generation.
/// Keeping only the newest turns a burst into one lookup instead of a backlog.
/// Returns the kept request and how many older ones were dropped.
fn latest(rx: &Receiver<Query>, first: Query) -> (Query, usize) {
    let mut kept = first;
    let mut dropped = 0;
    while let Ok(newer) = rx.try_recv() {
        kept = newer;
        dropped += 1;
    }
    (kept, dropped)
}

/// One lookup, retried with backoff only when the failure was transient.
/// An oversized body, a parse failure or a 404 would come back identical.
///
/// One deadline covers the whole lookup, retries included: each attempt is
/// handed the same budget, so a retry cannot double the time a skipped track
/// keeps the worker busy.
fn lookup_with_retry(q: &Query, trace: &impl Fn(&str), obsolete: &dyn Fn() -> bool) -> Lookup {
    let deadline = Deadline::in_ms(LOOKUP_DEADLINE_MS);
    let mut attempt = 1;
    loop {
        let result = lookup(q, &mut |line| trace(line), obsolete, deadline);
        if deadline.expired() || !retryable_lookup(&result, attempt, obsolete()) {
            return result;
        }
        let delay = RETRY_BACKOFF_MS * u64::from(attempt);
        trace(&format!(
            "retry attempt={attempt} delay_ms={delay} failure={}",
            result.failure.map(|k| k.label()).unwrap_or("unknown")
        ));
        // Sliced: a skip during the backoff returns at once instead of holding
        // the worker (and the next track) for the whole delay.
        if !net::sleep_cancellable(Duration::from_millis(delay), obsolete) {
            return result;
        }
        attempt += 1;
    }
}

/// What one lookup produced.
struct Lookup {
    lyrics: Option<Lyrics>,
    outcome: Outcome,
    failure: Option<net::FailureKind>,
}

/// Whether a finished attempt may be repeated: only a transient failure, only
/// while the request is still current, and never a rate limit (the server said
/// "later", not "again now"). A 404, a 400, a parse failure or an oversized
/// body would come back byte-for-byte identical, so they are not retried.
fn retryable_lookup(result: &Lookup, attempt: u32, obsolete: bool) -> bool {
    !obsolete
        && attempt < LOOKUP_ATTEMPTS
        && result.outcome == Outcome::Failed
        && result.failure != Some(net::FailureKind::RateLimited)
        && result.failure.is_none_or(|kind| kind.transient())
}

/// User corrections first, then the versioned cache, then the network.
///
/// A cache file only exists once a lookup succeeded, so a hit is authoritative
/// and a miss costs one request. Corrections are checked first and are never
/// versioned away: they are the user's answer, not a cache entry.
fn lookup(
    q: &Query,
    trace: &mut dyn FnMut(&str),
    obsolete: &dyn Fn() -> bool,
    deadline: Deadline,
) -> Lookup {
    if let Some(lyrics) = read_user(q) {
        trace("cache user-correction hit");
        return Lookup {
            lyrics: Some(lyrics),
            outcome: Outcome::Found,
            failure: None,
        };
    }
    let path = cache_path(&q.artist, &q.title, q.duration_ms, q.script);
    if !q.refresh {
        if let Some(lyrics) = read_cache(&path) {
            trace(&format!("cache hit path={}", path.display()));
            return Lookup {
                lyrics: Some(lyrics),
                outcome: Outcome::Found,
                failure: None,
            };
        }
    }
    let fetched = fetch_with(q, trace, obsolete, deadline);
    let lyrics = fetched.selection.as_ref().and_then(|s| {
        let mut lyrics = parse_payload(s.format, &s.text)?;
        // The stored quality is the authority: a word-timed document from a
        // different-duration recording is still only estimated for this one.
        lyrics.timing = s.quality;
        Some(lyrics)
    });
    // A record was chosen but its payload does not parse: that is a parse
    // failure, never a "found".
    let (outcome, failure) = if fetched.outcome == Outcome::Found && lyrics.is_none() {
        (Outcome::Failed, Some(net::FailureKind::Parse))
    } else {
        (fetched.outcome, fetched.failure)
    };
    // Only a real answer with lyrics is written. A failure is never cached,
    // and neither is a plain document (see Selection::cacheable).
    if !obsolete() && outcome.cacheable() {
        if let Some(selection) = fetched.selection.as_ref().filter(|s| s.cacheable()) {
            write_cache(&path, selection);
        }
    }
    Lookup {
        lyrics,
        outcome,
        failure,
    }
}

/// Read and parse a lyric document from disk, the one route both the cache and
/// the `--lyrics-file` sidecar take. Accepts LRC, plain text and a lyricsfile.
pub fn parse_file(path: &std::path::Path) -> Option<Lyrics> {
    let text = std::fs::read_to_string(path).ok()?;
    parse_any(&text)
}

/// The exact endpoint knows about duration and album, so it usually hits the
/// right recording.
///
/// Duration is in **seconds**, as the API documents and validates (1..=3600).
/// It used to be sent in milliseconds, which LRCLIB rejects as a validation
/// error, so every exact lookup failed before it began.
fn exact_url(q: &Query) -> String {
    exact_url_with(q, true)
}

/// The same question without `album_name`, for the 404 fallback: an album
/// spelled differently upstream must not hide the record.
fn exact_url_without_album(q: &Query) -> String {
    exact_url_with(q, false)
}

fn exact_url_with(q: &Query, album: bool) -> String {
    let mut url = format!(
        "https://lrclib.net/api/get?artist_name={}&track_name={}",
        enc(&q.artist),
        enc(&q.title)
    );
    // Both are optional in the API. Sending an empty album or a zero duration
    // turns a question into a validation error.
    if album && !q.album.trim().is_empty() {
        url.push_str(&format!("&album_name={}", enc(&q.album)));
    }
    // LRCLIB validates duration to 3600 s; a longer value is omitted rather
    // than sent as a guaranteed rejection.
    if q.duration_ms > 0.0 && q.duration_ms <= MAX_API_DURATION_MS {
        url.push_str(&format!("&duration={}", seconds(q.duration_ms)));
    }
    url
}

/// Only a 404 can mean "the album name was the problem": a timeout or a 5xx
/// says nothing about the album, and without an album there is nothing to drop.
fn should_retry_without_album(response: &net::Response, q: &Query) -> bool {
    matches!(response, net::Response::Error(404)) && !q.album.trim().is_empty()
}

/// Milliseconds as the seconds string LRCLIB expects, with millisecond
/// precision and no trailing zeros: 221000 → "221", 220007 → "220.007".
fn seconds(ms: f64) -> String {
    let mut s = format!("{:.3}", ms.max(0.0) / 1000.0);
    while s.ends_with('0') {
        s.pop();
    }
    if s.ends_with('.') {
        s.pop();
    }
    s
}

fn search_url(q: &Query) -> String {
    format!(
        "https://lrclib.net/api/search?q={}",
        enc(format!("{} {}", q.artist, q.title).trim())
    )
}

/// The structured search: LRCLIB can match the artist and track fields
/// separately, which is what to fall back to when free text ranks nothing.
fn search_structured_url(artist: &str, title: &str) -> String {
    format!(
        "https://lrclib.net/api/search?artist_name={}&track_name={}",
        enc(artist),
        enc(title)
    )
}

/// The lyric payload chosen for a record, in the form it is cached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PayloadFormat {
    /// LRCLIB's YAML word-timing document.
    LyricsFile,
    /// Standard LRC from `syncedLyrics`.
    Synced,
    /// `plainLyrics`: no positions at all.
    Plain,
}

impl PayloadFormat {
    fn key(self) -> &'static str {
        match self {
            PayloadFormat::LyricsFile => "lyricsfile",
            PayloadFormat::Synced => "synced",
            PayloadFormat::Plain => "plain",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "lyricsfile" => Some(PayloadFormat::LyricsFile),
            "synced" => Some(PayloadFormat::Synced),
            "plain" => Some(PayloadFormat::Plain),
            _ => None,
        }
    }
}

/// One record's lyrics, ready to cache.
#[derive(Clone, Debug)]
struct Selection {
    format: PayloadFormat,
    text: String,
    quality: TimingQuality,
    record_id: Option<u64>,
    record_duration_ms: f64,
}

impl Selection {
    /// Plain lyrics can never be shown in the lyric band (no positions), so
    /// they are not cached: doing so would lock the track out of a timed record
    /// that may be uploaded later. Nothing about a plain document is worth
    /// remembering across runs.
    fn cacheable(&self) -> bool {
        self.format != PayloadFormat::Plain
    }
}

/// The result of asking the network.
struct Fetch {
    selection: Option<Selection>,
    outcome: Outcome,
    failure: Option<net::FailureKind>,
}

/// Exact lookup first, then a search whose results are scored.
///
/// The exact endpoint is keyed by artist, title, album *and* length, so a hit
/// there is usually the right recording. It is not always: LRCLIB accepts a
/// couple of seconds of slack and has been seen returning a 194 s record for a
/// 196 s query while the 196 s record exists. So the exact hit is only trusted
/// when it is also a close fit; otherwise the search is asked as well.
///
/// The search is filtered hard: it may only *replace* a known-good record with
/// one that both satisfies the listener's script preference and scores better.
/// A free-text search for an Indian film song returns the same song in every
/// language it was dubbed into, so accepting any higher-scoring result there
/// would trade Tamil lyrics for Telugu ones - worse than doing nothing.
fn fetch_with(
    q: &Query,
    trace: &mut dyn FnMut(&str),
    obsolete: &dyn Fn() -> bool,
    deadline: Deadline,
) -> Fetch {
    // One cancellation test for every request: the track moving on and the
    // shared deadline running out both stop the lookup before the next tier.
    let stop = || obsolete() || deadline.expired();
    let timed_get = |url: &str, limit| {
        let timeout = deadline.timeout_ms(REQUEST_TIMEOUT_MS)?;
        let started = Instant::now();
        let response = net::get_limited(url, timeout, limit, &stop);
        Some((response, started.elapsed().as_millis()))
    };
    // Every URL actually asked, so the exact request, its album-less retry and
    // the search variants can never send the same question twice.
    let mut sent: Vec<String> = Vec::new();

    let exact_request = exact_url(q);
    sent.push(exact_request.clone());
    let mut exact: Vec<Candidate> = Vec::new();
    let mut exact_responses: Vec<net::Response> = Vec::new();
    match timed_get(&exact_request, EXACT_BODY_LIMIT) {
        Some((exact_response, exact_ms)) => {
            trace(&format!(
                "exact {} {}",
                exact_request,
                exact_response.label()
            ));
            trace_http(trace, "exact", &exact_request, &exact_response, exact_ms);
            exact = candidates_of(&exact_response);
            exact_responses.push(exact_response);
        }
        // No time left before the first request: report a timeout so the
        // outcome is a failure, never "this song has no lyrics".
        None => exact_responses.push(net::Response::Timeout),
    }

    // A 404 with an album in the query may simply mean the album is spelled
    // differently upstream. Ask the same artist/title/length question once
    // more without it - a general fallback, not a track rule. This is the
    // only retry a non-transient status gets.
    if !stop()
        && exact_responses
            .first()
            .is_some_and(|r| should_retry_without_album(r, q))
    {
        let retry_request = exact_url_without_album(q);
        sent.push(retry_request.clone());
        match timed_get(&retry_request, EXACT_BODY_LIMIT) {
            Some((retry_response, retry_ms)) => {
                trace(&format!(
                    "exact retry {} {}",
                    retry_request,
                    retry_response.label()
                ));
                trace_http(
                    trace,
                    "exact-retry",
                    &retry_request,
                    &retry_response,
                    retry_ms,
                );
                exact.extend(candidates_of(&retry_response));
                exact_responses.push(retry_response);
            }
            None => exact_responses.push(net::Response::Timeout),
        }
    }

    trace(&format!("exact: {} candidate(s)", exact.len()));
    for c in &exact {
        trace(&describe(c, q));
        trace_verdict(trace, c, q);
    }

    let exact_pick = pick(&exact, q);
    if let Some(c) = exact_pick {
        let close = q.duration_ms <= 0.0
            || c.duration_ms <= 0.0
            || (c.duration_ms - q.duration_ms).abs() <= 2_000.0;
        if close && c.synced.is_some() && acceptable(c.text().unwrap_or(""), q.script) {
            let selection = select(c, q);
            trace_chosen(trace, selection.as_ref());
            return Fetch {
                selection,
                outcome: Outcome::Found,
                failure: None,
            };
        }
    }

    let mut found: Vec<Candidate> = Vec::new();
    let mut search_responses: Vec<net::Response> = Vec::new();
    for (tier, request) in search_tiers(q) {
        if stop()
            || exact_responses
                .iter()
                .chain(&search_responses)
                .any(|r| matches!(r, net::Response::Error(429)))
        {
            break;
        }
        if sent.contains(&request) {
            trace(&format!("search skip duplicate tier={tier} url={request}"));
            continue;
        }
        sent.push(request.clone());
        let Some((response, ms)) = timed_get(&request, SEARCH_BODY_LIMIT) else {
            // The shared budget ran out mid-tier: a failure, not a miss.
            search_responses.push(net::Response::Timeout);
            break;
        };
        trace(&format!("search {} {}", request, response.label()));
        trace_http(trace, tier, &request, &response, ms);
        let cands = candidates_of(&response);
        trace(&format!("search: {} candidate(s)", cands.len()));
        let mut usable = 0usize;
        for c in &cands {
            trace(&describe(c, q));
            trace_verdict(trace, c, q);
            if reject_reason(c, q).is_none() {
                usable += 1;
            }
        }
        search_responses.push(response);
        found.extend(cands.into_iter().filter(|c| reject_reason(c, q).is_none()));
        // A tier that produced nothing usable is what the next, looser tier is
        // for. Once one lands, further variants would only add noise.
        if usable > 0
            || (exact_pick.is_some()
                && search_responses
                    .last()
                    .is_some_and(|r| r.kind().is_some_and(|k| k.transient())))
        {
            break;
        }
    }

    let mut responses: Vec<&net::Response> = exact_responses.iter().collect();
    responses.extend(search_responses.iter());
    let result = conclude(&exact, &found, q, &responses);
    trace(&format!(
        "outcome={:?} failure={}",
        result.outcome,
        result.failure.map(|k| k.label()).unwrap_or("none")
    ));
    trace_chosen(trace, result.selection.as_ref());
    result
}

fn candidates_of(response: &net::Response) -> Vec<Candidate> {
    response
        .body()
        .and_then(parse_candidates)
        .unwrap_or_default()
}

/// Parse a 2xx body. `None` is a parse failure: the body is not the JSON shape
/// the endpoint promises, so nothing may be concluded from it.
fn parse_candidates(body: &str) -> Option<Vec<Candidate>> {
    let text = body.trim();
    let shaped = if text.starts_with('[') {
        text.ends_with(']')
    } else if text.starts_with('{') {
        text.ends_with('}')
    } else {
        text == "null"
    };
    shaped.then(|| candidates(text))
}

/// The first reason any of the questions was not answered. `None` means every
/// response was a real answer (a 2xx that parses, or a 404) and there is simply
/// no record.
fn classify(responses: &[&net::Response]) -> Option<net::FailureKind> {
    let mut failure = None;
    for response in responses {
        let kind = match response {
            net::Response::Ok(body) => {
                if parse_candidates(body).is_some() {
                    continue;
                }
                net::FailureKind::Parse
            }
            net::Response::Error(404) => continue,
            other => other.kind().unwrap_or(net::FailureKind::Network),
        };
        failure.get_or_insert(kind);
    }
    failure
}

/// The final classification, pure so it can be tested without a network.
///
/// This is the rule that keeps a bad minute from becoming a bad memory: only a
/// provider answer with no match is `Unavailable`; anything that failed on the
/// way is `Failed`, which is never cached. A parse failure is a failure, never
/// a "found nothing".
fn conclude(
    exact: &[Candidate],
    found: &[Candidate],
    q: &Query,
    responses: &[&net::Response],
) -> Fetch {
    if let Some(c) = choose(exact, found, q) {
        let selection = select(&c, q);
        let failure = selection.is_none().then_some(net::FailureKind::Parse);
        return Fetch {
            outcome: if failure.is_some() {
                Outcome::Failed
            } else {
                Outcome::Found
            },
            selection,
            failure,
        };
    }
    let failure = classify(responses);
    Fetch {
        selection: None,
        outcome: if failure.is_some() {
            Outcome::Failed
        } else {
            Outcome::Unavailable
        },
        failure,
    }
}

/// The decision, separated from the requests that feed it, so the diagnostic
/// can narrate the same logic the app uses instead of a near-copy of it.
fn choose(exact: &[Candidate], found: &[Candidate], q: &Query) -> Option<Candidate> {
    let exact_pick = pick(exact, q);
    let found_pick = pick(found, q);
    match (exact_pick, found_pick) {
        (Some(e), Some(f)) => {
            // Mixed-script tracks can miss both script thresholds. Only
            // relax the preference for a close, matching timed upgrade.
            let original = latin_ratio(e.text().unwrap_or(""));
            let candidate = latin_ratio(f.text().unwrap_or(""));
            let timed_upgrade = e.synced.is_none()
                && f.synced.is_some()
                && !e.artist.is_empty()
                && norm(&e.artist) == norm(&f.artist)
                && norm(&e.track) == norm(&f.track)
                && e.duration_ms > 0.
                && (e.duration_ms - f.duration_ms).abs() <= 2000.
                && (q.duration_ms <= 0. || (q.duration_ms - f.duration_ms).abs() <= 2000.)
                && (NATIVE_MAX..LATIN_MIN).contains(&original)
                && (NATIVE_MAX..LATIN_MIN).contains(&candidate)
                && (original - candidate).abs() < 0.15
                && reject_reason(f, q).is_none();
            let replace = (e.synced.is_none() || f.synced.is_some())
                && (timed_upgrade || acceptable(f.text().unwrap_or(""), q.script))
                && score(f, q) > score(e, q);
            Some(if replace { f.clone() } else { e.clone() })
        }
        (Some(e), None) => Some(e.clone()),
        (None, Some(f)) => Some(f.clone()),
        (None, None) => None,
    }
}

/// The search tiers in order: free text (what LRCLIB ranks best), the
/// structured artist/title pair, then up to two normalized variants that strip
/// provider decoration. Bounded to four requests.
fn search_tiers(q: &Query) -> Vec<(&'static str, String)> {
    let mut tiers: Vec<(&'static str, String)> = vec![("free", search_url(q))];
    push_tier(
        &mut tiers,
        "structured",
        search_structured_url(&q.artist, &q.title),
    );
    let artist = artist_core(&q.artist);
    let title = title_core_text(&q.title);
    if artist != q.artist {
        push_tier(
            &mut tiers,
            "artist-core",
            search_structured_url(&artist, &q.title),
        );
    }
    if !title.is_empty() && norm(&title) != norm(&q.title) {
        push_tier(
            &mut tiers,
            "title-core",
            search_structured_url(&artist, &title),
        );
    }
    tiers
}

fn push_tier(tiers: &mut Vec<(&'static str, String)>, name: &'static str, url: String) {
    if tiers.len() < 4 && !tiers.iter().any(|(_, u)| *u == url) {
        tiers.push((name, url));
    }
}

/// Why a search record is not admissible for this query, or `None`. Duration,
/// variant tags and title identity are re-applied to every search tier, so a
/// looser variant search cannot admit a different recording.
fn reject_reason(c: &Candidate, q: &Query) -> Option<&'static str> {
    if c.text().is_none() {
        return Some("no-text");
    }
    if !recording_compatible(c, q) {
        return Some("duration");
    }
    let wanted = variants(&q.title);
    if variants(&c.track).iter().any(|tag| !wanted.contains(tag)) {
        return Some("variant");
    }
    // Identity is satisfied when either the full normalized title or the
    // undecorated core is a significant overlap. The two forms catch the two
    // shapes real metadata takes: "Artist - Song" (full title) and
    // "Song - Remastered 2011" (core).
    let significant = |a: &str, b: &str| title_overlap(a, b) > 0.0;
    if !significant(&norm(&q.title), &norm(&c.track))
        && !significant(&title_core(&q.title), &title_core(&c.track))
    {
        return Some("title");
    }
    None
}

/// What the record's timings are worth for this track.
///
/// The provider's `hasWordSync` claim is not trusted: only a lyricsfile that
/// parses into per-word entries counts as word timing. A record whose length
/// disagrees with the track may still be the same song, but its timings do not
/// belong to this recording, so they are labelled estimated.
fn quality_for(c: &Candidate, q: &Query) -> TimingQuality {
    let close = q.duration_ms <= 0.0
        || c.duration_ms <= 0.0
        || (c.duration_ms - q.duration_ms).abs() <= 5_000.0;
    if c.word_lines().is_some() {
        if close {
            TimingQuality::WordSync
        } else {
            TimingQuality::Estimated
        }
    } else if c.synced.is_some() {
        if close {
            TimingQuality::LineSync
        } else {
            TimingQuality::Estimated
        }
    } else {
        TimingQuality::Plain
    }
}

fn select(c: &Candidate, q: &Query) -> Option<Selection> {
    let quality = quality_for(c, q);
    let (format, text) =
        if let Some(raw) = c.lyricsfile.as_deref().filter(|_| c.word_lines().is_some()) {
            (PayloadFormat::LyricsFile, raw.to_string())
        } else if let Some(synced) = c.synced.as_deref() {
            (PayloadFormat::Synced, synced.to_string())
        } else {
            (PayloadFormat::Plain, c.plain.clone()?)
        };
    Some(Selection {
        format,
        text,
        quality,
        record_id: c.id,
        record_duration_ms: c.duration_ms,
    })
}

/// The first line of every cache file. Files without it are legacy entries:
/// kept on disk, but not trusted, because they may hold a wrong record or a
/// plain document that can never be shown.
const CACHE_VERSION: &str = "# island lyrics cache v2";

fn encode_cache(sel: &Selection) -> String {
    format!(
        "{CACHE_VERSION}\n# format: {}\n# quality: {}\n# record: id={} duration_ms={:.0}\n{}",
        sel.format.key(),
        sel.quality.label(),
        sel.record_id.map(|id| id.to_string()).unwrap_or_default(),
        sel.record_duration_ms,
        sel.text
    )
}

/// The body and labels of a versioned cache file. `None` for a legacy or
/// unreadable document; the file is left where it is.
fn decode_cache(raw: &str) -> Option<(PayloadFormat, TimingQuality, &str)> {
    let mut format = None;
    let mut quality = None;
    let mut offset = 0usize;
    let mut versioned = false;
    for line in raw.split_inclusive('\n') {
        let text = line.trim_end_matches(['\r', '\n']);
        if !versioned {
            if text.trim() != CACHE_VERSION {
                return None;
            }
            versioned = true;
        } else if let Some(value) = text.strip_prefix("# format: ") {
            format = PayloadFormat::parse(value.trim());
        } else if let Some(value) = text.strip_prefix("# quality: ") {
            quality = TimingQuality::parse(value.trim());
        } else if text.starts_with("# record: ") {
            // Informational only; the record id is for humans reading the file.
        } else {
            // Anything else - including a lyric line that happens to start
            // with '#' - is the body.
            break;
        }
        offset += line.len();
    }
    Some((format?, quality?, &raw[offset..]))
}

fn read_cache(path: &Path) -> Option<Lyrics> {
    let raw = std::fs::read_to_string(path).ok()?;
    let (format, quality, body) = decode_cache(&raw)?;
    // A plain document is a dead end in the band; treat it as a miss so a
    // timed record can be picked up later.
    if format == PayloadFormat::Plain {
        return None;
    }
    let mut lyrics = parse_payload(format, body)?;
    lyrics.timing = quality;
    Some(lyrics)
}

fn write_cache(path: &Path, sel: &Selection) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, encode_cache(sel).as_bytes());
}

/// Parse a payload in a known format.
fn parse_payload(format: PayloadFormat, text: &str) -> Option<Lyrics> {
    match format {
        PayloadFormat::LyricsFile => lyricsfile::parse_lyricsfile(text).map(|f| f.into_lyrics()),
        PayloadFormat::Synced => Lyrics::parse_lrc(text).or_else(|| {
            let plain = Lyrics::plain(text);
            (!plain.is_empty()).then_some(plain)
        }),
        PayloadFormat::Plain => {
            let plain = Lyrics::plain(text);
            (!plain.is_empty()).then_some(plain)
        }
    }
}

/// Parse without knowing the format: the cache body is tagged, but a file a
/// user hands us may be LRC, plain text or a lyricsfile.
fn parse_any(text: &str) -> Option<Lyrics> {
    if let Some(lyrics) = Lyrics::parse_lrc(text) {
        return Some(lyrics);
    }
    if let Some(file) = lyricsfile::parse_lyricsfile(text) {
        if file.has_words() {
            return Some(file.into_lyrics());
        }
    }
    let plain = Lyrics::plain(text);
    (!plain.is_empty()).then_some(plain)
}

/// One candidate as the diagnostic prints it: every field that can explain a
/// wrong choice, including whether it was rejected outright.
fn describe(c: &Candidate, q: &Query) -> String {
    let word_lines = c
        .word_lines()
        .map(|f| f.lines.iter().filter(|l| !l.words.is_empty()).count())
        .unwrap_or(0);
    format!(
        "cand id={} {:?} - {:?} album={:?} {:.1}s latin={:.2} synced={} hws={} wordlines={} score={:.1} compatible={}",
        c.id.map(|id| id.to_string()).unwrap_or_default(),
        c.track,
        c.artist,
        c.album,
        c.duration_ms / 1000.0,
        latin_ratio(c.text().unwrap_or("")),
        c.synced.is_some(),
        c.has_word_sync,
        word_lines,
        score(c, q),
        recording_compatible(c, q)
    )
}

fn candidate_id(c: &Candidate) -> String {
    c.id.map(|id| id.to_string()).unwrap_or_default()
}

/// Additive trace detail for one HTTP round: sanitized URL, status, bytes,
/// failure kind and how long it took. The older `exact ...` / `search ...`
/// lines are kept byte for byte.
fn trace_http(
    trace: &mut dyn FnMut(&str),
    what: &str,
    url: &str,
    response: &net::Response,
    ms: u128,
) {
    trace(&format!(
        "http what={} status={} bytes={} kind={} ms={} url={}",
        what,
        response
            .status()
            .map(|s| s.to_string())
            .unwrap_or_else(|| "-".into()),
        response.bytes(),
        response.kind().map(|k| k.label()).unwrap_or("none"),
        ms,
        sanitize_url(url)
    ));
}

fn trace_verdict(trace: &mut dyn FnMut(&str), c: &Candidate, q: &Query) {
    trace(&format!(
        "cand detail id={} score={:.1} reject={}",
        candidate_id(c),
        score(c, q),
        reject_reason(c, q).unwrap_or("accepted")
    ));
}

fn trace_chosen(trace: &mut dyn FnMut(&str), selection: Option<&Selection>) {
    if let Some(s) = selection {
        trace(&format!(
            "chosen id={} format={} quality={} record_duration_ms={:.0}",
            s.record_id.map(|id| id.to_string()).unwrap_or_default(),
            s.format.key(),
            s.quality.label(),
            s.record_duration_ms
        ));
    }
}

/// A URL with its parameter values elided: the trace keeps which question was
/// asked (endpoint and parameter names) without repeating every title.
fn sanitize_url(url: &str) -> String {
    let Some((base, query)) = url.split_once('?') else {
        return url.to_string();
    };
    let names: Vec<&str> = query
        .split('&')
        .filter_map(|pair| pair.split_once('=').map(|(name, _)| name))
        .collect();
    if names.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", names.join("&"))
    }
}

/// Diagnostic entry point for `--lyrics-for` / `--lyrics`: one lookup,
/// narrating each step so a network failure is visible instead of looking like
/// "this song has none", and showing which candidate won and why.
pub fn probe(q: &Query) -> Option<Lyrics> {
    let path = cache_path(&q.artist, &q.title, q.duration_ms, q.script);
    println!(
        "[lyrics] query {:?} - {:?} album={:?}",
        q.artist, q.title, q.album
    );
    println!(
        "[lyrics] duration {:.0}ms -> {}s",
        q.duration_ms,
        seconds(q.duration_ms)
    );
    println!("[lyrics] cache {}", path.display());
    println!(
        "[lyrics] offset {:+}ms",
        load_offset(&offset_key(&q.artist, &q.title, q.duration_ms))
    );

    if let Some(lyrics) = read_user(q) {
        println!(
            "[lyrics] user correction hit: lines={} timing={}",
            lyrics.lines.len(),
            lyrics.timing.label()
        );
        return Some(lyrics);
    }
    if q.refresh {
        println!("[lyrics] cache bypassed (refresh)");
    } else {
        match std::fs::read_to_string(&path) {
            Ok(raw) => match decode_cache(&raw) {
                Some((format, quality, body)) => {
                    println!(
                        "[lyrics] cache hit format={} quality={}",
                        format.key(),
                        quality.label()
                    );
                    let mut lyrics = parse_payload(format, body)?;
                    lyrics.timing = quality;
                    return Some(lyrics);
                }
                None => println!("[lyrics] cache legacy/unversioned (ignored, kept)"),
            },
            Err(_) => println!("[lyrics] cache miss"),
        }
    }

    let fetched = fetch_with(
        q,
        &mut |line| println!("[lyrics] {line}"),
        &|| false,
        Deadline::in_ms(LOOKUP_DEADLINE_MS),
    );
    match &fetched.selection {
        Some(sel) => {
            println!(
                "[lyrics] chosen id={} format={} quality={}",
                sel.record_id.map(|id| id.to_string()).unwrap_or_default(),
                sel.format.key(),
                sel.quality.label()
            );
            let lyrics = parse_payload(sel.format, &sel.text);
            if lyrics.is_some() {
                write_cache(&path, sel);
            }
            lyrics
        }
        None => {
            println!("[lyrics] none ({:?})", fetched.outcome);
            None
        }
    }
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
    cache_dir().join(file_name(artist, title, duration_ms, script))
}

/// Where a user-supplied correction lives. Same key as the cache, different
/// directory: corrections outlive every cache version.
pub fn user_path(artist: &str, title: &str, duration_ms: f64, script: Script) -> PathBuf {
    cache_dir()
        .join("user")
        .join(file_name(artist, title, duration_ms, script))
}

/// The hashed identity shared by the cache and the corrections directory.
fn file_name(artist: &str, title: &str, duration_ms: f64, script: Script) -> String {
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
    format!("{slug}-{:016x}.lrc", hasher.finish())
}

/// A correction for this track, if one was imported.
fn read_user(q: &Query) -> Option<Lyrics> {
    let raw =
        std::fs::read_to_string(user_path(&q.artist, &q.title, q.duration_ms, q.script)).ok()?;
    parse_any(&raw)
}

/// Store a corrected lyric document for this track. Returns where it was
/// written, or `None` when the file cannot be read or holds no lyrics.
pub fn import_correction(q: &Query, from: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(from).ok()?;
    parse_any(&text)?;
    let dest = user_path(&q.artist, &q.title, q.duration_ms, q.script);
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).ok()?;
    }
    std::fs::write(&dest, text.as_bytes()).ok()?;
    Some(dest)
}

/// Per-recording offset store: `key<TAB>milliseconds` lines. Small enough to
/// rewrite whole, and readable enough to fix by hand.
pub fn offsets_path() -> PathBuf {
    cache_dir().join("offsets.txt")
}

/// Identity of a recording for offsets: artist, title and length. The same
/// song at a different length is a different recording with its own timing.
pub fn offset_key(artist: &str, title: &str, duration_ms: f64) -> String {
    let clean = |s: &str| s.trim().to_lowercase().replace(['\t', '\n', '\r'], " ");
    format!(
        "{}|{}|{}",
        clean(artist),
        clean(title),
        (duration_ms.max(0.0) / 1000.0).round() as i64
    )
}

pub fn load_offset(key: &str) -> f64 {
    load_offset_at(&offsets_path(), key)
}

pub fn load_offset_at(path: &Path, key: &str) -> f64 {
    let Ok(text) = std::fs::read_to_string(path) else {
        return 0.0;
    };
    text.lines()
        .filter_map(|line| line.split_once('\t'))
        .find(|(k, _)| *k == key)
        .and_then(|(_, v)| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
}

pub fn save_offset(key: &str, ms: f64) -> bool {
    save_offset_at(&offsets_path(), key, ms)
}

/// Replace this key's line, keeping every other recording's offset.
pub fn save_offset_at(path: &Path, key: &str, ms: f64) -> bool {
    let mut lines: Vec<String> = std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.is_empty())
        .filter(|line| line.split_once('\t').is_none_or(|(k, _)| k != key))
        .map(str::to_string)
        .collect();
    lines.push(format!("{key}\t{ms:.0}"));
    if let Some(dir) = path.parent() {
        if std::fs::create_dir_all(dir).is_err() {
            return false;
        }
    }
    std::fs::write(path, lines.join("\n") + "\n").is_ok()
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

    /// Plain lyrics are a real answer: kept in memory and shown when the record
    /// has no synced document. They are still never cached - a later timed
    /// upload must be able to replace them.
    #[test]
    fn plain_lyrics_stay_available_when_synced_is_absent() {
        let query = q(Script::Latin);
        let plain = Candidate {
            track: "Nee Enna".into(),
            artist: "Anirudh Ravichander".into(),
            duration_ms: 194_000.0,
            synced: None,
            plain: Some("line one\nline two".into()),
            ..Default::default()
        };
        let selection = select(&plain, &query).expect("a plain selection");
        assert_eq!(selection.format, PayloadFormat::Plain);
        assert!(
            !selection.cacheable(),
            "plain is kept in memory, never on disk"
        );
        let lyrics = parse_payload(selection.format, &selection.text).expect("plain lyrics");
        assert!(!lyrics.is_synced());
        assert_eq!(lyrics.lines.len(), 2);

        // A synced document for the same record still wins.
        let synced = Candidate {
            synced: Some("[00:01.00]timed".into()),
            ..plain
        };
        assert_eq!(
            select(&synced, &query).expect("a synced selection").format,
            PayloadFormat::Synced
        );
    }

    #[test]
    fn parsing_falls_back_to_plain_text() {
        let synced = parse_any("[00:01.00]a\n[00:05.00]b").expect("timed lyrics");
        assert!(synced.is_synced());
        assert_eq!(synced.timing, TimingQuality::LineSync);
        assert_eq!(synced.lines.len(), 2);

        let plain = parse_any("just\nwords").expect("plain lyrics");
        assert!(!plain.is_synced());
        assert_eq!(plain.timing, TimingQuality::Plain);
        assert_eq!(plain.lines.len(), 2);

        assert!(parse_any("   \n ").is_none());
    }

    /// LRCLIB documents duration in seconds and rejects a millisecond value as
    /// out of range. This is the regression test for the conversion bug: 221000
    /// must never appear in the URL.
    #[test]
    fn the_exact_url_sends_seconds_not_milliseconds() {
        let mut query = q(Script::Latin);
        query.artist = "New West".into();
        query.title = "Those Eyes".into();
        query.album = "Those Eyes".into();
        query.duration_ms = 221_000.0;
        let url = exact_url(&query);
        assert!(url.contains("duration=221"), "got {url}");
        assert!(
            !url.contains("221000"),
            "milliseconds must not reach LRCLIB: {url}"
        );

        assert_eq!(seconds(221_000.0), "221");
        assert_eq!(seconds(220_007.0), "220.007");
        assert_eq!(seconds(0.0), "0");
    }

    /// LRCLIB validates `duration` to 3600 s. Above that the parameter is
    /// omitted rather than sent as a guaranteed validation error, and the
    /// 15 s recording-compatibility rule is unchanged.
    #[test]
    fn an_out_of_range_duration_is_omitted_but_still_compared() {
        let mut query = q(Script::Latin);
        query.duration_ms = 3_600_000.0;
        assert!(exact_url(&query).contains("duration=3600"));
        query.duration_ms = 3_600_001.0;
        assert!(
            !exact_url(&query).contains("duration="),
            "a >3600 s value must not reach LRCLIB: {}",
            exact_url(&query)
        );
        query.duration_ms = 0.0;
        assert!(!exact_url(&query).contains("duration="));

        // The 15 s compatibility rule still applies to a long recording.
        query.duration_ms = 194_000.0;
        let at = |duration_ms| Candidate {
            duration_ms,
            ..Default::default()
        };
        assert!(recording_compatible(&at(194_000.0 + 14_999.0), &query));
        assert!(recording_compatible(&at(194_000.0 - 15_000.0), &query));
        assert!(!recording_compatible(&at(194_000.0 + 15_001.0), &query));
        // An unknown length is not evidence against a record.
        assert!(recording_compatible(&at(0.0), &query));
    }

    /// A 404 on the album-qualified exact request is retried once without the
    /// album. Nothing else is: a timeout or a 5xx says nothing about the album.
    #[test]
    fn a_404_with_an_album_falls_back_to_the_album_less_question() {
        let mut query = q(Script::Latin);
        query.album = "Some Album".into();
        query.duration_ms = 194_000.0;
        assert!(exact_url(&query).contains("album_name="));
        let retry = exact_url_without_album(&query);
        assert!(!retry.contains("album_name="));
        assert!(retry.contains("artist_name="));
        assert!(retry.contains("track_name="));
        assert!(retry.contains("duration=194"));

        assert!(should_retry_without_album(
            &net::Response::Error(404),
            &query
        ));
        assert!(!should_retry_without_album(&net::Response::Failed, &query));
        assert!(!should_retry_without_album(&net::Response::Timeout, &query));
        assert!(!should_retry_without_album(
            &net::Response::Error(503),
            &query
        ));
        query.album.clear();
        assert!(!should_retry_without_album(
            &net::Response::Error(404),
            &query
        ));
    }

    /// A served 404 is an answer; a timeout or a rate limit is not. Only the
    /// first may be remembered as "this song has no lyrics", and neither may be
    /// cached. This is the regression test for a bad network minute being
    /// written down as a missing song.
    #[test]
    fn http_failures_are_never_classified_as_missing_lyrics() {
        let query = q(Script::Latin);
        let none = net::Response::Error(404);
        let failed = net::Response::Failed;
        let timeout = net::Response::Timeout;
        let rate_limited = net::Response::Error(429);
        let broken = net::Response::Error(503);
        let oversized = net::Response::Oversized {
            status: 200,
            bytes: 600_000,
        };
        let garbled = net::Response::Ok("{\"trackName\":".into());
        let empty = net::Response::Ok("[]".into());
        let decide = |exact: &net::Response, search: &net::Response| {
            conclude(&[], &[], &query, &[exact, search])
        };
        assert_eq!(
            decide(&none, &none).outcome,
            Outcome::Unavailable,
            "both requests were answered: the track really has none"
        );
        assert_eq!(decide(&failed, &none).outcome, Outcome::Failed);
        assert_eq!(decide(&none, &failed).outcome, Outcome::Failed);
        assert_eq!(
            decide(&rate_limited, &empty).outcome,
            Outcome::Failed,
            "429 says nothing about the track"
        );
        assert_eq!(decide(&broken, &empty).outcome, Outcome::Failed);

        // The failure kinds stay distinct instead of collapsing into Failed.
        assert_eq!(decide(&none, &none).failure, None);
        assert_eq!(
            decide(&timeout, &empty).failure,
            Some(net::FailureKind::Timeout)
        );
        assert_eq!(
            decide(&rate_limited, &empty).failure,
            Some(net::FailureKind::RateLimited)
        );
        assert_eq!(
            decide(&broken, &empty).failure,
            Some(net::FailureKind::Server)
        );
        assert_eq!(
            decide(&oversized, &empty).failure,
            Some(net::FailureKind::Oversized)
        );
        assert_eq!(
            decide(&garbled, &empty).failure,
            Some(net::FailureKind::Parse),
            "a body that is not JSON must never be reported as a miss"
        );

        // A success on either side is still an answer.
        let json = r#"[{"trackName":"Nee Enna","artistName":"Anirudh Ravichander","albumName":"Album","duration":194.0,"syncedLyrics":"[00:01.00]a"}]"#;
        let ok = net::Response::Ok(json.into());
        let cands = candidates(json);
        assert_eq!(
            conclude(&[], &cands, &query, &[&none, &ok]).outcome,
            Outcome::Found
        );
        assert_eq!(
            conclude(&cands, &[], &query, &[&ok, &failed]).outcome,
            Outcome::Found
        );
    }

    /// A provider flag is not a document. Word sweeping is allowed only when
    /// the lyricsfile actually carries per-word timestamps for this recording.
    #[test]
    fn word_sync_is_claimed_only_when_the_document_has_words() {
        let query = q(Script::Latin);
        let mut c = Candidate {
            track: "Nee Enna".into(),
            artist: "Anirudh Ravichander".into(),
            album: "Album".into(),
            duration_ms: 194_000.0,
            synced: Some("[00:12.00]Nee enna".into()),
            has_word_sync: true,
            ..Default::default()
        };
        assert_eq!(
            quality_for(&c, &query),
            TimingQuality::LineSync,
            "hasWordSync without a lyricsfile is still only a line document"
        );
        c.lyricsfile = Some("lines:\n- text: Nee enna\n  start_ms: 12000\n".into());
        assert_eq!(
            quality_for(&c, &query),
            TimingQuality::LineSync,
            "a lyricsfile with line timings only is not word sync"
        );
        c.lyricsfile = Some(
            "lines:\n- text: Nee enna\n  start_ms: 12000\n  words:\n  - text: Nee \n    start_ms: 12000\n  - text: enna\n    start_ms: 12400\n".into(),
        );
        assert_eq!(quality_for(&c, &query), TimingQuality::WordSync);

        // The words may be genuine but belong to another recording: the UI
        // must fall back to whole-line highlighting instead of sweeping them.
        c.duration_ms = 260_000.0;
        assert_eq!(quality_for(&c, &query), TimingQuality::Estimated);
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
    fn a_versioned_cache_round_trips_and_a_legacy_file_is_ignored() {
        let sel = Selection {
            format: PayloadFormat::LyricsFile,
            text: "lines:\n- text: x\n  start_ms: 1\n".into(),
            quality: TimingQuality::WordSync,
            record_id: Some(7),
            record_duration_ms: 221_000.0,
        };
        let raw = encode_cache(&sel);
        let (format, quality, body) = decode_cache(&raw).expect("a versioned document");
        assert_eq!(format, PayloadFormat::LyricsFile);
        assert_eq!(quality, TimingQuality::WordSync);
        assert_eq!(body, sel.text);

        // A legacy file has no version header. It may hold a wrong record or a
        // plain document, so it is ignored - but not deleted.
        let dir = scratch_dir().join(format!("island-legacy-{}", std::process::id()));
        let path = dir.join("legacy.lrc");
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(&path, "[00:01.00]old\n[00:02.00]words").unwrap();
        assert!(decode_cache(&std::fs::read_to_string(&path).unwrap()).is_none());
        assert!(
            read_cache(&path).is_none(),
            "legacy entries are not trusted"
        );
        assert!(path.exists(), "invalidation must not delete the file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_delayed_reply_cannot_replace_a_newer_request() {
        let reply = |tag: &str, generation| Fetched {
            tag: tag.into(),
            generation,
            lyrics: None,
            outcome: Outcome::Unavailable,
        };
        assert!(is_current(&reply("track-a", 2), "track-a", 2));
        assert!(
            !is_current(&reply("track-a", 1), "track-a", 2),
            "an older generation of the same track must be dropped"
        );
        assert!(
            !is_current(&reply("track-a", 2), "track-b", 2),
            "a reply for the previous track must be dropped"
        );
    }

    #[test]
    fn offsets_persist_per_recording() {
        let dir = scratch_dir().join(format!("island-offsets-{}", std::process::id()));
        let path = dir.join("offsets.txt");
        let _ = std::fs::remove_dir_all(&dir);
        let key = offset_key("New West", "Those Eyes", 221_000.0);
        assert_eq!(load_offset_at(&path, &key), 0.0);
        assert!(save_offset_at(&path, &key, 250.0));
        assert_eq!(load_offset_at(&path, &key), 250.0);

        // A different length is a different recording and its own offset.
        let other = offset_key("New West", "Those Eyes", 303_000.0);
        assert_ne!(key, other);
        assert!(save_offset_at(&path, &other, -100.0));
        assert_eq!(load_offset_at(&path, &key), 250.0);
        assert_eq!(load_offset_at(&path, &other), -100.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrections_live_outside_the_versioned_cache() {
        let cache = cache_path("New West", "Those Eyes", 221_000.0, Script::Latin);
        let user = user_path("New West", "Those Eyes", 221_000.0, Script::Latin);
        assert_ne!(cache, user);
        assert!(
            user.components().any(|c| c.as_os_str() == "user"),
            "corrections have their own directory: {}",
            user.display()
        );
        assert_eq!(
            cache.file_name(),
            user.file_name(),
            "the same question maps to the same key in both stores"
        );
    }

    /// The A -> B -> A skip: the second visit is served from memory, with no
    /// disk read and no network, and the least recently used track is dropped
    /// at capacity.
    #[test]
    fn the_memory_cache_restores_a_track_after_a_skip_away_and_back() {
        let key_a = memory_key("Artist", "Song A", 194_000.0, "Album", Script::Latin);
        let key_b = memory_key("Artist", "Song B", 200_000.0, "Album", Script::Latin);
        let a = Lyrics::plain("a");
        let b = Lyrics::plain("b");
        let mut cache = MemoryCache::new(2);
        assert_eq!(cache.get(&key_a), None);
        cache.put(key_a.clone(), a.clone());
        cache.put(key_b.clone(), b.clone());
        assert_eq!(cache.get(&key_b), Some(b));
        assert_eq!(cache.get(&key_a), Some(a));
        // Case, padding and sub-second duration drift do not split the key.
        assert_eq!(
            memory_key(" artist ", "SONG A", 194_400.0, "album", Script::Latin),
            key_a
        );
        // A different script is a different document.
        assert_ne!(
            memory_key("Artist", "Song A", 194_000.0, "Album", Script::Native),
            key_a
        );
        // At capacity the least recently used entry goes: A was just hit, so B
        // is the one evicted.
        cache.put(
            memory_key("Other", "Song C", 10_000.0, "", Script::Latin),
            Lyrics::plain("c"),
        );
        assert!(cache.get(&key_b).is_none());
        assert!(cache.get(&key_a).is_some());
    }

    /// One deadline covers every tier and retry; once spent, no request is
    /// started and the outcome is a failure, never a "no lyrics" answer.
    #[test]
    fn the_lookup_deadline_is_shared_and_eventually_spent() {
        let deadline = Deadline::in_ms(50);
        assert!(!deadline.expired());
        let timeout = deadline.timeout_ms(REQUEST_TIMEOUT_MS).unwrap();
        assert!((1..=50).contains(&timeout), "got {timeout}");
        std::thread::sleep(Duration::from_millis(60));
        assert!(deadline.expired());
        assert_eq!(deadline.remaining(), None);
        assert_eq!(deadline.timeout_ms(REQUEST_TIMEOUT_MS), None);
    }

    /// Only transient failures are retried, and only while the request is
    /// current. A 404 is a served answer: the same question would repeat it.
    #[test]
    fn a_served_404_is_not_retried() {
        let result = |outcome, failure| Lookup {
            lyrics: None,
            outcome,
            failure,
        };
        use net::FailureKind;
        assert!(!retryable_lookup(
            &result(Outcome::Unavailable, Some(FailureKind::Unavailable)),
            1,
            false
        ));
        assert!(!retryable_lookup(
            &result(Outcome::Failed, Some(FailureKind::Rejected)),
            1,
            false
        ));
        assert!(!retryable_lookup(
            &result(Outcome::Failed, Some(FailureKind::Parse)),
            1,
            false
        ));
        assert!(!retryable_lookup(
            &result(Outcome::Failed, Some(FailureKind::RateLimited)),
            1,
            false
        ));
        assert!(retryable_lookup(
            &result(Outcome::Failed, Some(FailureKind::Timeout)),
            1,
            false
        ));
        assert!(retryable_lookup(
            &result(Outcome::Failed, Some(FailureKind::Network)),
            1,
            false
        ));
        // No second retry, and never after the request became obsolete.
        assert!(!retryable_lookup(
            &result(Outcome::Failed, Some(FailureKind::Timeout)),
            2,
            false
        ));
        assert!(!retryable_lookup(
            &result(Outcome::Failed, Some(FailureKind::Timeout)),
            1,
            true
        ));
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
    fn only_a_found_lookup_may_be_cached() {
        assert!(Outcome::Found.cacheable());
        assert!(
            !Outcome::Unavailable.cacheable(),
            "a provider answer of 'none' is not stored either: the record may appear later"
        );
        assert!(
            !Outcome::Failed.cacheable(),
            "a timeout must never be remembered as 'this song has no lyrics'"
        );

        let sel = |format| Selection {
            format,
            text: "x".into(),
            quality: TimingQuality::Plain,
            record_id: None,
            record_duration_ms: 0.0,
        };
        assert!(sel(PayloadFormat::Synced).cacheable());
        assert!(sel(PayloadFormat::LyricsFile).cacheable());
        assert!(
            !sel(PayloadFormat::Plain).cacheable(),
            "a plain document is never shown, so caching it only blocks a later timed record"
        );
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
            refresh: false,
            generation: 0,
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

    /// Provider decoration and Unicode spelling differences must not split one
    /// recording into two identities.
    #[test]
    fn featured_artists_remasters_punctuation_and_unicode_normalize() {
        assert_eq!(
            artist_core("Sai Abhyankkar feat. Sushin Shyam"),
            "Sai Abhyankkar"
        );
        assert_eq!(
            artist_core("Sai Abhyankkar ft. Someone • 20M plays"),
            "Sai Abhyankkar"
        );
        assert_eq!(
            title_core_text("Katchi Sera (From \"Katchi Sera\")"),
            "Katchi Sera"
        );
        assert_eq!(
            title_core_text("Katchi Sera - Remastered 2011"),
            "Katchi Sera"
        );
        assert_eq!(title_core_text("Katchi Sera – Live"), "Katchi Sera");
        assert_eq!(norm("Nee Enna?"), norm("nee enna"));
        // Accents fold, so NFC and NFD spellings from different providers meet.
        assert_eq!(norm("Café"), norm("Cafe"));
        assert_eq!(norm("Cafe\u{301}"), norm("cafe"));
        assert_eq!(norm("Beyoncé"), norm("beyonce"));
        // Non-Latin text keeps its identity (marks are dropped symmetrically).
        assert_eq!(norm("நீ என்ன"), norm("நீ என்ன"));
        assert!(!norm("நீ என்ன").is_empty());
    }

    #[test]
    fn mixed_script_plain_hit_can_upgrade_to_matching_timed_record() {
        let query = Query {
            title: "Aigiri Nandini".into(),
            artist: "Brodha V".into(),
            album: "Aigiri Nandini".into(),
            duration_ms: 240000.,
            ..q(Script::Latin)
        };
        let plain = Candidate {
            track: query.title.clone(),
            artist: query.artist.clone(),
            album: query.album.clone(),
            duration_ms: query.duration_ms,
            plain: Some("abcdef कखगघ".into()),
            ..Default::default()
        };
        let mut timed = Candidate {
            album: "Aigiri Nandini - Single".into(),
            synced: Some("[00:01.00]abcdef कखगघ".into()),
            ..plain.clone()
        };
        assert!(!acceptable(timed.text().unwrap(), query.script));
        let pick = |t: &Candidate| {
            choose(
                std::slice::from_ref(&plain),
                std::slice::from_ref(t),
                &query,
            )
            .unwrap()
            .synced
            .is_some()
        };
        assert!(pick(&timed));
        timed.artist = "Cover band".into();
        assert!(!pick(&timed));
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
            ..Default::default()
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
            refresh: false,
            generation: 0,
        };

        // Only a dub turned up: keep what we already had.
        let got = choose(
            std::slice::from_ref(&tamil),
            std::slice::from_ref(&telugu),
            &rq,
        )
        .expect("a pick");
        assert!(
            got.text().unwrap().contains("என்"),
            "must not trade Tamil for Telugu, got {got:?}"
        );

        // A romanised version is exactly what the preference asked for.
        let roman_set = [roman];
        let got = choose(std::slice::from_ref(&tamil), &roman_set, &rq).expect("a pick");
        assert!(
            got.text().unwrap().contains("En koli"),
            "expected the romanised version, got {got:?}"
        );

        // With no exact record at all, the search is the only evidence there is.
        let telugu_set = [telugu];
        let got = choose(&[], &telugu_set, &rq).expect("a pick");
        assert!(
            got.text().unwrap().contains("నా"),
            "a search-only match is still a match"
        );
    }

    /// `/api/get` tolerates a couple of seconds and has returned a 194 s record
    /// for a 196 s query. The search may therefore beat a sloppy exact hit - but
    /// only with a record that satisfies the script preference.
    #[test]
    fn a_closer_search_record_beats_a_sloppy_exact_one() {
        let mut query = q(Script::Latin);
        query.duration_ms = 196_000.0;
        let cand = |id: u64, duration_ms: f64, text: &str| Candidate {
            id: Some(id),
            track: "Nee Enna".into(),
            artist: "Anirudh Ravichander".into(),
            album: "Album".into(),
            duration_ms,
            synced: Some(text.into()),
            ..Default::default()
        };
        let sloppy_exact = cand(1, 193_000.0, "[00:01.00]exact");
        let closer_search = cand(2, 196_000.0, "[00:01.00]search");
        let got = choose(
            std::slice::from_ref(&sloppy_exact),
            std::slice::from_ref(&closer_search),
            &query,
        )
        .expect("a pick");
        assert_eq!(got.id, Some(2), "the closer recording should win");

        // A search result in the wrong script still may not replace it.
        let wrong_script = cand(3, 196_000.0, "[00:01.00]நீ என்ன");
        let got = choose(
            std::slice::from_ref(&sloppy_exact),
            std::slice::from_ref(&wrong_script),
            &query,
        )
        .expect("a pick");
        assert_eq!(
            got.id,
            Some(1),
            "script preference still guards replacement"
        );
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
            ..Default::default()
        };
        let roman = Candidate {
            track: "Nee Enna".into(),
            artist: "Anirudh Ravichander".into(),
            album: String::new(),
            duration_ms: 194_000.0,
            synced: Some("[00:12.00]Nee enna solla".into()),
            plain: None,
            ..Default::default()
        };
        // Same evidence, so only the script can separate them.
        let pair = [tamil.clone(), roman.clone()];
        let picked = pick(&pair, &q(Script::Latin)).expect("a pick");
        assert!(
            picked.text().unwrap().contains("Nee enna"),
            "expected romanised, got {picked:?}"
        );

        // With the preference off, the first candidate stands.
        let native = pick(&pair, &q(Script::Any)).expect("a pick");
        assert!(
            native.text().unwrap().contains("நீ"),
            "native preference must not reorder, got {native:?}"
        );

        // The preference is a tie-break, not a filter: if only the original
        // script exists, it is still better than no lyrics at all.
        let only_set = [tamil];
        let only = pick(&only_set, &q(Script::Latin)).expect("a pick");
        assert!(only.text().unwrap().contains("நீ"));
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
            ..Default::default()
        };
        let untimed_latin = Candidate {
            track: "Nee Enna".into(),
            artist: "Anirudh Ravichander".into(),
            album: String::new(),
            duration_ms: 194_000.0,
            synced: None,
            plain: Some("Nee enna solla".into()),
            ..Default::default()
        };
        let both = [timed_native, untimed_latin];
        let picked = pick(&both, &q(Script::Latin)).expect("a pick");
        assert!(
            picked.text().unwrap().starts_with("[00:12.00]"),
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
            ..Default::default()
        };
        let live = Candidate {
            track: "Nee Enna (Live)".into(),
            artist: "Anirudh Ravichander".into(),
            album: String::new(),
            duration_ms: 380_000.0,
            synced: Some("[00:01.00]live".into()),
            plain: None,
            ..Default::default()
        };
        // Listed first, so only scoring can reject it.
        let both = [live, right];
        let picked = pick(&both, &q(Script::Latin)).expect("a pick");
        assert!(
            picked.text().unwrap().contains("right"),
            "the album cut should win, got {picked:?}"
        );
    }

    /// A near-miss edit (9 s off) must never outrank the exact-length record,
    /// even when listed first, and its timings are labelled estimated rather
    /// than trusted as line sync.
    #[test]
    fn a_different_length_edit_never_outranks_the_exact_recording() {
        let query = q(Script::Latin);
        let cand = |id, duration_ms, text: &str| Candidate {
            id: Some(id),
            track: "Nee Enna".into(),
            artist: "Anirudh Ravichander".into(),
            album: "Album".into(),
            duration_ms,
            synced: Some(text.into()),
            ..Default::default()
        };
        let off = cand(1, query.duration_ms + 9_000.0, "[00:01.00]off");
        let exact = cand(2, query.duration_ms, "[00:01.00]exact");
        let both = [off.clone(), exact];
        let got = pick(&both, &query).expect("a pick");
        assert_eq!(got.id, Some(2), "the exact length must win");
        assert_eq!(quality_for(&off, &query), TimingQuality::Estimated);
        assert_eq!(
            quality_for(&cand(3, query.duration_ms, "x"), &query),
            TimingQuality::LineSync
        );
    }

    /// LRCLIB carries the same song at every length, and the text fields are
    /// identical across them: a 193 s radio edit, a 220 s album cut and an 80 s
    /// stub all say "I Think They Call This Love" by the same artist. Only the
    /// length separates them, and using the wrong one is how every lyric line
    /// ends up two or three lines ahead.
    #[test]
    fn recordings_of_the_same_song_are_separated_by_length() {
        let cand = |id: u64, duration_ms: f64, track: &str, artist: &str, text: &str| Candidate {
            id: Some(id),
            track: track.into(),
            artist: artist.into(),
            album: "I Think They Call This Love".into(),
            duration_ms,
            synced: Some(text.into()),
            plain: None,
            ..Default::default()
        };
        let short = cand(
            14460963,
            193_000.0,
            "I Think They Call This Love",
            "Elliot James Reay • 20M plays",
            "[00:10.39]short",
        );
        let right = cand(
            20619870,
            220_007.0,
            "I Think They Call This Love",
            "Elliot James Reay",
            "[00:10.40]right",
        );
        let stub = cand(
            35919326,
            80_000.0,
            "I Think They Call This Love",
            "Elliot James Reay",
            "[00:10.40]stub",
        );
        let cover = cand(
            20221420,
            196_000.0,
            "I Think They Call This Love (Cover)",
            "Matthew Ifield",
            "[00:10.22]cover",
        );

        let mut query = q(Script::Latin);
        query.artist = "Elliot James Reay".into();
        query.title = "I Think They Call This Love".into();
        query.album = "I Think They Call This Love".into();
        query.duration_ms = 220_007.0;

        // The short edit is listed first, so only scoring can reject it.
        let set = [short.clone(), right.clone(), cover.clone()];
        let picked = pick(&set, &query).expect("a pick");
        assert_eq!(picked.id, Some(20619870), "got {picked:?}");
        // A stub with three minutes of lyrics in 80 s is not a candidate at all.
        assert_eq!(pick(&[stub], &query), None);
        // The cover is a different recording, even though the title matches.
        assert_eq!(
            pick(std::slice::from_ref(&cover), &query),
            None,
            "a cover is not the track"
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
            ..Default::default()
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
            refresh: false,
            generation: 0,
        };
        // The dub is listed first, so only the album can reject it.
        let set = [telugu, tamil];
        let got = pick(&set, &q).expect("a pick");
        assert!(
            got.text().unwrap().contains("என்"),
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
            ..Default::default()
        };
        assert_eq!(
            pick(&[wrong], &q(Script::Latin)),
            None,
            "wrong song, wrong length, no title match"
        );
    }

    /// The Katchi Sera class, synthetically: a record titled with a fragment of
    /// the query must not outrank the exact title/artist record just because
    /// its lyrics are Latin script. The fragment gets no significant title
    /// token and no full script bonus.
    #[test]
    fn a_fragment_cannot_outrank_an_exact_match_on_script_alone() {
        let mut query = q(Script::Latin);
        query.artist = "Sai Abhyankkar".into();
        query.title = "Katchi Sera".into();
        query.album = String::new();
        query.duration_ms = 180_000.0;
        let fragment = Candidate {
            id: Some(1),
            track: "Sera".into(),
            artist: "Sai Abhyankkar".into(),
            duration_ms: 180_000.0,
            synced: Some("[00:10.00]Sera".into()),
            ..Default::default()
        };
        let exact = Candidate {
            id: Some(2),
            track: "Katchi Sera".into(),
            artist: "Sai Abhyankkar".into(),
            duration_ms: 180_000.0,
            synced: Some("[00:10.00]காட்சி சேரா".into()),
            ..Default::default()
        };
        // The fragment is listed first, so only scoring can reject it.
        let set = [fragment.clone(), exact.clone()];
        let picked = pick(&set, &query).expect("a pick");
        assert_eq!(
            picked.id,
            Some(2),
            "the Latin fragment must not beat the exact title"
        );
        assert!(
            score(&exact, &query) > score(&fragment, &query),
            "exact={} fragment={}",
            score(&exact, &query),
            score(&fragment, &query)
        );
    }

    /// Latest wins: a backlog of obsolete requests is drained before a lookup
    /// starts, keeping only the newest generation.
    #[test]
    fn the_queue_keeps_only_the_latest_request() {
        let (tx, rx) = channel::<Query>();
        let mut a = q(Script::Latin);
        a.tag = "a".into();
        a.generation = 1;
        let mut b = q(Script::Latin);
        b.tag = "b".into();
        b.generation = 2;
        let mut c = q(Script::Latin);
        c.tag = "c".into();
        c.generation = 3;
        tx.send(a.clone()).unwrap();
        tx.send(b).unwrap();
        tx.send(c).unwrap();
        let first = rx.recv().unwrap();
        assert_eq!(first.tag, "a");
        let (kept, dropped) = latest(&rx, first);
        assert_eq!(kept.tag, "c", "the newest request wins");
        assert_eq!(dropped, 2);
        drop(tx);
        assert!(rx.try_recv().is_err(), "nothing older is left behind");
    }

    /// A plain document on disk stays a miss (so a timed upload can replace
    /// it) and is kept, not deleted; only timed payloads round-trip.
    #[test]
    fn a_plain_cache_entry_is_kept_but_not_trusted() {
        let plain = Selection {
            format: PayloadFormat::Plain,
            text: "a\nb".into(),
            quality: TimingQuality::Plain,
            record_id: Some(1),
            record_duration_ms: 1.0,
        };
        assert!(!plain.cacheable());
        let synced = Selection {
            format: PayloadFormat::Synced,
            ..plain.clone()
        };
        assert!(synced.cacheable());

        let dir = scratch_dir().join(format!("island-plain-cache-{}", std::process::id()));
        let path = dir.join("plain.lrc");
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(&path, encode_cache(&plain)).unwrap();
        assert!(read_cache(&path).is_none());
        assert!(path.exists(), "a miss must not delete the file");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
