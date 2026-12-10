//! The island's only network call: a blocking HTTPS GET over WinHTTP.
//!
//! WinHTTP ships with Windows and validates against the system certificate
//! store, so the binary carries no TLS stack and no async runtime. The call
//! blocks, and is only ever made from the lyrics worker thread — never from
//! the paint thread, where a slow DNS lookup would show up as a frozen card.

use std::ffi::c_void;
use std::ptr;
use windows_sys::Win32::Networking::WinHttp::{
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
    WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetTimeouts,
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE,
};

/// No lyric document is anywhere near this big; the cap stops a broken or
/// hostile server from growing the working set.
const MAX_BODY: usize = 512 * 1024;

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

/// Blocking GET. Returns the body only for a clean, complete read.
pub fn get(url: &str, timeout_ms: i32) -> Option<String> {
    let (host, port, target) = split_url(url)?;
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
            return None;
        }
        WinHttpSetTimeouts(session, timeout_ms, timeout_ms, timeout_ms, timeout_ms);

        let connect = WinHttpConnect(session, host_w.as_ptr(), port, 0);
        if connect.is_null() {
            WinHttpCloseHandle(session);
            return None;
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
            return None;
        }

        let body = read_all(request, headers.as_ptr(), (headers.len() - 1) as u32);
        WinHttpCloseHandle(request);
        WinHttpCloseHandle(connect);
        WinHttpCloseHandle(session);
        body
    }
}

unsafe fn read_all(request: *mut c_void, headers: *const u16, header_len: u32) -> Option<String> {
    if WinHttpSendRequest(request, headers, header_len, ptr::null(), 0, 0, 0) == 0 {
        return None;
    }
    if WinHttpReceiveResponse(request, ptr::null_mut()) == 0 {
        return None;
    }
    let mut body: Vec<u8> = Vec::new();
    loop {
        let mut available: u32 = 0;
        if WinHttpQueryDataAvailable(request, &mut available) == 0 || available == 0 {
            break;
        }
        if body.len() >= MAX_BODY {
            break;
        }
        let want = available.min(64 * 1024);
        let mut chunk = vec![0u8; want as usize];
        let mut read: u32 = 0;
        if WinHttpReadData(request, chunk.as_mut_ptr() as *mut c_void, want, &mut read) == 0
            || read == 0
        {
            break;
        }
        body.extend_from_slice(&chunk[..read as usize]);
    }
    if body.is_empty() {
        None
    } else {
        String::from_utf8(body).ok()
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
}
