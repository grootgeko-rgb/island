//! Gradient stops for the liquid backdrop: dominant album-art colours,
//! dark-clamped so white lyric text keeps its contrast, with the Mist palette
//! as the fallback when a track has no thumbnail.
//!
//! The named fullscreen theme (always active - the default is the first) now
//! owns the backdrop gradient, so it overrides this artwork-derived palette at
//! runtime. The extraction is kept, tested and allowed to be unwired rather
//! than deleted: it is the palette the theme overrides, and a future theme-less
//! mode would use it again.
//!
//! All colours are sRGB triples. The shader receives them as `0xRRGGBB`
//! words; nothing here depends on the track, so any cover exercises it.

#![allow(dead_code)]

use island_core::Artwork;

/// The Mist palette, dark to light, mirrored by
/// `mist::PALETTE`. The default gradient when there is no album art.
pub const MIST: [[u8; 3]; 4] = [
    [0x0b, 0x0c, 0x10],
    [0x49, 0x48, 0x78],
    [0xa7, 0x8a, 0xcb],
    [0xd8, 0xc2, 0xf3],
];

/// Highest relative luminance a stop may have while white text keeps 7:1:
/// `1.05 / (L + 0.05) >= 7` gives `L <= 0.10`.
pub const MAX_STOP_LUMINANCE: f32 = 0.10;

/// Pack a stop for the snapshot / shader constant buffer.
pub fn pack(c: [u8; 3]) -> u32 {
    u32::from_be_bytes([0, c[0], c[1], c[2]])
}

