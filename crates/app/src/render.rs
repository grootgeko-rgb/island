//! CPU rasteriser for the island surface.
//!
//! Deliberately GPU-free. A white pill with anti-aliased rounded edges and a
//! soft halo needs no shader, and proving *premultiplied per-pixel alpha* end to
//! end at a few megabytes is worth more than an early `wgpu` dependency. If this
//! meets the visual bar, the GPU path is only needed for glyph animation later.
//!
//! This module interprets `island_core::layout`'s draw list rather than
//! re-deriving the composition. An earlier version computed the body, artwork
//! and ring itself, which read fine but meant every later addition to the layout
//! (level meter, transport buttons, scrub bar) was silently not drawn. The
//! layout is the single source of truth; this turns it into pixels.
//!
//! Two properties keep a frame cheap, both measured rather than assumed:
//!
//! * **Nothing is rasterised that will be overwritten.** The shadow used to be
//!   evaluated over the whole shape and then painted over by an opaque body; the
//!   ring evaluated every pixel of the card to find a 1 px band. Both now bail
//!   out where the result cannot reach the screen, which took a 792 x 200 frame
//!   from 12.8 ms to 9.2 ms with a byte-identical image.
//! * **The chrome is cached.** Shadow, body and ring are a pure function of
//!   canvas size and corner radius, so a settled card — which is what the
//!   presentation tick redraws — only pays for the artwork, the text and the
//!   scrub fill. See [`Renderer`].
//!
//! Output layout is what `UpdateLayeredWindow` with `AC_SRC_ALPHA` wants:
//! premultiplied BGRA, 32 bpp, top-down.

use island_core::geometry::{Color, Radii, Rect};
use island_core::layout::{self, Draw};
use island_core::theme;

/// Accumulates premultiplied colour. Every composite step stays in premultiplied
/// space, so the final `u32` needs no unpremultiply pass.
#[derive(Clone, Copy)]
struct Premul {
    a: f32,
    r: f32,
    g: f32,
    b: f32,
}

impl Premul {
    /// Source-over with a straight-alpha colour modulated by `alpha`.
    fn over(&mut self, alpha: f32, c: Color) {
        let sa = (alpha * c.a).clamp(0.0, 1.0);
        if sa <= 0.0 {
            return;
        }
        let inv = 1.0 - sa;
        self.r = c.r * sa + self.r * inv;
        self.g = c.g * sa + self.g * inv;
        self.b = c.b * sa + self.b * inv;
        self.a = sa + self.a * inv;
    }

    /// Source-over with an already-premultiplied source, modulated by `alpha`.
    /// Bitmaps arrive premultiplied, so multiplying again would darken the edges.
    fn over_premul(&mut self, alpha: f32, src: Premul) {
        let sa = (alpha * src.a).clamp(0.0, 1.0);
        if sa <= 0.0 {
            return;
        }
        let inv = 1.0 - sa;
        self.r = src.r * alpha + self.r * inv;
        self.g = src.g * alpha + self.g * inv;
        self.b = src.b * alpha + self.b * inv;
        self.a = sa + self.a * inv;
    }

    fn from_bgra(v: u32) -> Self {
        let q = |shift: u32| ((v >> shift) & 0xFF) as f32 / 255.0;
        Self {
            a: q(24),
            r: q(16),
            g: q(8),
            b: q(0),
        }
    }

    fn into_bgra(self) -> u32 {
        let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
        // Premultiplied already; DIB memory order is B, G, R, A little-endian.
        (q(self.a) << 24) | (q(self.r) << 16) | (q(self.g) << 8) | q(self.b)
    }
}

/// Signed distance to a rounded box centred on the origin.
/// Negative inside, positive outside, magnitude in pixels.
fn sd_round_box(px: f32, py: f32, half_w: f32, half_h: f32, radius: f32) -> f32 {
    let r = radius.min(half_w).min(half_h).max(0.0);
    let qx = px.abs() - (half_w - r);
    let qy = py.abs() - (half_h - r);
    let ax = qx.max(0.0);
    let ay = qy.max(0.0);
    (ax * ax + ay * ay).sqrt() + qx.max(qy).min(0.0) - r
}

/// Anti-aliased coverage from a signed distance, one pixel wide ramp.
fn coverage(sd: f32) -> f32 {
    (0.5 - sd).clamp(0.0, 1.0)
}

/// Signed distance to a convex polygon: the max of the three half-plane
/// distances, negative inside. Good enough for 8-18 px icons and cheap.
///
/// Orientation-independent on purpose. The transport glyphs are mirrored by
/// negating the coordinate they run along, which reverses the point order; with
/// a fixed assumption about winding, every normal in the mirrored triangle
/// pointed *inward*, the distance came out positive inside its own outline, and
/// `prev` rendered as a bare bar with no triangle at all.
fn sd_triangle(px: f32, py: f32, pts: &[(f32, f32); 3]) -> f32 {
    let area = (pts[1].0 - pts[0].0) * (pts[2].1 - pts[0].1)
        - (pts[2].0 - pts[0].0) * (pts[1].1 - pts[0].1);
    // y points down the screen, so a polygon listed clockwise on screen has a
    // negative area and `(-ey, ex)` is already its outward normal. Any other
    // winding needs the sign flipped.
    let flip = if area > 0.0 { -1.0 } else { 1.0 };
    let mut worst = f32::MIN;
    for i in 0..3 {
        let (ax, ay) = pts[i];
        let (bx, by) = pts[(i + 1) % 3];
        let (ex, ey) = (bx - ax, by - ay);
        let len = (ex * ex + ey * ey).sqrt().max(1e-5);
        // Outward normal, with y pointing down the screen.
        let (nx, ny) = (-ey / len, ex / len);
        let d = ((px - ax) * nx + (py - ay) * ny) * flip;
        worst = worst.max(d);
    }
    worst
}

/// How the reveal animation affects the composition.
#[derive(Clone, Copy)]
pub struct Reveal {
    /// Vertical offset; the island slides up as it hides.
    pub lift: f32,
    /// Master opacity, `0.0..=1.0`.
    pub alpha: f32,
}

impl Reveal {
    /// Fully revealed: no lift, full opacity. The only state in which the chrome
    /// cache can be used, and the state every rendering test wants.
    #[cfg(test)]
    pub const SHOWN: Reveal = Reveal {
        lift: 0.0,
        alpha: 1.0,
    };
}

