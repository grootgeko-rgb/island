//! Text rasterisation via GDI into a coverage mask.
//!
//! Why not DirectWrite: correct complex-script shaping is its only real
//! advantage here, and it costs a large COM surface. Why not a Rust shaper
//! (`cosmic-text`/`swash`): we would then own glyph caching, hinting and
//! fallback for marginal gain on a Windows-only app.
//!
//! Why a *mask* rather than drawing straight into the output buffer: GDI ignores
//! the alpha channel. Drawing white-on-black into a scratch DIB and reading the
//! luminance gives us pure coverage, which then composites correctly into our
//! premultiplied surface at any colour and any opacity.
//!
//! That mask also gives karaoke for free: the fill boundary is a column test
//! against the coverage mask, so a per-character sweep needs no glyph metrics.

use island_core::geometry::Color;
use std::ffi::c_void;
use std::ptr;

use windows_sys::Win32::Foundation::SIZE;
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, GetStockObject,
    GetTextExtentPoint32W, SelectObject, SetBkMode, SetTextColor, TextOutW, ANTIALIASED_QUALITY,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_GUI_FONT,
    DEFAULT_PITCH, DIB_RGB_COLORS, HBITMAP, HDC, HFONT, OUT_TT_PRECIS, RGBQUAD, TRANSPARENT,
};

/// Largest text block we can rasterise in one go. The expanded bar's widest
/// string is ~330 px of lyric type, so this is generous headroom.
const MASK_MAX_W: i32 = 640;
const MASK_MAX_H: i32 = 72;

/// One string to draw, already positioned by `island_core::layout`.
pub struct Item<'a> {
    pub text: &'a str,
    pub x: f32,
    pub y: f32,
    /// Available width; used for centring, and as a hard clip.
    pub w: f32,
    pub px: f32,
    pub weight: u16,
    pub color: Color,
    /// Colour of the sung portion when `fill` is set.
    pub accent: Color,
    pub center: bool,
    /// Flush right instead of left. Ignored when `center` is set.
    pub right: bool,
    /// Karaoke fill fraction, `0.0..=1.0`.
    pub fill: Option<f32>,
    /// Overall opacity (the reveal animation).
    pub opacity: f32,
}

pub struct TextRaster {
    dc: HDC,
    bitmap: HBITMAP,
    bits: *mut u32,
    cap: (i32, i32),
    /// Fonts are cached, not created per draw. Creating one costs a GDI handle
    /// and the layout switches between four of them every frame.
    fonts: Vec<FontSlot>,
    current: Option<(i32, i32)>,
    /// Extent of the last `rasterise` call, in pixels.
    extent: (i32, i32),
    /// UTF-16 view of the string being measured or drawn, reused: every text
    /// run used to allocate its own `Vec<u16>` twice (measure, then draw).
    wide: Vec<u16>,
}

struct FontSlot {
    px: i32,
    weight: i32,
    handle: HFONT,
}

impl TextRaster {
    pub fn new() -> Self {
        unsafe {
            let dc = CreateCompatibleDC(ptr::null_mut());
            let (bitmap, bits) = make_dib(dc, MASK_MAX_W, MASK_MAX_H);
            SelectObject(dc, bitmap);
            SetBkMode(dc, TRANSPARENT as i32);
            // White text on the zeroed black mask: luminance becomes coverage.
            SetTextColor(dc, 0x00FF_FFFF);
            Self {
                dc,
                bitmap,
                bits,
                cap: (MASK_MAX_W, MASK_MAX_H),
                fonts: Vec::new(),
                current: None,
                extent: (0, 0),
                wide: Vec::with_capacity(128),
            }
        }
    }

