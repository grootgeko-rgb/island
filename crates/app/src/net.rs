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
use windows_sys::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
    WinHttpSetTimeouts, WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
};

/// No lyric document is anywhere near this big; the cap stops a broken or
/// hostile server from growing the working set.
const MAX_BODY: usize = 512 * 1024;

/// How many attempts `get` makes before giving up. Two: a request that failed
/// at the socket level fails again immediately, and the lyrics worker must not
/// stall a queued track behind a long retry ladder.
const ATTEMPTS: u32 = 2;

/// What a GET produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    /// A 2xx body. The only outcome that may be parsed as an answer.
    Ok(String),
    /// The server answered, but not with a body: 404 for an unknown track,
    /// 429 when rate limited, 5xx when it is broken. This is an answer even
    /// when it is unwelcome - the server processed the question.
    Error(u32),
    /// No usable answer: no socket, no certificate, no response, or a timeout.
    /// Nothing may be concluded about the track.
    Failed,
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
    /// that says "later", so retrying it only burns the next budget slot.
    pub fn retryable(&self) -> bool {
        match self {
            Response::Ok(_) => false,
            Response::Error(status) => *status >= 500,
            Response::Failed => true,
        }
    }

    /// A short word for diagnostics and cache headers.
    pub fn label(&self) -> String {
        match self {
            Response::Ok(_) => "ok".to_string(),
            Response::Error(status) => format!("http {status}"),
            Response::Failed => "failed".to_string(),
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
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

/// Blocking GET with one bounded retry.
///
/// `timeout_ms` bounds one attempt: connect, send, headers and each read.
/// Before this was wired up a stalled server could hold the worker for as long
/// as the OS wanted to keep the socket open.
pub fn get(url: &str, timeout_ms: i32) -> Response {
    let mut last = Response::Failed;
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            // A short pause keeps a retry from landing on the same overloaded
            // moment without making the worker feel hung.
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        last = get_once(url, timeout_ms);
        if !last.retryable() {
            return last;
        }
    }
    last
}

/// One attempt.
pub fn get_once(url: &str, timeout_ms: i32) -> Response {
    let Some((host, port, target)) = split_url(url) else {
        return Response::Failed;
    };
    const AGENT: &str = "island/0.1 (Windows music island)";
    let agent = wide(AGENT);
    let host_w = wide(&host);
    let verb = wide("GET");
    let target_w = wide(&target);
    // LRCLIB asks clients to identify themselves; WinHTTP sends nothing by default.
    let headers = wide(&format!(
        "User-Agent: {AGENT}\r\nAccept: application/json\r\n"
    ));

    // SAFETY: every handle is checked before use and closed on every path out,
    // and each buffer outlives the call that reads it.
    unsafe {
        let session = WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            ptr::null(),
            ptr::null(),
            0,
        );
        if session.is_null() {
            return Response::Failed;
        }
        WinHttpSetTimeouts(session, timeout_ms, timeout_ms, timeout_ms, timeout_ms);

        let connect = WinHttpConnect(session, host_w.as_ptr(), port, 0);
        if connect.is_null() {
            WinHttpCloseHandle(session);
            return Response::Failed;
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
            WinHttpCloseHandle(connect);
            WinHttpCloseHandle(session);
            return Response::Failed;
        }

        let response = fetch(request, headers.as_ptr(), (headers.len() - 1) as u32);
        WinHttpCloseHandle(request);
        WinHttpCloseHandle(connect);
        WinHttpCloseHandle(session);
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

unsafe fn fetch(request: *mut c_void, headers: *const u16, header_len: u32) -> Response {
    // WinHTTP reports success as non-zero, not as 0.
    if WinHttpSendRequest(request, headers, header_len, ptr::null(), 0, 0, 0) == 0 {
        return Response::Failed;
    }
    if WinHttpReceiveResponse(request, ptr::null_mut()) == 0 {
        return Response::Failed;
    }
    let status = status_code(request);
    if status == 0 {
        return Response::Failed;
    }
    if !(200..300).contains(&status) {
        // The body of an error is a message, not lyrics; never parse it.
        return Response::Error(status);
    }
    let mut body: Vec<u8> = Vec::new();
    let mut complete = true;
    loop {
        let mut available: u32 = 0;
        if WinHttpQueryDataAvailable(request, &mut available) == 0 {
            complete = false;
            break;
        }
        if available == 0 {
            break;
        }
        if body.len() >= MAX_BODY {
            complete = false;
            break;
        }
        let want = available.min(64 * 1024);
        let mut chunk = vec![0u8; want as usize];
        let mut read: u32 = 0;
        if WinHttpReadData(request, chunk.as_mut_ptr() as *mut c_void, want, &mut read) == 0
            || read == 0
        {
            complete = false;
            break;
        }
        body.extend_from_slice(&chunk[..read as usize]);
    }
    // A truncated body is not an answer: half a JSON document parses to a
    // plausible-looking subset of the lyrics, which is worse than nothing.
    if !complete || body.is_empty() {
        return Response::Failed;
    }
    match String::from_utf8(body) {
        Ok(text) => Response::Ok(text),
        Err(_) => Response::Failed,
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
}