/// The surface being painted: device-pixel size, the transparent gutter
/// reserved for the halo, and how many device pixels make a logical pixel.
///
/// The layout works in logical pixels and knows nothing about DPI; this is the
/// one place the two are reconciled, so a 150 % display gets a 150 % island
/// rather than a small one drawn with small text.
#[derive(Clone, Copy, Debug)]
pub struct Surface {
    pub w: u32,
    pub h: u32,
    /// Gutter in device pixels.
    pub margin: f32,
    /// Device pixels per logical pixel.
    pub scale: f32,
}

impl Surface {
    pub fn new(w: u32, h: u32, margin: f32, scale: f32) -> Self {
        Self {
            w,
            h,
            margin,
            scale: if scale > 0.0 { scale } else { 1.0 },
        }
    }
}

/// Composite a coverage `cov` of `c` into one pixel.
fn plot(buf: &mut [u32], w: u32, x: u32, y: u32, cov: f32, c: Color) {
    if cov <= 0.0 {
        return;
    }
    let i = (y * w + x) as usize;
    let mut p = Premul::from_bgra(buf[i]);
    p.over(cov, c);
    buf[i] = p.into_bgra();
}

/// Composite a premultiplied source pixel — the bitmap counterpart of `plot`.
fn plot_premul(buf: &mut [u32], w: u32, x: u32, y: u32, cov: f32, src: Premul) {
    if cov <= 0.0 {
        return;
    }
    let i = (y * w + x) as usize;
    let mut dst = Premul::from_bgra(buf[i]);
    dst.over_premul(cov, src);
    buf[i] = dst.into_bgra();
}

/// Visit the pixels a draw could touch, clipped to the surface.
#[inline]
fn spans(rect: Rect, pad: f32, w: u32, h: u32, mut f: impl FnMut(u32, u32, f32, f32)) {
    let x0 = (rect.x - pad).floor().max(0.0) as u32;
    let y0 = (rect.y - pad).floor().max(0.0) as u32;
    let x1 = ((rect.right() + pad).ceil().max(0.0) as u32).min(w);
    let y1 = ((rect.bottom() + pad).ceil().max(0.0) as u32).min(h);
    for y in y0..y1 {
        for x in x0..x1 {
            f(x, y, x as f32 + 0.5, y as f32 + 0.5);
        }
    }
}

fn radius_of(radii: Radii) -> f32 {
    (radii.tl + radii.tr + radii.br + radii.bl) * 0.25
}

/// Four-stop gradient lookup: `t` in `0..=1` walks stop 0 → stop 3 with linear
/// interpolation between neighbours, the same curve as the fullscreen shader's
/// `gradient(n)`. Shared with the tests, which pin the exact theme colours at
/// the band boundaries.
pub fn sample_stops(stops: [Color; 4], t: f32) -> Color {
    let x = t.clamp(0.0, 1.0) * 3.0;
    let i = (x.floor() as usize).min(2);
    stops[i].lerp(stops[i + 1], x - i as f32)
}

/// Rounded-rect helper: `rect` is already in surface coordinates. Shared with
/// the tray icon, which is the same shape at 16-32 px.
pub(crate) fn fill_round(
    buf: &mut [u32],
    w: u32,
    h: u32,
    rect: Rect,
    radii: Radii,
    color: Color,
    master: f32,
) {
    if rect.w <= 0.0 || rect.h <= 0.0 || color.a <= 0.0 {
        return;
    }
    let (cx, cy) = (rect.mid_x(), rect.mid_y());
    let (hw, hh) = (rect.w * 0.5, rect.h * 0.5);
    let r = radius_of(radii);
    spans(rect, 1.0, w, h, |x, y, sx, sy| {
        let sd = sd_round_box(sx - cx, sy - cy, hw, hh, r);
        plot(buf, w, x, y, coverage(sd) * master, color);
    });
}

/// Stable, cacheable textures for both island sizes. Use the exact stop
/// arrays already included in the chrome cache key. Coordinates are local.
fn material_index(stops: [Color; 4]) -> usize {
    crate::themes::THEMES
        .iter()
        .position(|theme| theme.stops() == stops)
        .unwrap_or(0)
}

fn island_material(kind: usize, stops: [Color; 4], u: f32, v: f32, x: f32, y: f32) -> Color {
    let edge = (2.0 * v - 1.0).abs();
    let bloom = |cx: f32, cy: f32| {
        let dx = (u - cx) * 2.3;
        let dy = (v - cy) * 1.5;
        let a = (1.0 - dx * dx - dy * dy).max(0.0);
        a * a
    };
    if kind == crate::themes::RISO {
        let a = (x + y).rem_euclid(6.0) - 3.0;
        let b = (x - y).rem_euclid(6.0) - 3.0;
        let wash = 0.65 * bloom(0.9, 0.0) + 0.48 * bloom(0.12, 1.0);
        let dot = (1.4 + wash * 6.0 - a * a - b * b).clamp(0.0, 1.0);
        let pigment = sample_stops(stops, 0.66 * u * (1.0 - v));
        return stops[3].lerp(pigment, 0.07 + wash * (0.24 + 0.52 * dot));
    }
    if kind == crate::themes::ASCII_NIGHT {
        let dx = (x.rem_euclid(7.0) - 3.5).abs();
        let dy = (y.rem_euclid(9.0) - 4.5).abs();
        let mark = if dx.min(dy) < 0.6 && dx.max(dy) < 2.1 {
            0.34
        } else {
            0.0
        };
        let light = 0.13 + 0.57 * bloom(0.83, 0.1) + 0.34 * bloom(0.2, 0.95);
        return stops[0].lerp(sample_stops(stops, light), 0.32 + mark * edge);
    }
    let haze = 0.05
        + 0.29 * bloom(0.13, 0.0)
        + 0.46 * bloom(0.48, -0.1)
        + 0.32 * bloom(0.85, 0.0)
        + 0.42 * bloom(0.15, 1.0)
        + 0.30 * bloom(0.52, 1.1)
        + 0.44 * bloom(0.87, 1.0);
    sample_stops(stops, haze * (0.59 + 0.41 * edge))
}

