//! The island's only network call: a blocking HTTPS GET over WinHTTP.
//!
//! WinHTTP ships with Windows and validates against the system certificate
//! store, so the binary carries no TLS stack and no async runtime. The call
//! blocks, and is only ever made from the lyrics worker thread - never from
//! the paint thread, where a slow DNS lookup would show up as a frozen card.
//!
//! A failed request and a server that says "no such track" are different facts:
//! one is a reason to retry later, the other is an answer. Response::Error
//! keeps the HTTP status so the caller can tell them apart instead of caching
//! both as "this song has no lyrics".

use std::ffi::c_void;
use std::ptr;
use std::sync::{Mutex, OnceLock};
use windows_sys::Win32::Foundation::GetLastError;
use windows_sys::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetTimeouts, ERROR_WINHTTP_TIMEOUT, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
    WINHTTP_FLAG_SECURE, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};

/// The cap for one `/api/get` answer: a single record, so no lyric document is
/// anywhere near this big. It stops a broken or hostile server from growing
/// the working set.
pub const MAX_BODY: usize = 512 * 1024;

/// The cap for one `/api/search` answer. A search is an array of records and
/// legitimately runs to megabytes; 512 KiB truncated it mid-document, which
/// used to look like "no lyrics" instead of "the answer did not fit".
pub const SEARCH_MAX_BODY: usize = 8 * 1024 * 1024;

/// How many attempts `get` makes before giving up. Two: a request that failed
/// at the socket level fails again immediately, and the lyrics worker must not
/// stall a queued track behind a long retry ladder.
const ATTEMPTS: u32 = 2;

/// Why a request produced no usable answer.
///
/// The app's three-state outcome is deliberately coarse (`Found` /
/// `Unavailable` / `Failed`); this is the detail behind a `Failed`, for the
/// trace and for deciding whether asking again can possibly help.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// No socket, no certificate, no route.
    Network,
    /// The bounded timeout expired.
    Timeout,
    /// 429: the server asked us to slow down.
    RateLimited,
    /// 5xx: the server is broken.
    Server,
    /// A 2xx body larger than the caller's cap.
    Oversized,
    /// A 2xx body that ended before the server said it had.
    Truncated,
    /// A body that is not UTF-8, or not the JSON the endpoint promises.
    Parse,
    /// 404: the provider answered and has no such record.
    Unavailable,
    /// Any other 4xx: the request itself was refused.
    Rejected,
}

impl FailureKind {
    pub fn label(self) -> &'static str {
        match self {
            FailureKind::Network => "network",
            FailureKind::Timeout => "timeout",
            FailureKind::RateLimited => "rate-limit",
            FailureKind::Server => "server",
            FailureKind::Oversized => "oversized",
            FailureKind::Truncated => "truncated",
            FailureKind::Parse => "parse",
            FailureKind::Unavailable => "unavailable",
            FailureKind::Rejected => "rejected",
        }
    }

    /// Is it worth asking the same question again? A cap, a parse failure and
    /// a 404 are deterministic: the answer would be byte-for-byte the same.
    pub fn transient(self) -> bool {
        matches!(
            self,
            FailureKind::Network
                | FailureKind::Timeout
                | FailureKind::RateLimited
                | FailureKind::Server
        )
    }
}

/// What a GET produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    /// A 2xx body. The only outcome that may be parsed as an answer.
    Ok(String),
    /// The server answered, but not with a body: 404 for an unknown track,
    /// 429 when rate limited, 5xx when it is broken. This is an answer even
    /// when it is unwelcome - the server processed the question.
    Error(u32),
    /// A 2xx body that ran past the caller's cap. Reported with the status and
    /// the bytes kept, never folded into a generic failure: the question was
    /// answered, the answer just did not fit.
    Oversized { status: u32, bytes: usize },
    /// A 2xx body that ended early (a dropped connection or a failed read).
    Truncated { status: u32, bytes: usize },
    /// A 2xx body that is not valid UTF-8. Half a JSON document or a broken
    /// encoding must never be parsed into a plausible-looking subset.
    Parse { status: u32, bytes: usize },
    /// No usable answer: no socket, no certificate, no response.
    /// Nothing may be concluded about the track.
    Failed,
    /// The same, but the last error was specifically a timeout.
    Timeout,
}

impl Response {
    /// The body, when there is one.
    pub fn body(&self) -> Option<&str> {
        match self {
            Response::Ok(body) => Some(body),
            _ => None,
        }
    }

