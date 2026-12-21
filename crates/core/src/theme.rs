//! Theme tokens.
//!
//! v1 is light. Every colour the renderer uses comes from here so that adding a
//! dark theme later is a data change, not a refactor.

use crate::geometry::Color;

#[derive(Clone, Copy, Debug)]
pub struct Theme {
    /// The island body. Opaque: at 97 % the desktop bled through as ghost
    /// text and rounded rectangles from the window underneath (white text
    /// behind a near-white card shows as a lighter ghost, dark chrome as a
    /// grey cast). Translucency only earns its keep with a backdrop blur, which
    /// this compositor does not do yet — so it is one token away, not one
    /// refactor away.
    pub surface: Color,
    /// The island body as a four-stop gradient, painted across the shape
    /// instead of `surface` when present. The app fills it from the active
    /// named theme, so the compact island carries the same palette as the
    /// fullscreen surface; `None` keeps the flat `surface`.
    pub backdrop: Option<[Color; 4]>,
    /// 1 px hairline on the shape outline. Non-negotiable on white — without it
    /// a white island disappears into a white wallpaper.
    pub surface_edge: Color,
    /// Soft ambient shadow under the shape, same job as `surface_edge`.
    pub shadow: Color,
    pub text_primary: Color,
    pub text_secondary: Color,
    /// The single accent: progress fill, karaoke fill, active affordances.
    pub accent: Color,
    /// Un-sung karaoke remainder.
    pub unsung: Color,
    /// The scrub bar's unfilled run. Its own token because it is a control
    /// edge, not text: 3 px of 22 % black read as a stray rule, so it is a
    /// touch darker and a touch thicker than the karaoke remainder.
    pub scrub: Color,
    /// Level meter bars.
    pub meter: Color,
}

/// Apple-ish blue. Overridden per-track by the artwork-derived tint once the
/// palette extractor lands; this is the fallback and the app accent.
pub fn default_accent() -> Color {
    Color::rgb8(0x0A, 0x84, 0xFF)
}

pub fn light() -> Theme {
    Theme {
        surface: Color::rgb8(0xFF, 0xFF, 0xFF),
        backdrop: None,
        // Bumped from 8%: on a white desktop an all-white card with a faint
        // edge reads as one flat white blob, which is exactly how the first
        // live build looked.
        surface_edge: Color::BLACK.with_alpha(0.11),
        shadow: Color::BLACK.with_alpha(0.14),
        text_primary: Color::rgb8(0x0A, 0x0A, 0x0A),
        text_secondary: Color::rgb8(0x6B, 0x6B, 0x6B),
        accent: default_accent(),
        unsung: Color::rgb8(0x0A, 0x0A, 0x0A).with_alpha(0.22),
        scrub: Color::rgb8(0x0A, 0x0A, 0x0A).with_alpha(0.28),
        meter: Color::rgb8(0x0A, 0x0A, 0x0A).with_alpha(0.55),
    }
}

/// Maximum saturation for an artwork-derived tint. On white, anything above
/// this reads as a stain rather than a glow.
pub const TINT_MAX_SAT: f32 = 0.18;
/// Maximum alpha for the tint layer. Only ever painted behind the lyric block.
pub const TINT_MAX_ALPHA: f32 = 0.10;

/// Turn an artwork's average colour into something safe to show on white:
/// keep the hue, clamp saturation hard, push lightness up, cap opacity.
pub fn ambient_tint(art_average: Color) -> Color {
    let (h, s, _l) = rgb_to_hsl(art_average);
    let s = s.min(TINT_MAX_SAT);
    let l = 0.94;
    let mut c = hsl_to_rgb(h, s, l);
    c.a = TINT_MAX_ALPHA;
    c
}

/// Mix two accents for the morph, e.g. previous track → current track.
pub fn blend(a: Color, b: Color, t: f32) -> Color {
    a.lerp(b, t)
}

fn rgb_to_hsl(c: Color) -> (f32, f32, f32) {
    let max = c.r.max(c.g).max(c.b);
    let min = c.r.min(c.g).min(c.b);
    let l = (max + min) * 0.5;
    let d = max - min;
    if d <= f32::EPSILON {
        return (0.0, 0.0, l);
    }
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let h = if max == c.r {
        ((c.g - c.b) / d).rem_euclid(6.0)
    } else if max == c.g {
        (c.b - c.r) / d + 2.0
    } else {
        (c.r - c.g) / d + 4.0
    };
    (h / 6.0, s, l)
}

fn hsl_to_rgb(h: f32, s: f32, l: f32) -> Color {
    if s <= f32::EPSILON {
        return Color {
            r: l,
            g: l,
            b: l,
            a: 1.0,
        };
    }
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    let hue = |mut t: f32| {
        t = t.rem_euclid(1.0);
        if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 0.5 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        }
    };
    Color {
        r: hue(h + 1.0 / 3.0),
        g: hue(h),
        b: hue(h - 1.0 / 3.0),
        a: 1.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tint_is_always_safe_on_white() {
        // Vivid red, saturated green, near-black, near-white.
        for src in [
            Color::rgb8(255, 0, 0),
            Color::rgb8(0, 200, 40),
            Color::rgb8(10, 10, 10),
            Color::rgb8(250, 250, 250),
            Color::rgb8(90, 40, 200),
        ] {
            let t = ambient_tint(src);
            assert!(t.a <= TINT_MAX_ALPHA + 1e-6, "alpha {}", t.a);
            let (_, s, l) = rgb_to_hsl(t);
            assert!(s <= TINT_MAX_SAT + 1e-4, "saturation {s} for {src:?}");
            assert!(l > 0.85, "tint too dark: {l}");
        }
    }

    #[test]
    fn hsl_roundtrip_is_stable() {
        for src in [Color::rgb8(12, 130, 255), Color::rgb8(200, 30, 90)] {
            let (h, s, l) = rgb_to_hsl(src);
            let back = hsl_to_rgb(h, s, l);
            assert!((back.r - src.r).abs() < 1e-3);
            assert!((back.g - src.g).abs() < 1e-3);
            assert!((back.b - src.b).abs() < 1e-3);
        }
    }

    #[test]
    fn body_text_on_white_is_readable() {
        let theme = light();
        // Contrast ratio, WCAG 2.1 (needs linearised luminance, not raw sRGB).
        let ratio = |a: Color, b: Color| {
            let (la, lb) = (a.relative_luminance(), b.relative_luminance());
            let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
            (hi + 0.05) / (lo + 0.05)
        };
        assert!(ratio(theme.text_primary, theme.surface) > 15.0);
        assert!(
            ratio(theme.text_secondary, theme.surface) > 4.5,
            "secondary fails AA"
        );
    }
}