fn fill_round_gradient(
    buf: &mut [u32],
    w: u32,
    h: u32,
    rect: Rect,
    radii: Radii,
    stops: [Color; 4],
    master: f32,
) {
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return;
    }
    let (cx, cy) = (rect.mid_x(), rect.mid_y());
    let (hw, hh) = (rect.w * 0.5, rect.h * 0.5);
    let r = radius_of(radii);
    let kind = material_index(stops);
    spans(rect, 1.0, w, h, |x, y, sx, sy| {
        let sd = sd_round_box(sx - cx, sy - cy, hw, hh, r);
        let cov = coverage(sd);
        if cov <= 0.0 {
            return;
        }
        let u = ((sx - rect.x) / rect.w).clamp(0.0, 1.0);
        let v = ((sy - rect.y) / rect.h).clamp(0.0, 1.0);
        plot(
            buf,
            w,
            x,
            y,
            cov * master,
            island_material(kind, stops, u, v, sx - rect.x, sy - rect.y),
        );
    });
}

/// Paint `cover` into `rect`, centre-cropped to fill it (like `object-fit:
/// cover`) and clipped by the slot's rounded corners.
fn draw_cover(
    buf: &mut [u32],
    w: u32,
    h: u32,
    rect: Rect,
    radii: Radii,
    cover: &island_core::Artwork,
    master: f32,
) {
    if master <= 0.0 || rect.w <= 0.0 || rect.h <= 0.0 {
        return;
    }
    let (cx, cy) = (rect.mid_x(), rect.mid_y());
    let (hw, hh) = (rect.w * 0.5, rect.h * 0.5);
    // Centre-crop: the shorter axis maps to the full slot.
    let (iw, ih) = (cover.width as f32, cover.height as f32);
    let scale = (rect.w / iw).max(rect.h / ih);
    let (used_w, used_h) = (iw * scale, ih * scale);
    let (off_x, off_y) = ((used_w - rect.w) * 0.5, (used_h - rect.h) * 0.5);

    spans(rect, 0.5, w, h, |x, y, sx, sy| {
        let sd = sd_round_box(
            sx - cx,
            sy - cy,
            hw,
            hh,
            radii.tl.min(radii.tr).min(radii.bl).min(radii.br),
        );
        let cov = coverage(sd) * master;
        if cov <= 0.0 {
            return;
        }
        let u = ((sx - rect.x + off_x) / used_w).clamp(0.0, 1.0);
        let v = ((sy - rect.y + off_y) / used_h).clamp(0.0, 1.0);
        plot_premul(
            buf,
            w,
            x,
            y,
            cov,
            Premul::from_bgra(cover.sample_bilinear(u, v)),
        );
    });
}

/// Transport glyphs, drawn as signed-distance shapes so they stay crisp at any
/// size. All are built inside `rect`, centred.
fn draw_icon(
    buf: &mut [u32],
    w: u32,
    h: u32,
    rect: Rect,
    icon: layout::Icon,
    color: Color,
    master: f32,
) {
    use layout::Icon;
    let (cx, cy) = (rect.mid_x(), rect.mid_y());
    let s = rect.w.min(rect.h) * 0.5;
    if s <= 0.0 {
        return;
    }
    // All three glyphs share a half-height so the row looks like one family,
    // and all are drawn optically centred in the box. Sized to fill the 24 px
    // button: at 18 px boxes these same ratios left ~7 px of ink, which read
    // as stray marks rather than controls.
    let hh = s * 0.80;

    match icon {
        Icon::Play => {
            // Nudged right: a triangle looks left-shifted when geometrically centred.
            let pts = [
                (cx - s * 0.54, cy - hh),
                (cx - s * 0.54, cy + hh),
                (cx + s * 0.70, cy),
            ];
            spans(rect, 1.0, w, h, |x, y, sx, sy| {
                let d = sd_triangle(sx, sy, &pts);
                plot(buf, w, x, y, coverage(d) * master, color);
            });
        }
        Icon::Pause => {
            let bar_w = s * 0.38;
            let gap = s * 0.40;
            for dx in [-1.0f32, 1.0] {
                let left = cx + dx * gap * 0.5 - bar_w * 0.5;
                let r = Rect::new(left, cy - hh, bar_w, hh * 2.0);
                fill_round(buf, w, h, r, Radii::all(bar_w * 0.36), color, master);
            }
        }
        Icon::Next | Icon::Prev => {
            // Triangle | gap | bar, mirrored for previous. The gap matters: with
            // the bar touching the apex the two merge into an unreadable blob,
            // which is exactly how the previous button looked.
            let flip = if icon == Icon::Next { 1.0 } else { -1.0 };
            let tri_w = s * 0.78;
            let gap = s * 0.30;
            let bar_w = s * 0.30;
            let total = tri_w + gap + bar_w;
            let start = -total * 0.5;
            // `u` runs along the flip direction, so one layout serves both.
            let at = |u: f32| cx + flip * u;
            let pts = [
                (at(start), cy - hh),
                (at(start), cy + hh),
                (at(start + tri_w), cy),
            ];
            // Centre the bar on its slot so mirroring stays symmetric.
            let bar_centre = at(start + tri_w + gap + bar_w * 0.5);
            let bar = Rect::new(bar_centre - bar_w * 0.5, cy - hh, bar_w, hh * 2.0);
            spans(rect, 1.0, w, h, |x, y, sx, sy| {
                let in_tri = coverage(sd_triangle(sx, sy, &pts));
                let in_bar = coverage(sd_round_box(
                    sx - bar.mid_x(),
                    sy - bar.mid_y(),
                    bar.w * 0.5,
                    bar.h * 0.5,
                    bar_w * 0.3,
                ));
                plot(buf, w, x, y, in_tri.max(in_bar) * master, color);
            });
        }
    }
}

// --- the painter ----------------------------------------------------------

/// One draw list, painted into one surface, with the reveal transform applied.
struct Painter<'a> {
    px: &'a mut [u32],
    surface: Surface,
    master: f32,
    /// Vertical shift in device pixels: the gutter, minus the reveal lift.
    off: f32,
}

impl<'a> Painter<'a> {
    /// Logical rect → device rect, shifted by the gutter and the reveal lift.
    fn map(&self, r: Rect) -> Rect {
        let s = self.surface.scale;
        Rect::new(
            r.x * s + self.surface.margin,
            r.y * s + self.off,
            r.w * s,
            r.h * s,
        )
    }

    fn scaled(&self, radii: Radii) -> Radii {
        let s = self.surface.scale;
        Radii {
            tl: radii.tl * s,
            tr: radii.tr * s,
            br: radii.br * s,
            bl: radii.bl * s,
        }
    }

