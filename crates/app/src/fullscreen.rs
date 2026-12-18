//! The fullscreen kinetic lyric surface.
//!
//! The island is a 760x180 card: enough for one line, not for motion. This is a
//! separate, opaque, *activatable* window that covers the screen while it is
//! open. It paints through GDI into a full-screen DIB and blits once per frame;
//! the band keeps its own layered, alpha-blended path untouched.
//!
//! Everything that decides *what* to show lives in `island_core::motion`: the
//! plane layout, the camera and the position → unit selection. This module only
//! turns that into pixels, which keeps the parts that can be wrong testable
//! headless.
//!
//! Colours are blended against the flat background by hand because the surface
//! is opaque: GDI text has no per-draw alpha, but over a known background a
//! shade is exactly the same thing.

use island_core::lrc::Lyrics;
use island_core::motion;
use std::ffi::c_void;
use std::ptr;

use windows_sys::Win32::Foundation::{COLORREF, HWND, RECT, SIZE};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreatePen, CreateSolidBrush, DeleteDC, DeleteObject, FillRect,
    GetDC, GetStockObject, GetTextExtentPoint32W, LineTo, MoveToEx, ReleaseDC, SelectObject,
    SetBkMode, SetTextColor, TextOutW, ValidateRect, BLACK_PEN, HBITMAP, HBRUSH, HDC, HFONT,
    HGDIOBJ, HPEN, PS_SOLID, SRCCOPY, TRANSPARENT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClientRect, SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION,
};

/// The surface the motion is drawn on: near-black, the same family as the card.
const BG: (u8, u8, u8) = (0x0b, 0x0b, 0x0e);
/// The fully-lit word.
const INK: (u8, u8, u8) = (0xfa, 0xfa, 0xff);

/// Text is drawn opaque, so an "alpha" is just a blend towards the background.
fn shade(alpha: f32) -> COLORREF {
    let a = alpha.clamp(0.0, 1.0);
    let mix = |f: u8, b: u8| (f as f32 * a + b as f32 * (1.0 - a)).round() as u32;
    mix(INK.0, BG.0) | (mix(INK.1, BG.1) << 8) | (mix(INK.2, BG.2) << 16)
}

fn solid(rgb: (u8, u8, u8)) -> COLORREF {
    rgb.0 as u32 | ((rgb.1 as u32) << 8) | ((rgb.2 as u32) << 16)
}

/// Whether Windows is set to reduce animations. `SPI_GETCLIENTAREAANIMATION`
/// is the shell's own "animation effects" switch, so the fullscreen view
/// follows the same preference the rest of the desktop does.
pub fn reduced_motion() -> bool {
    let mut animations: i32 = 1;
    unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            &mut animations as *mut i32 as *mut c_void,
            0,
        );
    }
    animations == 0
}

struct FontSlot {
    px: i32,
    weight: i32,
    handle: HFONT,
}

/// Owns the fullscreen back buffer and the GDI objects reused every frame.
pub struct Fullscreen {
    dc: HDC,
    bitmap: HBITMAP,
    prev: HGDIOBJ,
    size: (i32, i32),
    fonts: Vec<FontSlot>,
    font: Option<(i32, i32)>,
    /// Trail pens, brightest first.
    pens: Vec<HPEN>,
    bg: HBRUSH,
}

impl Fullscreen {
    pub fn new() -> Self {
        unsafe {
            let dc = CreateCompatibleDC(ptr::null_mut());
            let (bitmap, _) = crate::create_dib(dc, 8, 8);
            let prev = SelectObject(dc, bitmap);
            SetBkMode(dc, TRANSPARENT as i32);
            let bg = CreateSolidBrush(solid(BG));
            let pens = (0..6)
                .map(|step| {
                    let alpha = 0.55 * (1.0 - step as f32 / 6.0) + 0.05;
                    CreatePen(PS_SOLID, 3, shade(alpha))
                })
                .collect();
            Self {
                dc,
                bitmap,
                prev,
                size: (8, 8),
                fonts: Vec::new(),
                font: None,
                pens,
                bg,
            }
        }
    }

    /// The back buffer, reallocated only when the client size changes.
    fn ensure(&mut self, w: i32, h: i32) {
        if self.size == (w, h) {
            return;
        }
        unsafe {
            if !self.bitmap.is_null() {
                SelectObject(self.dc, self.prev);
                DeleteObject(self.bitmap);
            }
            let (bitmap, _) = crate::create_dib(self.dc, w, h);
            self.prev = SelectObject(self.dc, bitmap);
            self.bitmap = bitmap;
        }
        self.size = (w, h);
    }

    fn font(&mut self, px: i32, weight: i32) -> HFONT {
        if let Some(slot) = self.fonts.iter().find(|f| f.px == px && f.weight == weight) {
            return slot.handle;
        }
        let handle = crate::text::make_font(px, weight);
        self.fonts.push(FontSlot { px, weight, handle });
        handle
    }