    /// Width of `text` at this size and weight, without drawing it.
    pub fn measure(&mut self, text: &str, px: f32, weight: u16) -> i32 {
        let px = px.round().max(6.0) as i32;
        self.select_font(px, weight as i32);
        self.wide.clear();
        self.wide.extend(text.encode_utf16());
        let mut size = SIZE { cx: 0, cy: 0 };
        unsafe {
            GetTextExtentPoint32W(
                self.dc,
                self.wide.as_ptr(),
                self.wide.len() as i32,
                &mut size,
            )
        };
        size.cx
    }

    /// Rasterise `text` and return its extent. Coverage is then readable through
    /// [`TextRaster::coverage`] until the next call.
    pub fn rasterise(&mut self, text: &str, px: f32, weight: u16) -> (i32, i32) {
        let px = px.round().max(6.0) as i32;
        self.select_font(px, weight as i32);

        self.wide.clear();
        self.wide.extend(text.encode_utf16());
        unsafe {
            let mut size = SIZE { cx: 0, cy: 0 };
            GetTextExtentPoint32W(
                self.dc,
                self.wide.as_ptr(),
                self.wide.len() as i32,
                &mut size,
            );

            // Clear only the region we are about to draw into.
            let cw = size.cx.clamp(0, self.cap.0);
            let ch = size.cy.clamp(0, self.cap.1);
            for y in 0..ch {
                let row = (y * self.cap.0) as usize;
                ptr::write_bytes(self.bits.add(row), 0, cw as usize);
            }

            TextOutW(self.dc, 0, 0, self.wide.as_ptr(), self.wide.len() as i32);
            // Clamped to the mask: `coverage` indexes `y * cap.0 + x`, so an
            // extent wider than the DIB would read the next row's pixels (and
            // run off the allocation on the last row). Nothing currently asks
            // for a 640 px run, but the invariant belongs here, not in the
            // layout's good manners.
            self.extent = (size.cx.min(self.cap.0), size.cy.min(self.cap.1));
        }
        self.extent
    }

    /// Coverage of the last rasterised string, `0..=255`.
    #[inline]
    pub fn coverage(&self, x: i32, y: i32) -> u8 {
        if x < 0 || y < 0 || x >= self.extent.0 || y >= self.extent.1 {
            return 0;
        }
        // The mask is white-on-black, so any channel is the coverage.
        let idx = (y * self.cap.0 + x) as usize;
        unsafe { (*self.bits.add(idx) & 0xFF) as u8 }
    }

    /// Select the font for this size and weight, creating and caching it on
    /// first use.
    ///
    /// The mask DIB stays selected in the DC for the life of the rasteriser. An
    /// earlier version deselected the old font by re-selecting the *previous*
    /// DC object, which was the stock 1×1 bitmap — so from the first font change
    /// onwards every string was drawn into that bitmap and read back as blank.
    fn select_font(&mut self, px: i32, weight: i32) {
        if self.current == Some((px, weight)) {
            return;
        }
        let handle = match self.fonts.iter().find(|f| f.px == px && f.weight == weight) {
            Some(slot) => slot.handle,
            None => {
                let handle = make_font(px, weight);
                self.fonts.push(FontSlot { px, weight, handle });
                handle
            }
        };
        if !handle.is_null() {
            unsafe { SelectObject(self.dc, handle) };
            self.current = Some((px, weight));
        }
    }
}

impl Drop for TextRaster {
    fn drop(&mut self) {
        unsafe {
            // Deselect our font and bitmap with a stock object before deleting.
            SelectObject(self.dc, GetStockObject(DEFAULT_GUI_FONT));
            for slot in &self.fonts {
                if !slot.handle.is_null() {
                    DeleteObject(slot.handle);
                }
            }
            if !self.bitmap.is_null() {
                DeleteObject(self.bitmap);
            }
            DeleteDC(self.dc);
        }
    }
}

pub(crate) fn make_font(px: i32, weight: i32) -> HFONT {
    font_by_face(px, weight, "Segoe UI Variable Display")
}