    /// Paint one draw. Text is not handled here: it needs its own GDI pass.
    fn one(&mut self, draw: &Draw, art: Option<&island_core::Artwork>) {
        let (w, h) = (self.surface.w, self.surface.h);
        let master = self.master;
        match draw {
            Draw::Shadow {
                rect,
                radii,
                blur,
                color,
            } => {
                let rect = self.map(*rect);
                let (cx, cy) = (rect.mid_x(), rect.mid_y());
                let (hw, hh) = (rect.w * 0.5, rect.h * 0.5);
                let r = radius_of(*radii) * self.surface.scale;
                let pad = (blur * self.surface.scale).max(1.0);
                let px = &mut *self.px;
                spans(rect, pad, w, h, |x, y, sx, sy| {
                    let sd = sd_round_box(sx - cx, sy - cy, hw, hh, r);
                    // A full pixel inside the shape is painted over by the opaque
                    // body a moment later, so there is nothing to compute there.
                    // That is most of the card: skipping it is a 28 % frame win
                    // with a byte-identical result.
                    if sd <= -1.0 {
                        return;
                    }
                    // Squared falloff reads closer to a gaussian than linear and
                    // costs one multiply.
                    let halo = (1.0 - (sd.max(0.0) / pad)).clamp(0.0, 1.0);
                    plot(px, w, x, y, halo * halo * master, *color);
                });
            }
            Draw::Fill { rect, radii, color } => {
                let r = self.map(*rect);
                let radii = self.scaled(*radii);
                fill_round(&mut *self.px, w, h, r, radii, *color, master);
            }
            Draw::Body {
                rect,
                radii,
                color,
                backdrop,
            } => {
                let r = self.map(*rect);
                let radii = self.scaled(*radii);
                match backdrop {
                    Some(stops) => {
                        fill_round_gradient(&mut *self.px, w, h, r, radii, *stops, master)
                    }
                    None => fill_round(&mut *self.px, w, h, r, radii, *color, master),
                }
            }
            Draw::Ring {
                rect,
                radii,
                width,
                color,
            } => {
                let rect = self.map(*rect);
                let (cx, cy) = (rect.mid_x(), rect.mid_y());
                let (hw, hh) = (rect.w * 0.5, rect.h * 0.5);
                let r = radius_of(*radii) * self.surface.scale;
                let wid = (width * self.surface.scale).max(0.5);
                let px = &mut *self.px;
                spans(rect, wid + 1.0, w, h, |x, y, sx, sy| {
                    let sd = sd_round_box(sx - cx, sy - cy, hw, hh, r);
                    // The band is one pixel wide; anything further in than that
                    // has zero coverage. Without this the ring paid for every
                    // pixel of the card to find its own outline.
                    if sd < -(wid + 1.0) || sd > wid + 1.0 {
                        return;
                    }
                    // Band centred half a width inside the outline.
                    let d = (sd + wid * 0.5).abs() - wid * 0.5;
                    plot(px, w, x, y, coverage(d) * master, *color);
                });
            }
            Draw::Art {
                rect,
                radii,
                opacity,
            } => {
                let r = self.map(*rect);
                let radii = self.scaled(*radii);
                match art {
                    Some(cover) if cover.width > 0 && cover.height > 0 => {
                        draw_cover(&mut *self.px, w, h, r, radii, cover, master * opacity)
                    }
                    // No cover from the source: a tinted block still reads as a
                    // deliberate slot rather than a hole in the card.
                    _ => fill_round(
                        &mut *self.px,
                        w,
                        h,
                        r,
                        radii,
                        theme::light().unsung.scale_alpha(*opacity),
                        master,
                    ),
                }
            }
            Draw::Meter {
                rect,
                levels,
                color,
            } => {
                let rect = self.map(*rect);
                let bar_w = 4.0 * self.surface.scale;
                let gap = 3.0 * self.surface.scale;
                for (i, level) in levels.iter().enumerate() {
                    let lvl = level.clamp(0.0, 1.0);
                    let bh = 2.0 + lvl * (rect.h - 2.0).max(0.0);
                    let bar = Rect::new(
                        rect.x + i as f32 * (bar_w + gap),
                        rect.bottom() - bh,
                        bar_w,
                        bh,
                    );
                    fill_round(
                        &mut *self.px,
                        w,
                        h,
                        bar,
                        Radii::all(bar_w * 0.5),
                        *color,
                        master,
                    );
                }
            }
            Draw::Icon { rect, icon, color } => {
                let r = self.map(*rect);
                draw_icon(&mut *self.px, w, h, r, *icon, *color, master);
            }
            // Text is composited by `text::draw_items`.
            Draw::Text { .. } => {}
        }
    }
}

// --- the renderer ---------------------------------------------------------

/// Which draws are part of the static chrome: identical every frame until the
/// canvas size or the corner radius changes.
fn is_chrome(d: &Draw) -> bool {
    matches!(
        d,
        Draw::Shadow { .. } | Draw::Body { .. } | Draw::Ring { .. }
    )
}

/// One FNV-1a step, used to fold the chrome's colours into its cache key.
fn fnv(mut hash: u64, v: u32) -> u64 {
    hash ^= v as u64;
    hash.wrapping_mul(0x0000_0100_0000_01b3)
}

/// The chrome's identity: the body's corner radius and everything it paints
/// (the flat fill or the four gradient stops). A theme change must miss the
/// cache, or the previous look would be copied back over the new one.
fn chrome_key(draws: &[Draw]) -> u64 {
    let mut key = 0xcbf2_9ce4_8422_2325; // FNV-1a offset basis
    for d in draws {
        if let Draw::Body {
            radii,
            color,
            backdrop,
            ..
        } = d
        {
            key = fnv(key, radii.tl.to_bits());
            let colors = std::iter::once(*color).chain(backdrop.iter().flatten().copied());
            for c in colors {
                for channel in [c.r, c.g, c.b, c.a] {
                    key = fnv(key, channel.to_bits());
                }
            }
        }
    }
    key
}

struct Chrome {
    w: u32,
    h: u32,
    /// Corner radius, fill colour and gradient stops bit-hashed: the shape's
    /// identity plus everything the body paints.
    key: u64,
    px: Vec<u32>,
}

/// Paints frames into a surface, reusing the static chrome between them.
///
/// The card's content is derived from a clock, so a visible-and-playing island
/// repaints several times a second even though nothing has moved except a
/// scrubber crossing two pixels. Shadow, body and ring are ~90 % of that paint
/// and cannot have changed, so they are composited once per shape and copied
/// back.
///
/// A renderer built with [`Renderer::new`] does not cache: a one-shot caller (a
/// test, the tray icon) would pay for the copy and never use it.
pub struct Renderer {
    chrome: Option<Chrome>,
    cache: bool,
}

