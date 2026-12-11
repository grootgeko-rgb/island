//! Tray icon and its menu. A widget with no window chrome hides itself by
//! design, so the tray is the one place that is always reachable: show it,
//! pause it, make it start with Windows, or quit it.

use island_core::geometry::{Color, Radii, Rect};
use std::ptr;
use windows_sys::Win32::Foundation::{HWND, LPARAM, POINT};
use windows_sys::Win32::Graphics::Gdi::{
    CreateBitmap, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    GetSystemMetrics, LoadIconW, PostMessageW, SetForegroundWindow, TrackPopupMenu, HICON,
    ICONINFO, IDI_APPLICATION, MF_CHECKED, MF_SEPARATOR, MF_STRING, SM_CXSMICON, TPM_NONOTIFY,
    TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
};

/// The message the tray sends back to the island window.
pub const WM_TRAY: u32 = WM_APP + 1;
pub const TRAY_ID: u32 = 1;

pub const CMD_TOGGLE: usize = 1;
pub const CMD_PLAY: usize = 2;
pub const CMD_AUTOSTART: usize = 3;
pub const CMD_QUIT: usize = 4;
pub const CMD_LYRIC_EARLIER: usize = 5;
pub const CMD_LYRIC_LATER: usize = 6;
pub const CMD_LYRIC_RESET: usize = 7;
pub const CMD_LYRIC_REFRESH: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    LeftClick,
    RightClick,
    None,
}

/// A tray callback carries the mouse message in the low word of `lparam`.
pub fn event(lparam: LPARAM) -> Event {
    match (lparam & 0xFFFF) as u32 {
        WM_LBUTTONUP => Event::LeftClick,
        WM_RBUTTONUP => Event::RightClick,
        _ => Event::None,
    }
}