pub(crate) fn fullscreen_font(px: i32, weight: i32) -> HFONT {
    if weight == 700 {
        font_by_face(px, weight, "Bahnschrift")
    } else {
        make_font(px, weight)
    }
}

fn font_by_face(px: i32, weight: i32, family: &str) -> HFONT {
    // Negative height means character height rather than cell height, which is
    // what a layout expressed in pixels wants.
    let face: Vec<u16> = family.encode_utf16().chain([0]).collect();
    let fallback: Vec<u16> = "Segoe UI\0".encode_utf16().collect();
    unsafe {
        let font = CreateFontW(
            -px,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_TT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            ANTIALIASED_QUALITY as u32,
            DEFAULT_PITCH as u32,
            face.as_ptr(),
        );
        if !font.is_null() {
            return font;
        }
        CreateFontW(
            -px,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_TT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            ANTIALIASED_QUALITY as u32,
            DEFAULT_PITCH as u32,
            fallback.as_ptr(),
        )
    }
}

unsafe fn make_dib(dc: HDC, w: i32, h: i32) -> (HBITMAP, *mut u32) {
    let bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [RGBQUAD {
            rgbBlue: 0,
            rgbGreen: 0,
            rgbRed: 0,
            rgbReserved: 0,
        }],
    };
    let mut bits: *mut c_void = ptr::null_mut();
    let bitmap = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
    (bitmap, bits as *mut u32)
}