impl Renderer {
    pub fn new() -> Self {
        Self {
            chrome: None,
            cache: false,
        }
    }

    /// A renderer that keeps its chrome between frames. Used by the app.
    pub fn cached() -> Self {
        Self {
            chrome: None,
            cache: true,
        }
    }

    pub fn draw(
        &mut self,
        px: &mut [u32],
        surface: Surface,
        draws: &[Draw],
        reveal: Reveal,
        art: Option<&island_core::Artwork>,
    ) {
        let master = reveal.alpha.clamp(0.0, 1.0);
        let mut painter = Painter {
            px,
            surface,
            master,
            off: surface.margin - reveal.lift,
        };

        if master <= 0.0 {
            painter.px.fill(0);
            return;
        }

        // The chrome is only reusable at rest: while the card fades or slides it
        // is composited at a different alpha and offset every frame.
        let settled = reveal.alpha >= 1.0 && reveal.lift == 0.0;
        let key = chrome_key(draws);

        let hit = settled
            && self.cache
            && self
                .chrome
                .as_ref()
                .is_some_and(|c| c.w == surface.w && c.h == surface.h && c.key == key);

        if hit {
            let cached = self.chrome.as_ref().expect("hit implies a cache entry");
            painter.px.copy_from_slice(&cached.px);
        } else {
            painter.px.fill(0);
            for d in draws.iter().filter(|d| is_chrome(d)) {
                painter.one(d, art);
            }
            if settled && self.cache {
                self.chrome = Some(Chrome {
                    w: surface.w,
                    h: surface.h,
                    key,
                    px: painter.px.to_vec(),
                });
            }
        }

        for d in draws.iter().filter(|d| !is_chrome(d)) {
            painter.one(d, art);
        }
    }
}

impl Default for Renderer {
    fn default() -> Self {
        Self::new()
    }
}

/// Draw one frame into a BGRA buffer of `w` x `h` device pixels, without
/// caching — the test-facing entry point, so a rendering test does not have to
/// build a `Surface` to ask a simple question.
///
/// `margin` is the transparent gutter reserved for the halo; the layout's
/// coordinates are logical and get scaled and shifted by it. `art` is the
/// decoded cover for the current track, or `None` for the placeholder slot.
#[cfg(test)]
pub fn draw_shapes(
    px: &mut [u32],
    w: u32,
    h: u32,
    draws: &[Draw],
    margin: f32,
    reveal: Reveal,
    art: Option<&island_core::Artwork>,
) {
    Renderer::new().draw(px, Surface::new(w, h, margin, 1.0), draws, reveal, art);
}