    /// Should the request be repeated right away? A rate limit is a real answer
    /// that says "later", so retrying it only burns the next budget slot. A cap
    /// or a parse error is deterministic, so a retry would be identical.
    pub fn retryable(&self) -> bool {
        match self {
            Response::Ok(_) => false,
            Response::Error(status) => *status >= 500,
            Response::Failed | Response::Timeout => true,
            Response::Oversized { .. } | Response::Truncated { .. } | Response::Parse { .. } => {
                false
            }
        }
    }

    /// A short word for diagnostics and cache headers.
    pub fn label(&self) -> String {
        match self {
            Response::Ok(_) => "ok".to_string(),
            Response::Error(status) => format!("http {status}"),
            Response::Oversized { status, bytes } => {
                format!("oversized http {status} bytes={bytes}")
            }
            Response::Truncated { status, bytes } => {
                format!("truncated http {status} bytes={bytes}")
            }
            Response::Parse { status, bytes } => format!("parse http {status} bytes={bytes}"),
            Response::Failed => "failed".to_string(),
            Response::Timeout => "timeout".to_string(),
        }
    }

    /// Why this response is not an answer, or `None` when it is one.
    pub fn kind(&self) -> Option<FailureKind> {
        match self {
            Response::Ok(_) => None,
            Response::Error(404) => Some(FailureKind::Unavailable),
            Response::Error(429) => Some(FailureKind::RateLimited),
            Response::Error(status) if *status >= 500 => Some(FailureKind::Server),
            Response::Error(_) => Some(FailureKind::Rejected),
            Response::Oversized { .. } => Some(FailureKind::Oversized),
            Response::Truncated { .. } => Some(FailureKind::Truncated),
            Response::Parse { .. } => Some(FailureKind::Parse),
            Response::Failed => Some(FailureKind::Network),
            Response::Timeout => Some(FailureKind::Timeout),
        }
    }

    /// The HTTP status, when the server sent one. `Ok` is the 2xx that carried
    /// it (LRCLIB uses 200).
    pub fn status(&self) -> Option<u32> {
        match self {
            Response::Ok(_) => Some(200),
            Response::Error(status)
            | Response::Oversized { status, .. }
            | Response::Truncated { status, .. }
            | Response::Parse { status, .. } => Some(*status),
            Response::Failed | Response::Timeout => None,
        }
    }

    /// How many body bytes were received (or kept, for a capped body).
    pub fn bytes(&self) -> usize {
        match self {
            Response::Ok(body) => body.len(),
            Response::Oversized { bytes, .. }
            | Response::Truncated { bytes, .. }
            | Response::Parse { bytes, .. } => *bytes,
            Response::Error(_) | Response::Failed | Response::Timeout => 0,
        }
    }
}

/// Classify a WinHTTP error as a timeout when that is what it was. Must be
/// called before any handle is closed: closing can overwrite the last error.
fn failure() -> Response {
    if unsafe { GetLastError() } == ERROR_WINHTTP_TIMEOUT {
        Response::Timeout
    } else {
        Response::Failed
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The agent string WinHTTP keeps for the session's lifetime. LRCLIB asks
/// clients to identify themselves; WinHTTP sends nothing by default.
const AGENT: &str = "island/0.1 (Windows music island)";

/// A WinHTTP handle with an owner: closed exactly once, when it drops.
///
/// The handles are raw pointers, so the `Send`/`Sync` promises are made here:
/// WinHTTP documents session and connect handles as usable from several
/// threads, and request handles stay on the thread that opened them.
struct Handle(*mut c_void);

// SAFETY: see the type's comment. The pointer is only ever passed back to
// WinHTTP, and `Drop` is the single place it is closed.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WinHttpCloseHandle(self.0) };
        }
    }
}

/// One process-wide WinHTTP session, kept open across requests.
///
/// Opening a session per GET was what made every lyric request pay a fresh
/// TCP/TLS handshake to lrclib.net: WinHTTP pools connections inside a
/// session, and closing it after each call threw the pool away. The session
/// lives as long as the process (a static is never dropped), and the wrapper's
/// `Drop` still closes it properly for any non-static use.
struct Client {
    session: Handle,
    /// The agent string must outlive the session that was opened with it.
    _agent: Vec<u16>,
    /// Connect handles are cached per (host, port) for the same reason: the
    /// connection pool belongs to them. Entries are never removed, so a raw
    /// pointer handed out stays valid for the process lifetime.
    connects: Mutex<Vec<(String, u16, Handle)>>,
}

static CLIENT: OnceLock<Option<Client>> = OnceLock::new();