    fn select_font(&mut self, px: i32, weight: i32) {
        if self.font == Some((px, weight)) {
            return;
        }
        let handle = self.font(px, weight);
        if !handle.is_null() {
            unsafe { SelectObject(self.dc, handle) };
            self.font = Some((px, weight));
        }
    }

    fn measure(&mut self, text: &str, px: i32, weight: i32) -> (i32, i32) {
        self.select_font(px, weight);
        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut size = SIZE { cx: 0, cy: 0 };
        unsafe { GetTextExtentPoint32W(self.dc, wide.as_ptr(), wide.len() as i32, &mut size) };
        (size.cx, size.cy)
    }

    /// Draw one run. `x` is the anchor, `y` the vertical centre.
    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        text: &str,
        x: f32,
        y: f32,
        px: f32,
        weight: i32,
        color: COLORREF,
        center: bool,
    ) {
        if text.is_empty() {
            return;
        }
        let px = px.round().max(8.0) as i32;
        let (tw, th) = self.measure(text, px, weight);
        let x = if center { x - tw as f32 * 0.5 } else { x };
        let y = y - th as f32 * 0.5;
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            SetTextColor(self.dc, color);
            TextOutW(
                self.dc,
                x.round() as i32,
                y.round() as i32,
                wide.as_ptr(),
                wide.len() as i32,
            );
        }
    }

    /// Draw one plane unit at its camera-relative position.
    #[allow(clippy::too_many_arguments)]
    fn draw_unit(
        &mut self,
        track: &motion::Track,
        lyrics: &Lyrics,
        index: usize,
        cam: motion::Camera,
        cx: f32,
        cy: f32,
        base_px: f32,
        screen_w: i32,
        alpha: f32,
    ) {
        let (px, py) = motion::plane_point(index);
        let sx = cx + (px - cam.x);
        let sy = cy + (py - cam.y);
        // Cull before rasterising: the ribbon runs off screen within a verse.
        if sx < -screen_w as f32 * 0.5 || sx > screen_w as f32 * 1.5 || sy < -cy || sy > cy * 3.0 {
            return;
        }
        let text = track.text(index, lyrics);
        if text.is_empty() {
            return;
        }
        // Shrink an oversized word rather than clipping it. Measured at the
        // nominal size, then scaled: the same rule the band uses for lyrics.
        let (tw, _) = self.measure(text, base_px.round() as i32, 700);
        let limit = screen_w as f32 * 0.8;
        let scale = if tw as f32 > limit {
            limit / tw as f32
        } else {
            1.0
        };
        self.draw(
            text,
            sx,
            sy,
            (base_px * scale).max(18.0),
            700,
            shade(alpha),
            true,
        );
    }

    /// The light trail: the camera's own path from the previous point to the
    /// current one, drawn as a fading comet tail under the arriving word.
    ///
    /// Chosen over the type echo (needs outlined text, which the GDI path does
    /// not have without a second font pass) and the speed lines (radial strokes
    /// read as decoration rather than direction). The trail *is* the camera
    /// move, so a forward and a backward seek look different for free.
    fn trail(&mut self, index: usize, cam: motion::Camera, cx: f32, cy: f32) {
        let (pax, pay) = motion::plane_point(index - 1);
        let (pbx, pby) = motion::plane_point(index);
        let (x0, y0) = (cx + pax - cam.x, cy + pay - cam.y);
        let (x1, y1) = (cx + pbx - cam.x, cy + pby - cam.y);
        let (dx, dy) = (x1 - x0, y1 - y0);
        let len = (dx * dx + dy * dy).sqrt().max(1.0);
        // Bow the path sideways so it reads as a stroke, not a ruler.
        let (mx, my) = (
            (x0 + x1) * 0.5 - dy / len * 70.0,
            (y0 + y1) * 0.5 + dx / len * 70.0,
        );
        let mut last = (x0, y0);
        const STEPS: usize = 18;
        for k in 1..=STEPS {
            let t = k as f32 / STEPS as f32;
            let it = 1.0 - t;
            let x = it * it * x0 + 2.0 * it * t * mx + t * t * x1;
            let y = it * it * y0 + 2.0 * it * t * my + t * t * y1;
            // Brightest at the head, fading into the tail.
            let pen = self.pens[((1.0 - t) * (self.pens.len() - 1) as f32) as usize];
            unsafe {
                SelectObject(self.dc, pen);
                MoveToEx(self.dc, last.0 as i32, last.1 as i32, ptr::null_mut());
                LineTo(self.dc, x as i32, y as i32);
            }
            last = (x, y);
        }
    }

    /// Truncate `text` on an ellipsis so it cannot run into the Esc hint.
    fn fit(&mut self, text: &str, px: i32, max_w: f32) -> String {
        if self.measure(text, px, 400).0 as f32 <= max_w {
            return text.to_string();
        }
        let mut out = String::new();
        for ch in text.chars() {
            let mut probe = out.clone();
            probe.push(ch);
            probe.push('…');
            if self.measure(&probe, px, 400).0 as f32 > max_w {
                break;
            }
            out.push(ch);
        }
        out.push('…');
        out
    }

    /// Free the back buffer. Called when fullscreen closes: the surface is
    /// transient, and an 8 MB DIB parked for the rest of the process would be a
    /// footprint regression for a feature that is not even on screen.
    pub fn release(&mut self) {
        if !self.bitmap.is_null() {
            unsafe {
                SelectObject(self.dc, self.prev);
                DeleteObject(self.bitmap);
            }
            self.bitmap = ptr::null_mut();
        }
        self.size = (0, 0);
    }

    /// Paint one frame. Returns whether the camera is still travelling, so the
    /// caller can keep the frame timer fast until it settles.
    pub fn paint(
        &mut self,
        hwnd: HWND,
        lyrics: Option<&Lyrics>,
        at_ms: u64,
        reduced: bool,
        title: &str,
    ) -> bool {
        let mut rc: RECT = unsafe { std::mem::zeroed() };
        if unsafe { GetClientRect(hwnd, &mut rc) } == 0 {
            return false;
        }
        let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
        if w <= 0 || h <= 0 {
            return false;
        }
        self.ensure(w, h);

        let full = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        unsafe { FillRect(self.dc, &full, self.bg) };

        let (cx, cy) = (w as f32 * 0.5, h as f32 * 0.5);
        let mut travelling = false;
        let mut message = None;

        if let Some(lyrics) = lyrics {
            if !lyrics.is_synced() {
                message = Some("No timed lyrics for this track");
            } else {
                let track = motion::Track::from_lyrics(lyrics);
                if track.is_empty() {
                    message = Some("No lyrics for this track");
                } else {
                    // Before the first line starts, hold on it dimly rather than
                    // showing an empty screen through the intro.
                    let (index, age, started) = match track.active(at_ms) {
                        Some(active) => (active.index, active.age_ms, true),
                        None => (0, motion::TRAVEL_MS, false),
                    };
                    // Reduced motion keeps the word fade but cuts the camera
                    // travel: a cross-fade is the least motion that still says
                    // "this is the next line".
                    let cam = motion::camera(index, if reduced { motion::TRAVEL_MS } else { age });
                    travelling = cam.settled < 1.0;

                    let base = (h as f32 * 0.16).clamp(40.0, 320.0);
                    // Depth: the neighbours on either side, faint.
                    for n in index.saturating_sub(3)..=(index + 3).min(track.len() - 1) {
                        if n == index || (index > 0 && n == index - 1) {
                            continue;
                        }
                        let alpha = if n == index + 1 { 0.10 } else { 0.06 };
                        self.draw_unit(&track, lyrics, n, cam, cx, cy, base, w, alpha);
                    }
                    if index > 0 {
                        self.draw_unit(
                            &track,
                            lyrics,
                            index - 1,
                            cam,
                            cx,
                            cy,
                            base,
                            w,
                            motion::previous_alpha(cam.settled),
                        );
                    }
                    if travelling && !reduced && index > 0 {
                        self.trail(index, cam, cx, cy);
                    }
                    let reveal = if started { motion::reveal(age) } else { 0.22 };
                    self.draw_unit(
                        &track,
                        lyrics,
                        index,
                        cam,
                        cx,
                        cy,
                        base,
                        w,
                        reveal.max(0.02),
                    );
                }
            }
        } else {
            message = Some("No lyrics for this track");
        }

        if let Some(message) = message {
            let px = (h as f32 / 24.0).clamp(18.0, 40.0);
            self.draw(message, cx, cy, px, 400, shade(0.45), true);
        }

        // No chrome on the window; name the track and the way out.
        let chrome = (h / 60).clamp(12, 36) as f32;
        let y = h as f32 - 30.0;
        let title = self.fit(title, chrome as i32, w as f32 - 220.0);
        self.draw(&title, 32.0, y, chrome, 400, shade(0.32), false);
        let (tw, _) = self.measure("Esc  close", chrome as i32, 400);
        self.draw(
            "Esc  close",
            w as f32 - 32.0 - tw as f32,
            y,
            chrome,
            400,
            shade(0.32),
            false,
        );

        unsafe {
            let window = GetDC(hwnd);
            BitBlt(window, 0, 0, w, h, self.dc, 0, 0, SRCCOPY);
            ReleaseDC(hwnd, window);
            // The timer paints outside WM_PAINT; clear the update region so the
            // default paint handler does not run for nothing.
            ValidateRect(hwnd, ptr::null());
        }
        travelling
    }
}

impl Drop for Fullscreen {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, GetStockObject(BLACK_PEN));
            for pen in &self.pens {
                DeleteObject(*pen);
            }
            for slot in &self.fonts {
                if !slot.handle.is_null() {
                    DeleteObject(slot.handle);
                }
            }
            DeleteObject(self.bg);
            if !self.bitmap.is_null() {
                SelectObject(self.dc, self.prev);
                DeleteObject(self.bitmap);
            }
            DeleteDC(self.dc);
        }
    }
}
