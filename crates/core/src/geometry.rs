//! Geometry and colour primitives shared by layout and the renderer.

/// Axis-aligned rectangle in logical (DPI-independent) pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const ZERO: Rect = Rect {
        x: 0.0,
        y: 0.0,
        w: 0.0,
        h: 0.0,
    };

    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(self) -> f32 {
        self.y + self.h
    }

    pub fn mid_x(self) -> f32 {
        self.x + self.w * 0.5
    }

    pub fn mid_y(self) -> f32 {
        self.y + self.h * 0.5
    }

    pub fn is_empty(self) -> bool {
        self.w <= 0.0 || self.h <= 0.0
    }

    pub fn inset(self, d: f32) -> Rect {
        Rect::new(
            self.x + d,
            self.y + d,
            (self.w - d * 2.0).max(0.0),
            (self.h - d * 2.0).max(0.0),
        )
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }

    pub fn lerp(self, to: Rect, t: f32) -> Rect {
        Rect::new(
            lerp(self.x, to.x, t),
            lerp(self.y, to.y, t),
            lerp(self.w, to.w, t),
            lerp(self.h, to.h, t),
        )
    }
}

/// Per-corner radii. Kept per-corner even though the island currently uses a
/// uniform radius, because the notch look needs square top corners.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Radii {
    pub tl: f32,
    pub tr: f32,
    pub br: f32,
    pub bl: f32,
}

impl Radii {
    pub const ZERO: Radii = Radii {
        tl: 0.0,
        tr: 0.0,
        br: 0.0,
        bl: 0.0,
    };

    pub fn all(r: f32) -> Self {
        Self {
            tl: r,
            tr: r,
            br: r,
            bl: r,
        }
    }

    pub fn lerp(self, to: Radii, t: f32) -> Self {
        Self {
            tl: lerp(self.tl, to.tl, t),
            tr: lerp(self.tr, to.tr, t),
            br: lerp(self.br, to.br, t),
            bl: lerp(self.bl, to.bl, t),
        }
    }
}

/// Straight (non-premultiplied) alpha, components in `0.0..=1.0`.
/// The renderer premultiplies once, at upload time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Color {
    pub const TRANSPARENT: Color = Color {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 0.0,
    };
    pub const BLACK: Color = Color {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 1.0,
    };
    pub const WHITE: Color = Color {
        r: 1.0,
        g: 1.0,
        b: 1.0,
        a: 1.0,
    };

    pub fn rgb8(r: u8, g: u8, b: u8) -> Self {
        Self::rgba8(r, g, b, 255)
    }

    pub fn rgba8(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self {
            r: r as f32 / 255.0,
            g: g as f32 / 255.0,
            b: b as f32 / 255.0,
            a: a as f32 / 255.0,
        }
    }

    pub fn with_alpha(self, a: f32) -> Self {
        Self {
            a: a.clamp(0.0, 1.0),
            ..self
        }
    }

    pub fn scale_alpha(self, k: f32) -> Self {
        self.with_alpha(self.a * k)
    }

    pub fn lerp(self, to: Color, t: f32) -> Self {
        Self {
            r: lerp(self.r, to.r, t),
            g: lerp(self.g, to.g, t),
            b: lerp(self.b, to.b, t),
            a: lerp(self.a, to.a, t),
        }
    }

    /// Premultiplied RGBA, the format every Windows compositor path wants.
    pub fn premultiplied(self) -> [f32; 4] {
        [self.r * self.a, self.g * self.a, self.b * self.a, self.a]
    }

    /// Relative luminance, Rec. 709, on raw sRGB values. Cheap perceptual
    /// brightness only — for contrast assertions use [`Color::relative_luminance`].
    pub fn luminance(self) -> f32 {
        0.2126 * self.r + 0.7152 * self.g + 0.0722 * self.b
    }

    /// WCAG 2.1 relative luminance, with sRGB linearisation. This is the one
    /// that produces correct contrast ratios; the naive version above is off by
    /// more than 2x on mid-greys (#6B6B6B reads as 2.2:1 instead of 5.3:1).
    pub fn relative_luminance(self) -> f32 {
        fn lin(c: f32) -> f32 {
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * lin(self.r) + 0.7152 * lin(self.g) + 0.0722 * lin(self.b)
    }

    /// Perceptual-ish brightness, for choosing text colour over artwork.
    pub fn is_light(self) -> bool {
        self.luminance() > 0.5
    }
}

pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Classic hermite ramp, clamped outside the edges.
pub fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    if (edge1 - edge0).abs() < f32::EPSILON {
        return if x < edge0 { 0.0 } else { 1.0 };
    }
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Analytic rounded-rectangle hit test, used for `WM_NCHITTEST` so clicks that
/// land in the transparent corners fall through to whatever is underneath
/// instead of being swallowed by our window.
pub fn hit_rounded(rect: Rect, radius: f32, px: f32, py: f32) -> bool {
    if !rect.contains(px, py) {
        return false;
    }
    let r = radius.max(0.0).min(rect.w * 0.5).min(rect.h * 0.5);
    if r <= 0.0 {
        return true;
    }
    let cx = px.clamp(rect.x + r, rect.right() - r);
    let cy = py.clamp(rect.y + r, rect.bottom() - r);
    let dx = px - cx;
    let dy = py - cy;
    dx * dx + dy * dy <= r * r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_lerp_endpoints() {
        let a = Rect::new(0.0, 0.0, 10.0, 20.0);
        let b = Rect::new(100.0, 40.0, 30.0, 60.0);
        assert_eq!(a.lerp(b, 0.0), a);
        assert_eq!(a.lerp(b, 1.0), b);
        assert_eq!(a.lerp(b, 0.5), Rect::new(50.0, 20.0, 20.0, 40.0));
    }

    #[test]
    fn premultiply_matches_alpha() {
        let c = Color::rgb8(255, 0, 0).with_alpha(0.5);
        let [r, g, b, a] = c.premultiplied();
        assert!((a - 0.5).abs() < 1e-6);
        assert!((r - 0.5).abs() < 1e-6);
        assert!(g.abs() < 1e-6 && b.abs() < 1e-6);
    }

    #[test]
    fn hit_test_rejects_transparent_corners() {
        let pill = Rect::new(0.0, 0.0, 200.0, 34.0);
        // Dead centre and mid-edges are inside.
        assert!(hit_rounded(pill, 17.0, 100.0, 17.0));
        assert!(hit_rounded(pill, 17.0, 1.0, 17.0));
        // The extreme corners are not.
        assert!(!hit_rounded(pill, 17.0, 0.5, 0.5));
        assert!(!hit_rounded(pill, 17.0, 199.5, 33.5));
        // Radius 0 behaves like a plain rect.
        assert!(hit_rounded(pill, 0.0, 0.5, 0.5));
    }

    #[test]
    fn smoothstep_clamps() {
        assert_eq!(smoothstep(0.0, 1.0, -5.0), 0.0);
        assert_eq!(smoothstep(0.0, 1.0, 5.0), 1.0);
        assert!((smoothstep(0.0, 1.0, 0.5) - 0.5).abs() < 1e-6);
    }
}