fn client() -> Option<&'static Client> {
    CLIENT
        .get_or_init(|| {
            let agent = wide(AGENT);
            // SAFETY: the agent string lives in the Client next to the handle.
            let session = unsafe {
                WinHttpOpen(
                    agent.as_ptr(),
                    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                    ptr::null(),
                    ptr::null(),
                    0,
                )
            };
            if session.is_null() {
                return None;
            }
            Some(Client {
                session: Handle(session),
                _agent: agent,
                connects: Mutex::new(Vec::new()),
            })
        })
        .as_ref()
}

impl Client {
    /// A connect handle for `host:port`, created once and then reused so its
    /// pooled connections survive between requests.
    fn connect(&self, host: &str, port: u16) -> *mut c_void {
        let mut connects = self
            .connects
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((_, _, handle)) = connects
            .iter()
            .find(|(cached, cached_port, _)| cached == host && *cached_port == port)
        {
            return handle.0;
        }
        let host_w = wide(host);
        // SAFETY: `host_w` is a live wide string for the call; the session is open.
        let connect = unsafe { WinHttpConnect(self.session.0, host_w.as_ptr(), port, 0) };
        if connect.is_null() {
            return ptr::null_mut();
        }
        connects.push((host.to_string(), port, Handle(connect)));
        connect
    }
}

/// Sleep, but wake up and give up as soon as `obsolete` says the work is no
/// longer wanted.
///
/// A plain `sleep` is how a skipped track kept the lyrics worker blocked for
/// up to a second of backoff, and the next track waited behind it. The sleep is
/// taken in short slices so cancellation is noticed within 50 ms; returns
/// `false` when the wait was abandoned.
pub fn sleep_cancellable(total: std::time::Duration, obsolete: &dyn Fn() -> bool) -> bool {
    const SLICE: std::time::Duration = std::time::Duration::from_millis(50);
    if obsolete() {
        return false;
    }
    let mut left = total;
    while left > std::time::Duration::ZERO {
        let slice = left.min(SLICE);
        std::thread::sleep(slice);
        left -= slice;
        if obsolete() {
            return false;
        }
    }
    true
}

/// Split `https://host/path?query` into the pieces WinHTTP wants.
pub fn split_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("https://")?;
    let (host, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if host.is_empty() {
        return None;
    }
    Some((host.to_string(), 443, path.to_string()))
}

/// Blocking GET with one bounded retry and a per-request body cap. The exact
/// endpoint asks for one record and keeps [`MAX_BODY`]; the search endpoint
/// asks for an array and passes [`SEARCH_MAX_BODY`].
///
/// `timeout_ms` bounds one attempt: connect, send, headers and each read.
/// Before this was wired up a stalled server could hold the worker for as long
/// as the OS wanted to keep the socket open.
pub fn get_limited(
    url: &str,
    timeout_ms: i32,
    max_body: usize,
    obsolete: &dyn Fn() -> bool,
) -> Response {
    let mut last = Response::Failed;
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            // A short pause keeps a retry from landing on the same overloaded
            // moment without making the worker feel hung. Sliced, so a skip
            // cancels the retry at once instead of after the whole pause.
            if obsolete() || !sleep_cancellable(std::time::Duration::from_millis(250), obsolete) {
                break;
            }
        }
        if obsolete() {
            break;
        }
        last = get_once(url, timeout_ms, max_body, obsolete);
        if !last.retryable() {
            return last;
        }
    }
    last
}

/// One attempt.
fn get_once(url: &str, timeout_ms: i32, max_body: usize, obsolete: &dyn Fn() -> bool) -> Response {
    let Some((host, port, target)) = split_url(url) else {
        return Response::Failed;
    };
    let verb = wide("GET");
    let target_w = wide(&target);
    let headers = wide(&format!(
        "User-Agent: {AGENT}\r\nAccept: application/json\r\n"
    ));

    // SAFETY: every handle is checked before use, each buffer outlives the call
    // that reads it, and the request handle is closed on every path out. The
    // session and connect handles are owned by the process-wide client.
    unsafe {
        let Some(client) = client() else {
            return failure();
        };
        let connect = client.connect(&host, port);
        if connect.is_null() {
            return failure();
        }

        let request = WinHttpOpenRequest(
            connect,
            verb.as_ptr(),
            target_w.as_ptr(),
            ptr::null(),
            ptr::null(),
            ptr::null(),
            WINHTTP_FLAG_SECURE,
        );
        if request.is_null() {
            return failure();
        }

        // Per-request, not per-session: the timeout belongs to this attempt,
        // and the shared session must not carry one attempt's budget into the
        // next.
        WinHttpSetTimeouts(request, timeout_ms, timeout_ms, timeout_ms, timeout_ms);

        let response = fetch(
            request,
            headers.as_ptr(),
            (headers.len() - 1) as u32,
            max_body,
            obsolete,
        );
        WinHttpCloseHandle(request);
        response
    }
}