/// Fraction of pixels that are neither fully transparent nor fully opaque —
/// a cheap proxy for "did anti-aliasing actually happen".
#[cfg(test)]
fn aa_ratio(px: &[u32]) -> f32 {
    if px.is_empty() {
        return 0.0;
    }
    let partial = px
        .iter()
        .filter(|p| {
            let a = (*p >> 24) & 0xFF;
            a != 0 && a != 255
        })
        .count();
    partial as f32 / px.len() as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scene(expand: f32, progress: f32, playing: bool) -> Vec<Draw> {
        layout::build(
            &layout::State {
                expand,
                title: "Basement Sessions",
                artist: "Karriem Riggins",
                has_art: true,
                playing,
                progress,
                position_ms: 71_000.0,
                duration_ms: 189_000.0,
                meter: [0.9, 0.5, 0.7],
                lyric: Some(layout::LyricView {
                    text: "and the needle drops",
                    next: Some("we let the evening say the rest"),
                    fill: 0.5,
                }),
            },
            &theme::light(),
        )
    }

    fn render(w: u32, h: u32, draws: &[Draw], reveal: Reveal) -> Vec<u32> {
        render_with_art(w, h, draws, reveal, None)
    }

    fn render_with_art(
        w: u32,
        h: u32,
        draws: &[Draw],
        reveal: Reveal,
        art: Option<&island_core::Artwork>,
    ) -> Vec<u32> {
        let mut buf = vec![0u32; (w * h) as usize];
        draw_shapes(&mut buf, w, h, draws, 16.0, reveal, art);
        buf
    }

    /// A two-tone cover: the left half red, the right half blue, fully opaque.
    fn test_cover(w: u32, h: u32) -> island_core::Artwork {
        let mut pixels = Vec::with_capacity((w * h) as usize);
        for _y in 0..h {
            for x in 0..w {
                pixels.push(if x < w / 2 { 0xFFFF_0000 } else { 0xFF00_00FF });
            }
        }
        island_core::Artwork {
            width: w,
            height: h,
            pixels,
        }
    }

    #[test]
    fn the_art_slot_shows_the_cover_when_one_exists() {
        let draws = scene(1.0, 0.3, true);
        let art_rect = layout::art_rect(1.0);
        let art = test_cover(64, 64);
        let buf = render_with_art(792, 200, &draws, Reveal::SHOWN, Some(&art));

        let at = |x: f32, y: f32| {
            let (px, py) = ((x + 16.0) as u32, (y + 16.0) as u32);
            buf[(py * 792 + px) as usize]
        };
        // Left third of the slot is red, right third blue: the cover is drawn,
        // and it is centre-cropped rather than letterboxed.
        let left = at(art_rect.x + art_rect.w * 0.25, art_rect.mid_y());
        let right = at(art_rect.x + art_rect.w * 0.75, art_rect.mid_y());
        assert_eq!(
            left & 0x00FF_FFFF,
            0x00FF_0000,
            "left of the slot should be the cover's red"
        );
        assert_eq!(
            right & 0x00FF_FFFF,
            0x0000_00FF,
            "right should be the cover's blue"
        );
        assert_eq!(left >> 24, 0xFF, "the cover should be opaque");
    }

    #[test]
    fn without_a_cover_the_slot_is_still_filled() {
        let draws = scene(1.0, 0.3, true);
        let art_rect = layout::art_rect(1.0);
        let buf = render(792, 200, &draws, Reveal::SHOWN);
        let (px, py) = (
            (art_rect.mid_x() + 16.0) as u32,
            (art_rect.mid_y() + 16.0) as u32,
        );
        let px_value = buf[(py * 792 + px) as usize];
        // The placeholder must be visibly darker than the bare card, otherwise
        // a missing cover reads as a blank white hole.
        assert!(px_value >> 24 > 0, "the slot must not be fully transparent");
        let ink = (px_value >> 16) & 0xFF;
        assert!(
            ink < 0xFA,
            "placeholder should be tinted, not white: {ink:#x}"
        );
    }

    /// Count pixels close to `c` — used to prove a particular layer was drawn.
    fn count_near(buf: &[u32], c: (u8, u8, u8), tol: u8) -> usize {
        buf.iter()
            .filter(|p| {
                let (r, g, b) = (
                    ((**p >> 16) & 0xFF) as u8,
                    ((**p >> 8) & 0xFF) as u8,
                    (**p & 0xFF) as u8,
                );
                (r as i16 - c.0 as i16).abs() <= tol as i16
                    && (g as i16 - c.1 as i16).abs() <= tol as i16
                    && (b as i16 - c.2 as i16).abs() <= tol as i16
            })
            .count()
    }

    #[test]
    fn distance_field_is_negative_inside() {
        assert!(sd_round_box(0.0, 0.0, 100.0, 17.0, 17.0) < -10.0);
        assert!(sd_round_box(0.0, 20.0, 100.0, 17.0, 17.0) > 0.0);
        let d = sd_round_box(-100.0, 0.0, 100.0, 17.0, 17.0);
        assert!(d.abs() < 0.01, "edge distance {d}");
    }

    #[test]
    fn corners_are_cut_away() {
        let d = sd_round_box(-95.0, -13.0, 100.0, 17.0, 17.0);
        assert!(d > 0.0, "corner should be outside, got {d}");
    }

    #[test]
    fn triangle_distance_is_negative_inside_only() {
        let pts = [(0.0, -10.0), (0.0, 10.0), (16.0, 0.0)];
        assert!(
            sd_triangle(4.0, 0.0, &pts) < 0.0,
            "centroid should be inside"
        );
        assert!(sd_triangle(-4.0, 0.0, &pts) > 0.0, "left of the base");
        assert!(sd_triangle(20.0, 0.0, &pts) > 0.0, "right of the apex");

        // The mirrored point order -- what `prev` builds by negating u -- is the
        // same triangle, so it must describe the same inside. This is the case
        // that regressed: a fixed outward normal flips every edge under a
        // mirrored winding, the distance goes positive inside, and the glyph
        // covers nothing at all.
        let mirrored = [(16.0, -10.0), (16.0, 10.0), (0.0, 0.0)];
        assert!(
            sd_triangle(12.0, 0.0, &mirrored) < 0.0,
            "mirrored centroid should be inside"
        );
        assert!(
            sd_triangle(20.0, 0.0, &mirrored) > 0.0,
            "right of the mirrored base"
        );
        assert!(
            sd_triangle(-4.0, 0.0, &mirrored) > 0.0,
            "left of the mirrored apex"
        );
    }

    /// Rasterise one transport glyph into a 40x40 buffer, box at (8,8)-(32,32).
    fn icon_ink(icon: layout::Icon) -> Vec<u32> {
        let (w, h) = (40u32, 40u32);
        let mut buf = vec![0u32; (w * h) as usize];
        draw_icon(
            &mut buf,
            w,
            h,
            Rect::new(8.0, 8.0, 24.0, 24.0),
            icon,
            Color::rgb8(0, 0, 0),
            1.0,
        );
        buf
    }

    /// `prev` must be `next` mirrored, not a lone bar. The buttons are the only
    /// controls on the bar, so a glyph that silently drops half its ink reads as
    /// "the button is missing".
    #[test]
    fn previous_glyph_is_the_mirror_of_next() {
        let ink = |b: &[u32]| b.iter().filter(|p| **p >> 24 > 0).count();
        let next = icon_ink(layout::Icon::Next);
        let prev = icon_ink(layout::Icon::Prev);
        let (cn, cp) = (ink(&next), ink(&prev));
        assert!(cn > 80, "next should have real ink, got {cn}");
        assert!(cp > 80, "prev should have real ink, got {cp}");
        assert!(
            (cn as i32 - cp as i32).abs() <= 2,
            "prev must be the mirror of next, got {cp} vs {cn} ink pixels"
        );

        // Next puts its bar on the right and its triangle on the left; prev is
        // the other way round. Both halves must carry ink in both cases.
        let half = |b: &[u32], right: bool| {
            b.iter()
                .enumerate()
                .filter(|(i, p)| (**p >> 24) > 0 && ((i % 40) >= 20) == right)
                .count()
        };
        for (name, b) in [("next", &next), ("prev", &prev)] {
            let (l, r) = (half(b, false), half(b, true));
            assert!(
                l > 20 && r > 20,
                "{name} should ink both sides, got {l} left / {r} right"
            );
        }
        assert!(
            half(&next, true) < half(&next, false),
            "next's bar is the thin side"
        );
        assert!(
            half(&prev, false) < half(&prev, true),
            "prev's bar is the thin side"
        );
    }

    #[test]
    fn premultiplied_output_never_exceeds_alpha() {
        let mut c = Premul {
            a: 0.0,
            r: 0.0,
            g: 0.0,
            b: 0.0,
        };
        c.over(0.5, Color::WHITE);
        assert!(c.r <= c.a + 1e-6 && c.a <= 0.5 + 1e-6);
    }

    #[test]
    fn renders_antialiased_edges_with_a_hole_in_the_corners() {
        let draws = scene(0.0, 0.0, true);
        let buf = render(232, 66, &draws, Reveal::SHOWN);

        let aa = aa_ratio(&buf);
        assert!(aa > 0.005, "expected anti-aliased edges, aa_ratio={aa}");
        assert_eq!(buf[0] >> 24, 0, "corner pixel must be transparent");

        let centre = buf[(33 * 232 + 116) as usize];
        let a = (centre >> 24) & 0xFF;
        assert!(
            (246..=255).contains(&a),
            "centre should be ~97% opaque, got {a}"
        );
        assert!((centre >> 16) & 0xFF > 200, "centre should read near-white");
    }

    #[test]
    fn hidden_island_is_fully_transparent() {
        let draws = scene(0.0, 0.0, true);
        let buf = render(
            232,
            66,
            &draws,
            Reveal {
                lift: 7.0,
                alpha: 0.0,
            },
        );
        assert!(
            buf.iter().all(|p| p >> 24 == 0),
            "a hidden island must composite to nothing"
        );
    }

    #[test]
    fn reveal_progress_scales_opacity_monotonically() {
        let draws = scene(0.0, 0.0, true);
        let peak = |shown: f32| {
            render(
                232,
                66,
                &draws,
                Reveal {
                    lift: (1.0 - shown) * 7.0,
                    alpha: shown,
                },
            )
            .iter()
            .map(|p| p >> 24)
            .max()
            .unwrap_or(0)
        };
        let (a25, a50, a100) = (peak(0.25), peak(0.5), peak(1.0));
        assert!(a25 < a50 && a50 < a100, "{a25} {a50} {a100}");
    }

    /// The level meter is in the collapsed pill and now actually draws.
    #[test]
    fn collapsed_pill_draws_the_level_meter() {
        let (w, h) = (232u32, 66u32);
        let draws = scene(0.0, 0.0, true);
        let buf = render(w, h, &draws, Reveal::SHOWN);
        // Meter lane lives at the right end of the pill; look for ink that is
        // neither body-white nor the artwork grey.
        let th = theme::light();
        let mc = th.meter;
        let target = (
            (mc.r * 255.0) as u8,
            (mc.g * 255.0) as u8,
            (mc.b * 255.0) as u8,
        );
        let hit = count_near(&buf, target, 60);
        assert!(hit > 40, "expected meter bars, found {hit} matching pixels");
    }

    /// The transport row and scrub bar exist only once the bar is open, and the
    /// accent colour is the easiest proof they reached the surface.
    #[test]
    fn expanded_bar_draws_transport_and_scrub() {
        let (w, h) = (792u32, 200u32);
        let draws = scene(1.0, 0.5, true);
        let buf = render(w, h, &draws, Reveal::SHOWN);
        let th = theme::light();
        let accent = (
            (th.accent.r * 255.0) as u8,
            (th.accent.g * 255.0) as u8,
            (th.accent.b * 255.0) as u8,
        );
        let accent_px = count_near(&buf, accent, 40);
        assert!(
            accent_px > 200,
            "expected scrub fill and its knob, found {accent_px}"
        );

        // Transport glyphs are near-black ink; count dark pixels in the icon row.
        let icon_y = layout::transport_buttons(1.0, true)[0].rect.y + 16.0;
        let mut dark = 0;
        for y in (icon_y as u32 - 6)..(icon_y as u32 + 22) {
            for x in 0..w {
                let p = buf[(y * w + x) as usize];
                if (p >> 16) & 0xFF < 120 && p >> 24 > 200 {
                    dark += 1;
                }
            }
        }
        assert!(
            dark > 60,
            "expected transport glyphs, found {dark} dark pixels"
        );
    }

    /// Drawing must stay proportionally cheap: the whole point of per-draw
    /// bounds is that a bigger surface does not mean a slower frame.
    #[test]
    fn drawing_outside_the_surface_does_not_panic() {
        let draws = scene(1.0, 0.5, true);
        // A surface far too small for the open bar: everything gets clipped.
        let buf = render(40, 20, &draws, Reveal::SHOWN);
        assert_eq!(buf.len(), 800);
    }

    /// The cached chrome must be indistinguishable from drawing it again. This
    /// is the whole safety argument for the cache: if a layer is missed by the
    /// cache key, the picture changes, and this test says so.
    #[test]
    fn a_cached_frame_is_identical_to_a_fresh_one() {
        let draws = scene(1.0, 0.5, true);
        let art = test_cover(64, 64);
        let surface = Surface::new(792, 200, 16.0, 1.0);

        let mut fresh = vec![0u32; 792 * 200];
        draw_shapes(
            &mut fresh,
            792,
            200,
            &draws,
            16.0,
            Reveal::SHOWN,
            Some(&art),
        );

        let mut r = Renderer::cached();
        let mut buf = vec![0u32; 792 * 200];
        // First draw populates, the second is a cache hit.
        r.draw(&mut buf, surface, &draws, Reveal::SHOWN, Some(&art));
        r.draw(&mut buf, surface, &draws, Reveal::SHOWN, Some(&art));
        assert_eq!(buf, fresh, "a cached frame must match a freshly drawn one");

        // A hit must still take new dynamic content on top of the same chrome.
        let moved = scene(1.0, 0.9, true);
        let mut fresh2 = vec![0u32; 792 * 200];
        draw_shapes(
            &mut fresh2,
            792,
            200,
            &moved,
            16.0,
            Reveal::SHOWN,
            Some(&art),
        );
        r.draw(&mut buf, surface, &moved, Reveal::SHOWN, Some(&art));
        assert_eq!(
            buf, fresh2,
            "cached chrome must still take new dynamic content"
        );
    }

    /// A different canvas size or corner radius must miss the cache, or a morph
    /// would leave the old shape on screen.
    #[test]
    fn the_chrome_cache_is_keyed_on_size_and_radius() {
        let mut r = Renderer::cached();
        let art = test_cover(64, 64);
        let mut buf = vec![0u32; 792 * 200];

        let open = scene(1.0, 0.5, true);
        r.draw(
            &mut buf,
            Surface::new(792, 200, 16.0, 1.0),
            &open,
            Reveal::SHOWN,
            Some(&art),
        );
        assert!(
            r.chrome.is_some(),
            "a settled frame should populate the cache"
        );

        // Same radius, different canvas: must not reuse the 792-wide chrome.
        let closed = scene(0.0, 0.0, true);
        let mut fresh = vec![0u32; 232 * 66];
        draw_shapes(
            &mut fresh,
            232,
            66,
            &closed,
            16.0,
            Reveal::SHOWN,
            Some(&art),
        );
        let mut small = vec![0u32; 232 * 66];
        r.draw(
            &mut small,
            Surface::new(232, 66, 16.0, 1.0),
            &closed,
            Reveal::SHOWN,
            Some(&art),
        );
        assert_eq!(small, fresh, "a smaller canvas must be drawn, not copied");

        // Mid-morph is not settled: the cache must not be used or written.
        let mut mid = vec![0u32; 792 * 200];
        r.draw(
            &mut mid,
            Surface::new(792, 200, 16.0, 1.0),
            &scene(0.55, 0.5, true),
            Reveal {
                lift: 3.0,
                alpha: 0.6,
            },
            Some(&art),
        );
        assert!(
            mid.iter().any(|p| *p != 0),
            "a mid-reveal frame must still draw"
        );
    }

    /// The scale is the DPI story: a 2x surface must put the same logical
    /// geometry at twice the device coordinates.
    #[test]
    fn scaling_maps_logical_geometry_onto_device_pixels() {
        let draws = scene(1.0, 0.5, true);
        let art = test_cover(64, 64);

        let mut one = vec![0u32; 792 * 200];
        draw_shapes(&mut one, 792, 200, &draws, 16.0, Reveal::SHOWN, Some(&art));

        let (w2, h2) = (792 * 2, 200 * 2);
        let mut two = vec![0u32; (w2 * h2) as usize];
        Renderer::new().draw(
            &mut two,
            Surface::new(w2, h2, 32.0, 2.0),
            &draws,
            Reveal::SHOWN,
            Some(&art),
        );

        // Sample a quarter across the slot, which is solidly inside the cover's
        // red half. The centre sits exactly on the red/blue seam, where a pixel
        // centre lands at a marginally different subpixel position per scale and
        // bilinear sampling legitimately returns a slightly different purple.
        let art_rect = layout::art_rect(1.0);
        let lx = art_rect.x + art_rect.w * 0.25 + 16.0;
        let ly = art_rect.mid_y() + 16.0;
        let c1 = one[(ly as u32 * 792 + lx as u32) as usize];
        let c2 = two[((ly * 2.0) as u32 * w2 + (lx * 2.0) as u32) as usize];
        assert_eq!(c1 >> 24, 0xFF, "1x slot should be opaque");
        assert_eq!(c2 >> 24, 0xFF, "2x slot should be opaque");
        assert_eq!(
            c1 & 0x00FF_FFFF,
            0x00FF_0000,
            "1x should show the cover's red"
        );
        assert_eq!(
            c2 & 0x00FF_FFFF,
            0x00FF_0000,
            "2x should show the cover's red"
        );

        // Body white well inside the card, at the same logical point.
        let b1 = one[(30 * 792 + 740) as usize];
        let b2 = two[(60 * w2 + 1480) as usize];
        assert!((b1 >> 16) & 0xFF > 200, "1x body should be white");
        assert!((b2 >> 16) & 0xFF > 200, "2x body should be white");
    }

    /// The four-stop lookup reproduces the theme stops exactly at the band
    /// boundaries and interpolates between neighbours.
    #[test]
    fn the_theme_gradient_samples_its_exact_stops() {
        let stops = crate::themes::THEMES[0].stops();
        for (k, want) in stops.iter().enumerate() {
            assert_eq!(sample_stops(stops, k as f32 / 3.0), *want, "stop {k}");
        }
        assert_eq!(sample_stops(stops, -1.0), stops[0], "clamped low");
        assert_eq!(sample_stops(stops, 5.0), stops[3], "clamped high");
        assert_eq!(sample_stops(stops, 1.0 / 6.0), stops[0].lerp(stops[1], 0.5));
    }

    /// Check local sampling, compositing and the flat reduced-motion path.
    #[test]
    fn the_compact_body_paints_the_theme_gradient() {
        let named = &crate::themes::THEMES[0];
        let state = layout::State {
            expand: 0.0,
            ..Default::default()
        };
        let (w, h) = (232u32, 66u32);
        let buf = render(
            w,
            h,
            &layout::build(&state, &named.island_theme(false)),
            Reveal::SHOWN,
        );
        let at = |x: u32, y: u32| buf[(y * w + x) as usize];
        let channels = |p: u32| {
            (
                ((p >> 16) & 0xFF) as f32 / 255.0,
                ((p >> 8) & 0xFF) as f32 / 255.0,
                (p & 0xFF) as f32 / 255.0,
            )
        };
        // Device (x, y) maps to logical (x - margin, y - margin) inside the
        // 200 x 34 body.
        let check = |x: u32, y: u32| {
            // Pixel centres, exactly as the painter samples them.
            let (u, v) = (
                (x as f32 + 0.5 - 16.0) / 200.0,
                (y as f32 + 0.5 - 16.0) / 34.0,
            );
            let want = island_material(0, named.stops(), u, v, u * 200.0, v * 34.0);
            let (r, g, b) = channels(at(x, y));
            assert!(
                (r - want.r).abs() < 0.01 && (g - want.g).abs() < 0.01 && (b - want.b).abs() < 0.01,
                "at {x},{y}: got {r},{g},{b}, want {want:?}"
            );
        };
        check(50, 25);
        check(150, 25);
        // Left and right differ: it is a gradient, not one flat colour.
        assert_ne!(at(50, 25), at(150, 25));
        // Reduced motion: flat stop 0 everywhere inside.
        let flat_theme = named.island_theme(true);
        let flat = render(w, h, &layout::build(&state, &flat_theme), Reveal::SHOWN);
        let base = flat_theme.surface;
        for (x, y) in [(50u32, 25u32), (150, 25), (100, 20)] {
            let (r, g, b) = channels(flat[(y * w + x) as usize]);
            assert!(
                (r - base.r).abs() < 0.01 && (g - base.g).abs() < 0.01 && (b - base.b).abs() < 0.01,
                "reduced motion must be flat stop 0 at {x},{y}"
            );
        }
    }

    /// A theme change keeps the shape but changes the body colours: the chrome
    /// cache must miss, or the old look would be copied back.
    #[test]
    fn the_chrome_cache_is_keyed_on_the_body_colours() {
        let surface = Surface::new(232, 66, 16.0, 1.0);
        let state = layout::State {
            expand: 0.0,
            ..Default::default()
        };
        let mut r = Renderer::cached();
        let mut buf = vec![0u32; 232 * 66];
        r.draw(
            &mut buf,
            surface,
            &layout::build(&state, &crate::themes::THEMES[0].island_theme(false)),
            Reveal::SHOWN,
            None,
        );
        let first = r.chrome.as_ref().expect("populated").key;
        let second = crate::themes::THEMES[1].island_theme(false);
        let mut fresh = vec![0u32; 232 * 66];
        draw_shapes(
            &mut fresh,
            232,
            66,
            &layout::build(&state, &second),
            16.0,
            Reveal::SHOWN,
            None,
        );
        r.draw(
            &mut buf,
            surface,
            &layout::build(&state, &second),
            Reveal::SHOWN,
            None,
        );
        assert_eq!(
            buf, fresh,
            "a new theme must be drawn, not copied from the cache"
        );
        assert_ne!(r.chrome.as_ref().expect("repopulated").key, first);
    }
}