/// Copy a UTF-16 string into a fixed tray field, always NUL-terminated.
fn put(field: &mut [u16], text: &str) {
    let last = field.len().saturating_sub(1);
    let mut n = 0;
    for unit in text.encode_utf16() {
        if n == last {
            break;
        }
        field[n] = unit;
        n += 1;
    }
    if let Some(slot) = field.get_mut(n) {
        *slot = 0;
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The tray mark: the island's own silhouette in miniature, a dark rounded
/// square with three accent bars. Drawn at the size Windows asks for rather
/// than scaled down from one bitmap, so it stays crisp at 125 % and 150 %.
pub fn icon_pixels(n: u32) -> Vec<u32> {
    let mut buf = vec![0u32; (n * n) as usize];
    let s = n as f32;
    let pad = s * 0.07;
    let body = Rect::new(pad, pad, s - pad * 2.0, s - pad * 2.0);
    crate::render::fill_round(
        &mut buf,
        n,
        n,
        body,
        Radii::all(s * 0.26),
        Color::rgb8(0x12, 0x12, 0x16),
        1.0,
    );

    let levels = [0.42f32, 0.86, 0.58];
    let bar_w = (s * 0.145).max(1.0);
    let gap = (s * 0.075).max(0.5);
    let mut x = (s - (bar_w * 3.0 + gap * 2.0)) * 0.5;
    for level in levels {
        let bh = (s * 0.60 * level).max(1.5);
        crate::render::fill_round(
            &mut buf,
            n,
            n,
            Rect::new(x, (s - bh) * 0.5, bar_w, bh),
            Radii::all(bar_w * 0.5),
            island_core::theme::default_accent(),
            1.0,
        );
        x += bar_w + gap;
    }
    buf
}

/// Turn those pixels into an icon handle Windows can show.
fn make_icon(n: u32) -> Option<HICON> {
    let pixels = icon_pixels(n);
    unsafe {
        let dc = CreateCompatibleDC(ptr::null_mut());
        if dc.is_null() {
            return None;
        }
        let mut info: BITMAPINFO = std::mem::zeroed();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = n as i32;
        // Negative height: rows are stored top-down, matching the surface.
        info.bmiHeader.biHeight = -(n as i32);
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB;
        let mut bits: *mut std::ffi::c_void = ptr::null_mut();
        let color = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
        if color.is_null() || bits.is_null() {
            DeleteDC(dc);
            return None;
        }
        ptr::copy_nonoverlapping(
            pixels.as_ptr() as *const u8,
            bits as *mut u8,
            pixels.len() * 4,
        );
        // All-zero mask: transparency comes from the alpha channel.
        let mask = CreateBitmap(n as i32, n as i32, 1, 1, ptr::null());
        let icon_info = ICONINFO {
            fIcon: 1,
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        };
        let icon = CreateIconIndirect(&icon_info);
        DeleteObject(color as HGDIOBJ);
        DeleteObject(mask as HGDIOBJ);
        DeleteDC(dc);
        (!icon.is_null()).then_some(icon)
    }
}

/// Add the icon. `None` means Windows refused it — worth reporting, not fatal.
/// The returned handle is the drawn icon, and is the caller's to release.
pub fn add(hwnd: HWND, id: u32, tip: &str) -> Option<HICON> {
    let n = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16) as u32;
    let drawn = make_icon(n);
    let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = hwnd;
    data.uID = id;
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    data.uCallbackMessage = WM_TRAY;
    data.hIcon = match drawn {
        Some(icon) => icon,
        None => unsafe { LoadIconW(ptr::null_mut(), IDI_APPLICATION) },
    };
    put(&mut data.szTip, tip);
    if unsafe { Shell_NotifyIconW(NIM_ADD, &data) } == 0 {
        if let Some(icon) = drawn {
            unsafe { DestroyIcon(icon) };
        }
        return None;
    }
    // A drawn icon with no tray to show it in would leak, so the caller gets
    // it back only when the tray accepted the icon.
    drawn
}

pub fn remove(hwnd: HWND, id: u32, icon: Option<HICON>) {
    let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = hwnd;
    data.uID = id;
    unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
    if let Some(icon) = icon {
        unsafe { DestroyIcon(icon) };
    }
}

/// Show the menu at the cursor and return the chosen command. The window is
/// brought forward first so the menu dismisses when the user clicks away —
/// without it the popup can outlive the click that opened it.
pub fn popup(
    hwnd: HWND,
    expanded: bool,
    playing: bool,
    autostart: bool,
    lyric_offset_ms: i64,
) -> Option<usize> {
    unsafe {
        let mut at = POINT { x: 0, y: 0 };
        GetCursorPos(&mut at);
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return None;
        }
        let toggle = wide(if expanded { "Collapse" } else { "Expand" });
        let play = wide(if playing { "Pause" } else { "Play" });
        let start = wide("Start with Windows");
        let earlier = wide("Lyrics earlier  (-100 ms)");
        let later = wide("Lyrics later  (+100 ms)");
        let reset = wide(&format!("Reset lyric offset  (now {lyric_offset_ms:+} ms)"));
        let refresh = wide("Refresh lyrics");
        let quit = wide("Quit");
        let flags = MF_STRING | if autostart { MF_CHECKED } else { 0 };
        AppendMenuW(menu, MF_STRING, CMD_TOGGLE, toggle.as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_PLAY, play.as_ptr());
        AppendMenuW(menu, flags, CMD_AUTOSTART, start.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        AppendMenuW(menu, MF_STRING, CMD_LYRIC_EARLIER, earlier.as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_LYRIC_LATER, later.as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_LYRIC_RESET, reset.as_ptr());
        AppendMenuW(menu, MF_STRING, CMD_LYRIC_REFRESH, refresh.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        AppendMenuW(menu, MF_STRING, CMD_QUIT, quit.as_ptr());

        SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            at.x,
            at.y,
            0,
            hwnd,
            ptr::null(),
        );
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        (cmd != 0).then_some(cmd as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The callback packs a mouse message into the low word; the high word is
    /// the icon id and must not be mistaken for an event.
    #[test]
    fn tray_clicks_decode_from_the_low_word() {
        assert_eq!(event(WM_LBUTTONUP as LPARAM), Event::LeftClick);
        assert_eq!(event(WM_RBUTTONUP as LPARAM), Event::RightClick);
        // Same message with the icon id set in the high word.
        let packed = ((TRAY_ID as LPARAM) << 16) | WM_RBUTTONUP as LPARAM;
        assert_eq!(event(packed), Event::RightClick);
        assert_eq!(event(0x0200), Event::None);
    }

    /// Tips are truncated to fit, and always end in a NUL.
    #[test]
    fn the_tooltip_never_overruns_its_field() {
        let mut field = [0xFFFFu16; 8];
        put(&mut field, "island - music that stays out of the way");
        assert_eq!(field[7], 0, "the field must be terminated");
        assert!(field[..7].iter().all(|c| *c != 0xFFFF));
        put(&mut field, "island");
        assert_eq!(field[6], 0);
    }

    /// The mark has to read at 16 px: a body with three separate accent bars,
    /// and clear corners so it is not a square blob.
    #[test]
    fn the_icon_is_three_bars_on_a_shaped_body() {
        let n = 32;
        let px = icon_pixels(n);
        assert_eq!(px.len(), (n * n) as usize);
        // Corners are outside the rounded square.
        assert_eq!(px[0] >> 24, 0, "top-left corner must be transparent");
        assert_eq!(
            px[(n * n - 1) as usize] >> 24,
            0,
            "bottom-right must be transparent"
        );
        // The mid row crosses all three bars, with gaps between them.
        let y = n / 2;
        let mut runs = 0;
        let mut inside = false;
        for x in 0..n {
            let p = px[(y * n + x) as usize];
            let blue = (p & 0xFF) > 200 && (p >> 16) & 0xFF < 60;
            if blue && !inside {
                runs += 1;
            }
            inside = blue;
        }
        assert_eq!(runs, 3, "expected three bars across the mid row");
        // The body is opaque just inside the left edge of the mid row.
        let body = px[((n / 2) * n + 3) as usize];
        assert!(body >> 24 > 200, "body should be opaque, got {body:#010x}");
    }

    /// Not a test of behaviour: writes the multi-size .ico the exe embeds, from
    /// the same pixels the tray draws. Run once, then `cargo build` picks it up.
    #[test]
    #[ignore]
    fn write_app_icon() {
        let sizes = [16u32, 32, 48, 64];
        let images: Vec<(u32, Vec<u32>)> = sizes.iter().map(|n| (*n, icon_pixels(*n))).collect();
        let mut out: Vec<u8> = Vec::new();
        let count = images.len() as u16;
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        let mut offset = 6 + 16 * images.len() as u32;
        let mut blobs: Vec<Vec<u8>> = Vec::new();
        for (n, px) in &images {
            // BITMAPINFOHEADER + BGRA rows bottom-up + 1bpp AND mask.
            let mask_stride = n.div_ceil(32) * 4;
            let mut blob: Vec<u8> = Vec::new();
            // BITMAPINFOHEADER: biPlanes and biBitCount are 16-bit, not 32.
            blob.extend_from_slice(&40u32.to_le_bytes());
            blob.extend_from_slice(&n.to_le_bytes());
            blob.extend_from_slice(&(n * 2).to_le_bytes());
            blob.extend_from_slice(&1u16.to_le_bytes());
            blob.extend_from_slice(&32u16.to_le_bytes());
            blob.extend_from_slice(&0u32.to_le_bytes());
            blob.extend_from_slice(&(n * n * 4).to_le_bytes());
            for _ in 0..4 {
                blob.extend_from_slice(&0u32.to_le_bytes());
            }
            for y in (0..*n).rev() {
                for x in 0..*n {
                    blob.extend_from_slice(&px[(y * n + x) as usize].to_le_bytes());
                }
            }
            blob.resize(blob.len() + mask_stride as usize * *n as usize, 0);
            out.extend_from_slice(&(*n as u8).to_le_bytes());
            out.extend_from_slice(&(*n as u8).to_le_bytes());
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&32u16.to_le_bytes());
            out.extend_from_slice(&(blob.len() as u32).to_le_bytes());
            out.extend_from_slice(&offset.to_le_bytes());
            offset += blob.len() as u32;
            blobs.push(blob);
        }
        for blob in blobs {
            out.extend_from_slice(&blob);
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("island.ico"), out).unwrap();
    }
    #[test]
    fn menu_commands_are_distinct() {
        let ids = [
            CMD_TOGGLE,
            CMD_PLAY,
            CMD_AUTOSTART,
            CMD_QUIT,
            CMD_LYRIC_EARLIER,
            CMD_LYRIC_LATER,
            CMD_LYRIC_RESET,
            CMD_LYRIC_REFRESH,
        ];
        for (i, a) in ids.iter().enumerate() {
            for b in &ids[i + 1..] {
                assert_ne!(a, b);
            }
        }
    }
}