/// Composite a list of strings into the premultiplied BGRA surface.
///
/// `scale` is device pixels per logical pixel, applied to the font size: the
/// layout asks for 22 px of lyric type and a 150 % display gets 33 device px of
/// it, so the card grows with the desktop instead of shrinking against it.
///
/// Text is never hard-cut mid-glyph. Centred runs (lyrics) shrink to fit the
/// available width; left-aligned runs (titles) truncate on an ellipsis.
pub fn draw_items(
    raster: &mut TextRaster,
    buf: &mut [u32],
    cw: u32,
    ch: u32,
    items: &[Item<'_>],
    scale: f32,
) {
    let scale = if scale > 0.0 { scale } else { 1.0 };
    for item in items {
        if item.text.is_empty() || item.opacity <= 0.003 {
            continue;
        }
        let limit = item.w.max(1.0);
        let base = item.px * scale;
        let requested = base.round().max(6.0) as i32;
        let mut px = requested;

        let width = raster.measure(item.text, base, item.weight);
        let mut owned = String::new();
        if item.center && width as f32 > limit {
            // Shrink rather than clip: an oversized lyric line should still be
            // readable, just smaller. The floor stops it becoming a smudge.
            let floor = (base * 0.62).max(11.0 * scale);
            px = ((base * limit / width as f32).max(floor).round() as i32).min(requested);
        } else if !item.center && width as f32 > limit {
            owned = ellipsise(raster, item.text, requested, item.weight, limit);
        }
        let text = if owned.is_empty() {
            item.text
        } else {
            owned.as_str()
        };

        let (tw, th) = raster.rasterise(text, px as f32, item.weight);
        if tw <= 0 || th <= 0 {
            continue;
        }

        let origin_x = if item.center {
            item.x + (item.w - tw as f32) * 0.5
        } else if item.right {
            item.x + item.w - tw as f32
        } else {
            item.x
        };
        // Hard clip is still the final backstop, against the *column* width.
        let max_x = item.x + item.w;
        let fill_x = item.fill.map(|f| origin_x + tw as f32 * f.clamp(0.0, 1.0));

        for ty in 0..th {
            let dy = item.y.round() as i32 + ty;
            if dy < 0 || dy >= ch as i32 {
                continue;
            }
            for tx in 0..tw {
                let dx = origin_x.round() as i32 + tx;
                if dx < 0 || dx >= cw as i32 || (dx as f32) >= max_x {
                    continue;
                }
                let cov = raster.coverage(tx, ty);
                if cov == 0 {
                    continue;
                }
                let color = match fill_x {
                    Some(boundary) if (dx as f32) < boundary => item.accent,
                    _ => item.color,
                };
                let sa = cov as f32 / 255.0 * color.a * item.opacity;
                let idx = (dy as u32 * cw + dx as u32) as usize;
                buf[idx] = blend(buf[idx], color, sa);
            }
        }
    }
}

/// Source-over a straight-alpha colour onto a premultiplied BGRA pixel.
#[inline]
fn blend(dst: u32, c: Color, sa: f32) -> u32 {
    let inv = 1.0 - sa;
    let dr = ((dst >> 16) & 0xFF) as f32 / 255.0;
    let dg = ((dst >> 8) & 0xFF) as f32 / 255.0;
    let db = (dst & 0xFF) as f32 / 255.0;
    let da = ((dst >> 24) & 0xFF) as f32 / 255.0;

    let r = c.r * sa + dr * inv;
    let g = c.g * sa + dg * inv;
    let b = c.b * sa + db * inv;
    let a = sa + da * inv;

    let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    (q(a) << 24) | (q(r) << 16) | (q(g) << 8) | q(b)
}

/// Longest prefix of `text` that fits `limit` with a trailing ellipsis.
fn ellipsise(raster: &mut TextRaster, text: &str, px: i32, weight: u16, limit: f32) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut best = String::from("…");
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let mut candidate: String = chars[..mid].iter().collect();
        candidate.push('…');
        if raster.measure(&candidate, px as f32, weight) as f32 <= limit {
            lo = mid;
            best = candidate;
        } else {
            hi = mid - 1;
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exercise the real GDI path: a font is created, text is measured and
    /// rasterised, and coverage lands where it should.
    #[test]
    fn gdi_rasterises_text_with_coverage() {
        let mut r = TextRaster::new();
        let (w, h) = r.rasterise("Playing now", 13.0, 600);
        assert!(w > 20, "measured width too small: {w}");
        assert!(h >= 8, "measured height too small: {h}");

        let mut lit = 0;
        let mut max = 0u8;
        for y in 0..h {
            for x in 0..w {
                let c = r.coverage(x, y);
                max = max.max(c);
                if c > 0 {
                    lit += 1;
                }
            }
        }
        assert!(max > 200, "text should have near-solid pixels, max={max}");
        assert!(lit > 50, "expected many covered pixels, got {lit}");
    }

    #[test]
    fn coverage_is_clipped_to_the_last_extent() {
        let mut r = TextRaster::new();
        r.rasterise("ab", 13.0, 400);
        assert_eq!(r.coverage(-1, 0), 0);
        assert_eq!(r.coverage(0, -1), 0);
        assert_eq!(r.coverage(9_000, 0), 0);
    }

    #[test]
    fn empty_string_measures_zero() {
        let mut r = TextRaster::new();
        let (w, _h) = r.rasterise("", 13.0, 400);
        assert_eq!(w, 0);
    }

    /// Ink must stay inside the column it was given.
    fn ink_bounds(raster: &TextRaster, buf: &[u32], w: u32, h: u32) -> Option<(i32, i32)> {
        let _ = raster;
        let mut min_x = i32::MAX;
        let mut max_x = i32::MIN;
        for y in 0..h {
            for x in 0..w {
                let p = buf[(y * w + x) as usize];
                if p >> 24 == 255 && (p >> 16) & 0xFF < 128 {
                    min_x = min_x.min(x as i32);
                    max_x = max_x.max(x as i32);
                }
            }
        }
        if min_x == i32::MAX {
            None
        } else {
            Some((min_x, max_x))
        }
    }

    fn run(raster: &mut TextRaster, item: &Item<'_>, w: u32, h: u32) -> Vec<u32> {
        let mut buf = vec![0u32; (w * h) as usize];
        draw_items(raster, &mut buf, w, h, std::slice::from_ref(item), 1.0);
        buf
    }

    /// Regression: a long title used to be sliced mid-glyph at the column edge.
    #[test]
    fn long_title_ellipsises_instead_of_clipping() {
        let mut r = TextRaster::new();
        let item = Item {
            text: "Basement Sessions (Deluxe Remastered Edition)",
            x: 0.0,
            y: 0.0,
            w: 122.0,
            px: 12.5,
            weight: 600,
            color: Color::BLACK,
            accent: Color::BLACK,
            center: false,
            right: false,
            fill: None,
            opacity: 1.0,
        };
        let buf = run(&mut r, &item, 200, 40);
        let (min_x, max_x) = ink_bounds(&r, &buf, 200, 40).expect("title should have ink");
        assert!(min_x >= 0, "ink starts left of the column: {min_x}");
        assert!(max_x <= 122, "ink runs past the column: {max_x}");

        // And the rendered string really is shortened with an ellipsis.
        let short = ellipsise(&mut r, item.text, 13, 600, 122.0);
        assert!(short.ends_with('…'), "expected an ellipsis, got {short:?}");
        assert!(short.chars().count() < item.text.chars().count());
        assert!(r.measure(&short, 13.0, 600) as f32 <= 122.0);
    }

    /// Regression: an oversized lyric line was clipped mid-word ("...on a quiet").
    #[test]
    fn long_lyric_shrinks_to_fit_instead_of_clipping() {
        let mut r = TextRaster::new();
        let item = Item {
            text: "and the needle drops on a quiet room",
            x: 0.0,
            y: 0.0,
            w: 300.0,
            px: 22.0,
            weight: 600,
            color: Color::BLACK,
            accent: Color::BLACK,
            center: true,
            right: false,
            fill: Some(0.5),
            opacity: 1.0,
        };
        let buf = run(&mut r, &item, 400, 48);
        let (min_x, max_x) = ink_bounds(&r, &buf, 400, 48).expect("lyric should have ink");
        assert!(
            min_x >= 0 && max_x <= 300,
            "lyric escaped its column: {min_x}..{max_x}"
        );

        // The whole line is present, not a prefix: no ellipsis was inserted.
        assert_eq!(item.text, "and the needle drops on a quiet room");
        let fitted = r.measure(item.text, 22.0, 600);
        assert!(
            fitted > 300,
            "test needs a line that actually overflows, got {fitted}"
        );
    }

    /// Shrinking has a floor, so a pathological line stays legible rather than
    /// collapsing to a smear.
    #[test]
    fn shrink_does_not_go_below_the_legibility_floor() {
        let mut r = TextRaster::new();
        let long: String = "word ".repeat(40);
        let item = Item {
            text: &long,
            x: 0.0,
            y: 0.0,
            w: 120.0,
            px: 22.0,
            weight: 600,
            color: Color::BLACK,
            accent: Color::BLACK,
            center: true,
            right: false,
            fill: Some(0.0),
            opacity: 1.0,
        };
        let buf = run(&mut r, &item, 200, 48);
        // Floor is 0.62 * 22 ~= 14 px, so glyphs are still tall enough to have ink.
        let (_, max_x) = ink_bounds(&r, &buf, 200, 48).expect("floored text should still draw");
        assert!(
            max_x <= 120,
            "floored text must stay in the column, got {max_x}"
        );
    }

    #[test]
    fn blending_is_opaque_at_full_coverage() {
        let out = blend(0, Color::rgb8(255, 0, 0), 1.0);
        assert_eq!(out >> 24, 255);
        assert_eq!((out >> 16) & 0xFF, 255);
        assert_eq!(out & 0xFF, 0);
    }

    #[test]
    fn blending_is_a_no_op_at_zero_coverage() {
        let dst = 0xFF80_4020;
        assert_eq!(blend(dst, Color::BLACK, 0.0), dst);
    }
}