/// Status code of the response, or `0` when it cannot be read.
unsafe fn status_code(request: *mut c_void) -> u32 {
    let mut code: u32 = 0;
    let mut len: u32 = std::mem::size_of::<u32>() as u32;
    let ok = WinHttpQueryHeaders(
        request,
        WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
        ptr::null(),
        &mut code as *mut u32 as *mut c_void,
        &mut len,
        ptr::null_mut(),
    );
    if ok == 0 {
        0
    } else {
        code
    }
}

unsafe fn fetch(
    request: *mut c_void,
    headers: *const u16,
    header_len: u32,
    max_body: usize,
    obsolete: &dyn Fn() -> bool,
) -> Response {
    // WinHTTP reports success as non-zero, not as 0.
    if WinHttpSendRequest(request, headers, header_len, ptr::null(), 0, 0, 0) == 0 {
        return failure();
    }
    if WinHttpReceiveResponse(request, ptr::null_mut()) == 0 {
        return failure();
    }
    let status = status_code(request);
    if status == 0 {
        return failure();
    }
    if !(200..300).contains(&status) {
        // The body of an error is a message, not lyrics; never parse it.
        return Response::Error(status);
    }
    let mut body: Vec<u8> = Vec::new();
    let mut end = BodyEnd::Complete;
    loop {
        if obsolete() {
            return Response::Failed;
        }
        let mut available: u32 = 0;
        if WinHttpQueryDataAvailable(request, &mut available) == 0 {
            end = BodyEnd::Truncated;
            break;
        }
        if available == 0 {
            break;
        }
        if body.len() >= max_body {
            // There is more to read than the caller allows: this is a cap, not
            // a dropped connection, and it is reported as such.
            end = BodyEnd::Oversized;
            break;
        }
        let want = available.min((max_body - body.len()) as u32).min(64 * 1024);
        let mut chunk = vec![0u8; want as usize];
        let mut read: u32 = 0;
        if WinHttpReadData(request, chunk.as_mut_ptr() as *mut c_void, want, &mut read) == 0
            || read == 0
        {
            end = BodyEnd::Truncated;
            break;
        }
        body.extend_from_slice(&chunk[..read as usize]);
    }
    body_response(status, body, end)
}

/// How the body stream ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BodyEnd {
    Complete,
    Truncated,
    Oversized,
}

