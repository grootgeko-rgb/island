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
        Self { a: q(24), r: q(16), g: q(8), b: q(0) }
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
        let sd = sd_round_box(sx - cx, sy - cy, hw, hh, radii.tl.min(radii.tr).min(radii.bl).min(radii.br));
        let cov = coverage(sd) * master;
        if cov <= 0.0 {
            return;
        }
        let u = ((sx - rect.x + off_x) / used_w).clamp(0.0, 1.0);
        let v = ((sy - rect.y + off_y) / used_h).clamp(0.0, 1.0);
        plot_premul(buf, w, x, y, cov, Premul::from_bgra(cover.sample_bilinear(u, v)));
    });
}

/// Draw the island into a BGRA buffer of `w` x `h` device pixels.
///
/// `margin` is the transparent gutter reserved for the halo; the layout's
/// coordinates are shape-local and get shifted by it. `art` is the decoded
/// cover for the current track, or `None` for the placeholder slot.
pub fn draw_shapes(
    px: &mut [u32],
    w: u32,
    h: u32,
    draws: &[Draw],
    margin: f32,
    reveal: Reveal,
    art: Option<&island_core::Artwork>,
) {
    let th = theme::light();
    let master = reveal.alpha.clamp(0.0, 1.0);
    // Everything is drawn shifted by the margin and lifted as it hides.
    let off = margin - reveal.lift;
    let shift = |r: Rect| Rect::new(r.x + margin, r.y + off, r.w, r.h);

    // Clear: the surface is rebuilt from scratch every frame.
    px.fill(0);

    if master <= 0.0 {
        return;
    }

    for draw in draws {
        match draw {
            Draw::Shadow { rect, radii, blur, color } => {
                let rect = shift(*rect);
                let (cx, cy) = (rect.mid_x(), rect.mid_y());
                let (hw, hh) = (rect.w * 0.5, rect.h * 0.5);
                let r = radius_of(*radii);
                let pad = blur.max(1.0);
                spans(rect, pad, w, h, |x, y, sx, sy| {
                    let sd = sd_round_box(sx - cx, sy - cy, hw, hh, r);
                    // Squared falloff reads closer to a gaussian than linear and
                    // costs one multiply.
                    let halo = (1.0 - (sd.max(0.0) / pad)).clamp(0.0, 1.0);
                    plot(px, w, x, y, halo * halo * master, *color);
                });
            }
            Draw::Fill { rect, radii, color } => {
                fill_round(px, w, h, shift(*rect), *radii, *color, master);
            }
            Draw::Ring { rect, radii, width, color } => {
                let rect = shift(*rect);
                let (cx, cy) = (rect.mid_x(), rect.mid_y());
                let (hw, hh) = (rect.w * 0.5, rect.h * 0.5);
                let r = radius_of(*radii);
                let wid = width.max(0.5);
                spans(rect, wid + 1.0, w, h, |x, y, sx, sy| {
                    let sd = sd_round_box(sx - cx, sy - cy, hw, hh, r);
                    // Band centred half a width inside the outline.
                    let d = (sd + wid * 0.5).abs() - wid * 0.5;
                    plot(px, w, x, y, coverage(d) * master, *color);
                });
            }
            Draw::Art { rect, radii, opacity } => {
                let r = shift(*rect);

                match art {
                    Some(cover) if cover.width > 0 && cover.height > 0 => {
                        draw_cover(px, w, h, r, *radii, cover, master * opacity)
                    }
                    // No cover from the source: a tinted block still reads as a
                    // deliberate slot rather than a hole in the card.
                    _ => fill_round(
                        px,
                        w,
                        h,
                        r,
                        *radii,
                        th.unsung.scale_alpha(*opacity),
                        master,
                    ),
                }
            }
            Draw::Meter { rect, levels, color } => {
                let rect = shift(*rect);
                let bar_w = 4.0;
                let gap = 3.0;
                for (i, level) in levels.iter().enumerate() {
                    let lvl = level.clamp(0.0, 1.0);
                    let bh = 2.0 + lvl * (rect.h - 2.0).max(0.0);
                    let bar = Rect::new(
                        rect.x + i as f32 * (bar_w + gap),
                        rect.bottom() - bh,
                        bar_w,
                        bh,
                    );
                    fill_round(px, w, h, bar, Radii::all(bar_w * 0.5), *color, master);
                }
            }
            Draw::Icon { rect, icon, color } => {
                draw_icon(px, w, h, shift(*rect), *icon, *color, master);
            }
            // Text and the rest are composited by `text::draw_items`.
            Draw::Text { .. } => {}
        }
    }
}