/// WCAG relative luminance of an sRGB colour.
pub fn luminance(c: [u8; 3]) -> f32 {
    fn channel(v: u8) -> f32 {
        let s = v as f32 / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(c[0]) + 0.7152 * channel(c[1]) + 0.0722 * channel(c[2])
}

/// WCAG contrast ratio of white text on `c`. The palette's contract is stated
/// in terms of it, so it is the tests' assertion helper.
#[cfg(test)]
pub fn white_contrast(c: [u8; 3]) -> f32 {
    1.05 / (luminance(c) + 0.05)
}

/// Uniform scale, rounded down so the result can never be brighter than the
/// searched factor.
fn scale(c: [u8; 3], k: f32) -> [u8; 3] {
    c.map(|v| (v as f32 * k).floor().clamp(0.0, 255.0) as u8)
}

/// Largest uniform scale of `c` whose luminance stays at or below `target`.
fn scale_to(c: [u8; 3], target: f32) -> [u8; 3] {
    if luminance(c) <= target {
        return c;
    }
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    for _ in 0..24 {
        let mid = (lo + hi) * 0.5;
        if luminance(scale(c, mid)) <= target {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    scale(c, lo)
}

/// Darken `c` until white text on it reaches 7:1, keeping its hue.
pub fn clamp_luminance(c: [u8; 3], max: f32) -> [u8; 3] {
    scale_to(c, max)
}

/// The Mist fallback as the shader receives it: the Mist hues, every
/// stop under the legibility ceiling.
pub fn fallback() -> [[u8; 3]; 4] {
    MIST.map(|c| clamp_luminance(c, MAX_STOP_LUMINANCE))
}

fn sq_dist(a: &[u8; 3], b: &[u8; 3]) -> u32 {
    a.iter()
        .zip(b)
        .map(|(x, y)| {
            let d = *x as i32 - *y as i32;
            (d * d) as u32
        })
        .sum()
}

/// Up to `n` dominant colours, most frequent first, near-duplicates merged.
fn dominant(art: &Artwork, n: usize) -> Vec<[u8; 3]> {
    const BUCKETS: usize = 16 * 16 * 16;
    let mut count = vec![0u32; BUCKETS];
    let mut sums = vec![[0u64; 3]; BUCKETS];
    for &p in &art.pixels {
        if p >> 24 < 32 {
            continue; // a transparent pixel carries no colour
        }
        let (r, g, b) = ((p >> 16) as u8, (p >> 8) as u8, p as u8);
        let key = ((r as usize >> 4) << 8) | ((g as usize >> 4) << 4) | (b as usize >> 4);
        count[key] += 1;
        sums[key][0] += r as u64;
        sums[key][1] += g as u64;
        sums[key][2] += b as u64;
    }
    let mut ranked: Vec<(u32, [u8; 3])> = count
        .iter()
        .zip(&sums)
        .filter(|(n, _)| **n > 0)
        .map(|(&n, s)| {
            let n64 = n as u64;
            (
                n,
                [(s[0] / n64) as u8, (s[1] / n64) as u8, (s[2] / n64) as u8],
            )
        })
        .collect();
    ranked.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut out: Vec<[u8; 3]> = Vec::with_capacity(n);
    for (_, c) in ranked {
        if out.iter().any(|o| sq_dist(o, &c) < 48 * 48) {
            continue;
        }
        out.push(c);
        if out.len() == n {
            break;
        }
    }
    out
}

/// The compact island's colours when it follows album art: the dark body stops
/// plus one vivid accent taken from the same cover.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoverPalette {
    /// Four dark stops, darkest first: the body gradient (and the flat base in
    /// reduced motion).
    pub stops: [[u8; 3]; 4],
    /// The cover's most vivid hue, lifted out of the dark: progress fill,
    /// karaoke fill and active affordances.
    pub accent: [u8; 3],
}

impl CoverPalette {
    /// The compact island's theme for this cover: the same tokens a named theme
    /// provides, with white ink on the dark stops and the cover's accent.
    ///
    /// Reduced motion keeps the same palette but flattens the body to a single
    /// stop, exactly as [`crate::themes::NamedTheme::island_theme`] does.
    pub fn island_theme(&self, reduced: bool) -> island_core::theme::Theme {
        use island_core::geometry::Color;
        let ink = Color::WHITE;
        let [r, g, b] = self.stops[1];
        island_core::theme::Theme {
            surface: Color::rgb8(r, g, b),
            backdrop: (!reduced).then(|| self.stops.map(|c| Color::rgb8(c[0], c[1], c[2]))),
            surface_edge: ink.with_alpha(0.16),
            shadow: Color::BLACK.with_alpha(0.30),
            text_primary: ink,
            text_secondary: ink.with_alpha(0.72),
            accent: Color::rgb8(self.accent[0], self.accent[1], self.accent[2]),
            unsung: ink.with_alpha(0.22),
            scrub: ink.with_alpha(0.28),
            meter: ink.with_alpha(0.55),
        }
    }
}

/// How saturated a colour looks, `0.0..=1.0`: the spread between its channels.
fn vividness(c: [u8; 3]) -> f32 {
    let max = c.iter().copied().max().unwrap_or(0) as f32;
    let min = c.iter().copied().min().unwrap_or(0) as f32;
    (max - min) / 255.0
}

/// Lift `c` towards white until it reaches `min` luminance. A cover's vivid hue
/// is often too dark to read as an accent on a dark body; this keeps the hue
/// and only adds light.
fn lift_to(c: [u8; 3], min: f32) -> [u8; 3] {
    if luminance(c) >= min {
        return c;
    }
    let mix = |t: f32| {
        c.map(|v| {
            (v as f32 + (255.0 - v as f32) * t)
                .round()
                .clamp(0.0, 255.0) as u8
        })
    };
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    for _ in 0..20 {
        let mid = (lo + hi) * 0.5;
        if luminance(mix(mid)) < min {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    mix(hi)
}

/// A dark compact-island palette derived from a cover's pixels: the body is
/// the same legible dark gradient the liquid backdrop uses, and the accent is
/// the most vivid dominant hue, lifted enough to show on it.
pub fn cover_palette(art: &Artwork) -> CoverPalette {
    let stops = from_artwork(art);
    let dominant = dominant(art, 4);
    let accent = dominant
        .iter()
        .copied()
        .max_by(|a, b| vividness(*a).total_cmp(&vividness(*b)))
        .map(|c| lift_to(c, 0.30))
        // A monochrome cover still gets an accent: the lightest stop, lifted.
        .unwrap_or_else(|| lift_to(stops[3], 0.30));
    CoverPalette { stops, accent }
}

/// Four stops from album art: a near-black anchor plus the dominant hues,
/// darkest first, every stop dark enough for white text.
pub fn from_artwork(art: &Artwork) -> [[u8; 3]; 4] {
    let mut dom = dominant(art, 3);
    if dom.is_empty() {
        return fallback();
    }
    dom.sort_by(|a, b| luminance(*a).total_cmp(&luminance(*b)));
    let darkest = dom[0];
    let lightest = *dom.last().expect("non-empty");
    let mut stops = [
        clamp_luminance(scale_to(darkest, 0.012), MAX_STOP_LUMINANCE),
        clamp_luminance(darkest, MAX_STOP_LUMINANCE),
        clamp_luminance(dom.get(1).copied().unwrap_or(darkest), MAX_STOP_LUMINANCE),
        clamp_luminance(lightest, MAX_STOP_LUMINANCE),
    ];
    // The clamp pins bright stops to the same ceiling, and u8 rounding can
    // then invert the last pair by one step. The gradient is dark to light by
    // contract, so keep it monotone.
    for i in 1..stops.len() {
        if luminance(stops[i]) < luminance(stops[i - 1]) {
            stops[i] = stops[i - 1];
        }
    }
    stops
}

#[cfg(test)]
mod tests {
    use super::*;

    fn art(w: u32, h: u32, pixels: Vec<u32>) -> Artwork {
        Artwork {
            width: w,
            height: h,
            pixels,
        }
    }

    /// The fallback is the Mist palette, and every stop is legible.
    ///
    /// Mist is no longer a named theme (the list is dense and starts at
    /// Riso), so this palette stands alone rather than equalling the first
    /// theme's gradient: it is the gradient the extractor falls back
    /// to, and the test pins its exact hues.
    #[test]
    fn the_mist_fallback_is_the_mist_palette() {
        assert_eq!(MIST[0], [0x0b, 0x0c, 0x10]);
        assert_eq!(MIST[1], [0x49, 0x48, 0x78]);
        assert_eq!(MIST[2], [0xa7, 0x8a, 0xcb]);
        assert_eq!(MIST[3], [0xd8, 0xc2, 0xf3]);
        let stops = fallback();
        // The two dark stops are already under the ceiling: unchanged.
        assert_eq!(stops[0], MIST[0]);
        assert_eq!(stops[1], MIST[1]);
        for c in stops {
            assert!(
                white_contrast(c) >= 7.0 - 1e-4,
                "{c:?} is {}:1",
                white_contrast(c)
            );
        }
    }

    /// Bright inputs come out dark enough for 7:1 white text, and a colour
    /// already under the ceiling is untouched.
    #[test]
    fn the_luminance_clamp_keeps_white_text_at_seven_to_one() {
        for c in [
            [255, 255, 255],
            [255, 255, 0],
            [255, 0, 255],
            [0, 255, 255],
            [0xd8, 0xc2, 0xf3],
            [128, 128, 128],
        ] {
            let out = clamp_luminance(c, MAX_STOP_LUMINANCE);
            assert!(
                luminance(out) <= MAX_STOP_LUMINANCE + 1e-6,
                "{c:?} -> {out:?}"
            );
            assert!(
                white_contrast(out) >= 7.0 - 1e-4,
                "{c:?} -> {out:?} is {}:1",
                white_contrast(out)
            );
        }
        assert_eq!(
            clamp_luminance([10, 10, 10], MAX_STOP_LUMINANCE),
            [10, 10, 10]
        );
    }

    /// Dominant hues survive; the stops are ordered dark to light and legible.
    #[test]
    fn artwork_stops_are_dominant_dark_and_ordered() {
        let mut pixels = vec![0xFFFF_0000u32; 32 * 32];
        for (i, p) in pixels.iter_mut().enumerate() {
            if i % 2 == 0 {
                *p = 0xFF00_00FF;
            }
        }
        // A handful of green pixels must not beat the dominant halves.
        for p in pixels.iter_mut().take(8) {
            *p = 0xFF00_FF00;
        }
        let art = art(32, 32, pixels);
        let stops = from_artwork(&art);
        for c in stops {
            assert!(
                white_contrast(c) >= 7.0 - 1e-4,
                "{c:?} is {}:1",
                white_contrast(c)
            );
        }
        let ls: Vec<f32> = stops.iter().map(|c| luminance(*c)).collect();
        assert!(ls[0] <= ls[1] && ls[1] <= ls[2] && ls[2] <= ls[3], "{ls:?}");
        // Red and blue are both represented, in some order.
        let reddish = stops.iter().any(|c| c[0] > c[2]);
        let bluish = stops.iter().any(|c| c[2] > c[0]);
        assert!(reddish && bluish, "lost a dominant hue: {stops:?}");
    }

    /// No thumbnail means the Mist fallback, not black.
    #[test]
    fn empty_artwork_falls_back_to_mist() {
        assert_eq!(from_artwork(&art(0, 0, Vec::new())), fallback());
        // Fully transparent pixels are the same as no pixels.
        assert_eq!(from_artwork(&art(2, 2, vec![0x0012_3456; 4])), fallback());
    }

    /// Packing is the shader's `0xRRGGBB`.
    #[test]
    fn stops_pack_as_rgb_words() {
        assert_eq!(pack([0x0b, 0x0c, 0x10]), 0x000b_0c10);
        assert_eq!(pack([0xd8, 0xc2, 0xf3]), 0x00d8_c2f3);
    }

    /// The compact island's cover palette follows the pixels: a red cover and
    /// a blue one resolve to different dark stops and different accents, and
    /// every stop stays legible under white ink.
    #[test]
    fn the_cover_palette_follows_the_pixels() {
        let red = cover_palette(&art(8, 8, vec![0xFFFF_0000; 64]));
        let blue = cover_palette(&art(8, 8, vec![0xFF00_00FF; 64]));
        assert_ne!(red.stops, blue.stops);
        assert_ne!(red.accent, blue.accent);
        assert!(
            red.accent[0] > red.accent[2],
            "the red accent must stay red"
        );
        assert!(
            blue.accent[2] > blue.accent[0],
            "the blue accent must stay blue"
        );
        for stop in red.stops.into_iter().chain(blue.stops) {
            assert!(
                white_contrast(stop) >= 7.0 - 1e-4,
                "{stop:?} is {}:1 under white ink",
                white_contrast(stop)
            );
        }
        // The theme exposes the same stops, flat under reduced motion.
        let themed = red.island_theme(false);
        assert_eq!(
            themed.backdrop,
            Some(
                red.stops
                    .map(|c| island_core::geometry::Color::rgb8(c[0], c[1], c[2]))
            )
        );
        assert_eq!(red.island_theme(true).backdrop, None);
    }
}