/// Turn the raw bytes of a 2xx into a classified response. Pure, so the cap,
/// the truncation and the encoding are testable without a socket.
fn body_response(status: u32, body: Vec<u8>, end: BodyEnd) -> Response {
    match end {
        BodyEnd::Oversized => Response::Oversized {
            status,
            bytes: body.len(),
        },
        BodyEnd::Truncated => Response::Truncated {
            status,
            bytes: body.len(),
        },
        BodyEnd::Complete => {
            if body.is_empty() {
                // A 2xx with nothing in it is not an empty answer; there is
                // nothing to parse.
                return Response::Parse { status, bytes: 0 };
            }
            match String::from_utf8(body) {
                Ok(text) => Response::Ok(text),
                Err(err) => Response::Parse {
                    status,
                    bytes: err.as_bytes().len(),
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_split_into_host_and_target() {
        assert_eq!(
            split_url("https://lrclib.net/api/get?track_name=A"),
            Some(("lrclib.net".into(), 443, "/api/get?track_name=A".into()))
        );
        // A bare host still asks for `/`, not for an empty target.
        assert_eq!(
            split_url("https://example.com"),
            Some(("example.com".into(), 443, "/".into()))
        );
        // Plain HTTP is refused rather than silently sent unencrypted.
        assert_eq!(split_url("http://lrclib.net/api"), None);
        assert_eq!(split_url("https:///api"), None);
        assert_eq!(split_url("lrclib.net"), None);
    }

    /// The distinction the whole cache depends on: an answer is not a failure.
    #[test]
    fn only_a_2xx_body_is_an_answer() {
        assert_eq!(Response::Ok("x".into()).body(), Some("x"));
        assert_eq!(Response::Error(404).body(), None);
        assert_eq!(Response::Failed.body(), None);
        // A missing track is a definite answer; a broken server is not.
        assert!(!Response::Error(404).retryable());
        assert!(!Response::Error(429).retryable());
        assert!(Response::Error(503).retryable());
        assert!(Response::Failed.retryable());
        assert_eq!(Response::Error(429).label(), "http 429");
        assert_eq!(Response::Failed.label(), "failed");
    }

    /// Every way of not answering is distinguishable, and only the transient
    /// ones are retried. A cap or a parse error would come back identical.
    #[test]
    fn failures_are_classified_and_only_transient_ones_retry() {
        assert_eq!(Response::Error(404).kind(), Some(FailureKind::Unavailable));
        assert_eq!(Response::Error(429).kind(), Some(FailureKind::RateLimited));
        assert_eq!(Response::Error(503).kind(), Some(FailureKind::Server));
        assert_eq!(Response::Error(400).kind(), Some(FailureKind::Rejected));
        assert_eq!(Response::Failed.kind(), Some(FailureKind::Network));
        assert_eq!(Response::Timeout.kind(), Some(FailureKind::Timeout));

        assert!(Response::Timeout.retryable());
        assert!(Response::Failed.retryable());

        let oversized = Response::Oversized {
            status: 200,
            bytes: 9,
        };
        assert_eq!(oversized.kind(), Some(FailureKind::Oversized));
        assert_eq!(oversized.status(), Some(200));
        assert_eq!(oversized.bytes(), 9);
        assert!(
            !oversized.retryable(),
            "the same question would hit the same cap"
        );

        let parse = Response::Parse {
            status: 200,
            bytes: 3,
        };
        assert_eq!(parse.kind(), Some(FailureKind::Parse));
        assert!(!parse.retryable());

        let truncated = Response::Truncated {
            status: 200,
            bytes: 5,
        };
        assert_eq!(truncated.kind(), Some(FailureKind::Truncated));
        assert!(!truncated.retryable());

        assert!(FailureKind::Timeout.transient());
        assert!(FailureKind::RateLimited.transient());
        assert!(!FailureKind::Oversized.transient());
        assert!(!FailureKind::Unavailable.transient());
    }

    /// The backoff between attempts must abandon as soon as the request is
    /// obsolete: a skipped track cannot wait out the whole pause.
    #[test]
    fn a_backoff_sleep_is_cancelled_by_an_obsolete_request() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let flag = Arc::new(AtomicBool::new(false));
        let setter = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            setter.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let finished =
            sleep_cancellable(Duration::from_millis(750), &|| flag.load(Ordering::Acquire));
        assert!(!finished, "an obsolete wait reports that it gave up");
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "the sleep was not sliced: {:?}",
            started.elapsed()
        );

        // Already obsolete: no sleep at all.
        let started = Instant::now();
        assert!(!sleep_cancellable(Duration::from_millis(750), &|| true));
        assert!(started.elapsed() < Duration::from_millis(100));

        // A short wait that nobody cancels runs to its end and says so.
        assert!(sleep_cancellable(Duration::from_millis(30), &|| false));
    }

    /// A 404 is a served answer: the same question would come back identical,
    /// so it is never retried. A timeout or a 5xx is transient and is.
    #[test]
    fn only_transient_responses_are_worth_retrying() {
        assert!(!Response::Error(404).retryable());
        assert!(!Response::Error(400).retryable());
        assert!(!Response::Error(429).retryable());
        assert!(Response::Error(503).retryable());
        assert!(Response::Timeout.retryable());
        assert!(Response::Failed.retryable());
        assert!(!Response::Ok("[]".into()).retryable());
    }

    /// The body is classified before anything is parsed: a capped, cut-short
    /// or non-UTF-8 document is never handed on as if it were an answer.
    #[test]
    fn a_body_is_classified_before_it_is_parsed() {
        assert_eq!(
            body_response(200, b"[]".to_vec(), BodyEnd::Complete),
            Response::Ok("[]".into())
        );
        // Half a document is not an answer.
        assert_eq!(
            body_response(200, b"[{\"a\":".to_vec(), BodyEnd::Truncated),
            Response::Truncated {
                status: 200,
                bytes: 6
            }
        );
        // Over the cap keeps its status and size.
        assert_eq!(
            body_response(200, b"xxxx".to_vec(), BodyEnd::Oversized),
            Response::Oversized {
                status: 200,
                bytes: 4
            }
        );
        // Invalid UTF-8 is a parse failure, not "no lyrics".
        assert_eq!(
            body_response(200, vec![0xff, 0xfe], BodyEnd::Complete),
            Response::Parse {
                status: 200,
                bytes: 2
            }
        );
        // An empty 2xx has nothing to parse either.
        assert_eq!(
            body_response(200, Vec::new(), BodyEnd::Complete),
            Response::Parse {
                status: 200,
                bytes: 0
            }
        );
    }
}