/// Transport glyphs, drawn as signed-distance shapes so they stay crisp at any
/// size. All are built inside `rect`, centred.
fn draw_icon(buf: &mut [u32], w: u32, h: u32, rect: Rect, icon: layout::Icon, color: Color, master: f32) {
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
            let pts = [(cx - s * 0.54, cy - hh), (cx - s * 0.54, cy + hh), (cx + s * 0.70, cy)];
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
        island_core::Artwork { width: w, height: h, pixels }
    }

    #[test]
    fn the_art_slot_shows_the_cover_when_one_exists() {
        let draws = scene(1.0, 0.3, true);
        let art_rect = layout::art_rect(1.0);
        let art = test_cover(64, 64);
        println!("sample(0.5,0.5)={:#010X}", art.sample_bilinear(0.5, 0.5));
        println!("sample(0.1,0.1)={:#010X}", art.sample_bilinear(0.1, 0.1));
        let buf = render_with_art(792, 200, &draws, Reveal { lift: 0.0, alpha: 1.0 }, Some(&art));

        let at = |x: f32, y: f32| {
            let (px, py) = ((x + 16.0) as u32, (y + 16.0) as u32);
            buf[(py * 792 + px) as usize]
        };
        // Left third of the slot is red, right third blue: the cover is drawn,
        // and it is centre-cropped rather than letterboxed.
        let left = at(art_rect.x + art_rect.w * 0.25, art_rect.mid_y());
        let right = at(art_rect.x + art_rect.w * 0.75, art_rect.mid_y());
        assert_eq!(left & 0x00FF_FFFF, 0x00FF_0000, "left of the slot should be the cover's red");
        assert_eq!(right & 0x00FF_FFFF, 0x0000_00FF, "right should be the cover's blue");
        assert_eq!(left >> 24, 0xFF, "the cover should be opaque");
    }

    #[test]
    fn without_a_cover_the_slot_is_still_filled() {
        let draws = scene(1.0, 0.3, true);
        let art_rect = layout::art_rect(1.0);
        let buf = render(792, 200, &draws, Reveal { lift: 0.0, alpha: 1.0 });
        let (px, py) = (
            (art_rect.mid_x() + 16.0) as u32,
            (art_rect.mid_y() + 16.0) as u32,
        );
        let px_value = buf[(py * 792 + px) as usize];
        // The placeholder must be visibly darker than the bare card, otherwise
        // a missing cover reads as a blank white hole.
        assert!(px_value >> 24 > 0, "the slot must not be fully transparent");
        assert_ne!(px_value >> 24, 0);
        let ink = (px_value >> 16) & 0xFF;
        assert!(ink < 0xFA, "placeholder should be tinted, not white: {ink:#x}");
    }

    /// Count pixels close to `c` — used to prove a particular layer was drawn.
    fn count_near(buf: &[u32], c: (u8, u8, u8), tol: u8) -> usize {
        buf.iter()
            .filter(|p| {
                let (r, g, b) = (((**p >> 16) & 0xFF) as u8, ((**p >> 8) & 0xFF) as u8, (**p & 0xFF) as u8);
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
        assert!(sd_triangle(4.0, 0.0, &pts) < 0.0, "centroid should be inside");
        assert!(sd_triangle(-4.0, 0.0, &pts) > 0.0, "left of the base");
        assert!(sd_triangle(20.0, 0.0, &pts) > 0.0, "right of the apex");

        // The mirrored point order -- what `prev` builds by negating u -- is the
        // same triangle, so it must describe the same inside. This is the case
        // that regressed: a fixed outward normal flips every edge under a
        // mirrored winding, the distance goes positive inside, and the glyph
        // covers nothing at all.
        let mirrored = [(16.0, -10.0), (16.0, 10.0), (0.0, 0.0)];
        assert!(sd_triangle(12.0, 0.0, &mirrored) < 0.0, "mirrored centroid should be inside");
        assert!(sd_triangle(20.0, 0.0, &mirrored) > 0.0, "right of the mirrored base");
        assert!(sd_triangle(-4.0, 0.0, &mirrored) > 0.0, "left of the mirrored apex");
    }

    /// Rasterise one transport glyph into a 40x40 buffer, box at (8,8)-(32,32).
    fn icon_ink(icon: layout::Icon) -> Vec<u32> {
        let (w, h) = (40u32, 40u32);
        let mut buf = vec![0u32; (w * h) as usize];
        draw_icon(&mut buf, w, h, Rect::new(8.0, 8.0, 24.0, 24.0), icon, Color::rgb8(0, 0, 0), 1.0);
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
            assert!(l > 20 && r > 20, "{name} should ink both sides, got {l} left / {r} right");
        }
        assert!(half(&next, true) < half(&next, false), "next's bar is the thin side");
        assert!(half(&prev, false) < half(&prev, true), "prev's bar is the thin side");
    }

    #[test]
    fn premultiplied_output_never_exceeds_alpha() {
        let mut c = Premul { a: 0.0, r: 0.0, g: 0.0, b: 0.0 };
        c.over(0.5, Color::WHITE);
        assert!(c.r <= c.a + 1e-6 && c.a <= 0.5 + 1e-6);
    }

    #[test]
    fn renders_antialiased_edges_with_a_hole_in_the_corners() {
        let draws = scene(0.0, 0.0, true);
        let buf = render(232, 66, &draws, Reveal { lift: 0.0, alpha: 1.0 });

        let aa = aa_ratio(&buf);
        assert!(aa > 0.005, "expected anti-aliased edges, aa_ratio={aa}");
        assert_eq!(buf[0] >> 24, 0, "corner pixel must be transparent");

        let centre = buf[(33 * 232 + 116) as usize];
        let a = (centre >> 24) & 0xFF;
        assert!((246..=255).contains(&a), "centre should be ~97% opaque, got {a}");
        assert!((centre >> 16) & 0xFF > 200, "centre should read near-white");
    }

    #[test]
    fn hidden_island_is_fully_transparent() {
        let draws = scene(0.0, 0.0, true);
        let buf = render(232, 66, &draws, Reveal { lift: 0.0, alpha: 0.0 });
        assert!(buf.iter().all(|p| p >> 24 == 0), "a hidden island must composite to nothing");
    }

    #[test]
    fn reveal_progress_scales_opacity_monotonically() {
        let draws = scene(0.0, 0.0, true);
        let peak = |shown: f32| {
            render(232, 66, &draws, Reveal { lift: (1.0 - shown) * 7.0, alpha: shown })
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
        let buf = render(w, h, &draws, Reveal { lift: 0.0, alpha: 1.0 });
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
        let buf = render(w, h, &draws, Reveal { lift: 0.0, alpha: 1.0 });
        let th = theme::light();
        let accent = (
            (th.accent.r * 255.0) as u8,
            (th.accent.g * 255.0) as u8,
            (th.accent.b * 255.0) as u8,
        );
        let accent_px = count_near(&buf, accent, 40);
        assert!(accent_px > 200, "expected scrub fill and its knob, found {accent_px}");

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
        assert!(dark > 60, "expected transport glyphs, found {dark} dark pixels");
    }

    /// Drawing must stay proportionally cheap: the whole point of per-draw
    /// bounds is that a bigger surface does not mean a slower frame.
    #[test]
    fn drawing_outside_the_surface_does_not_panic() {
        let draws = scene(1.0, 0.5, true);
        // A surface far too small for the open bar: everything gets clipped.
        let buf = render(40, 20, &draws, Reveal { lift: 0.0, alpha: 1.0 });
        assert_eq!(buf.len(), 800);
    }
}
