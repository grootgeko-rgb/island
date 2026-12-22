//! The Mist backdrop: a small plasma with a beat ripple and a vignette,
//! rendered in software and stretched over the fullscreen surface.
//!
//! The palette, the drift rate and the ripple shape come from the Mist theme
//! itself. Everything here is plain pixel
//! math into a byte buffer: the GDI surface that owns the DIB lives in
//! `fullscreen.rs`, so this module is testable without a window.

/// Logical size: the shader runs at a quarter of 960x540.
pub const WIDTH: usize = 240;
pub const HEIGHT: usize = 135;

/// Pixels per unit of the normalized coordinate system.
pub const SCALE: f32 = 100.0;

/// The default palette: the first named theme, dark to light. The shader
/// itself takes any four-stop palette - the active named theme's gradient -
/// so this is only the fallback and the reduced-motion base.
const DEFAULT_PALETTE: [[u8; 3]; 4] = crate::themes::THEMES[0].gradient;

/// The solid backdrop for reduced motion: the default palette's dark end.
pub const BASE: [u8; 3] = DEFAULT_PALETTE[0];

/// Drift speed, in normalized units per second (`r=t*.26`).
pub const DRIFT_PER_SEC: f32 = 0.26;

/// Ripple life in seconds. The ripple is beat-locked (`f=t%1`, one cycle
/// per beat); an onset-driven ripple needs a fixed life instead.
pub const LIFE: f32 = 0.6;

/// How far the ripple has travelled at the end of its life, in normalized
/// radius. At phase 1 it is 1.6 half-widths out: off the buffer.
const RADIUS: f32 = 1.6;

/// Ripple amplitude at phase 0, before the onset peak scales it.
const AMP: f32 = 0.30;

/// Ripple width: `exp(-WIDTH_SQ * w * w)`.
const WIDTH_SQ: f32 = 32.0;

/// Highest onset peak the ripple will use. The peak is `E/avg_E`, so a kick
/// out of digital silence is orders of magnitude; unclamped, one beat would
/// saturate the whole buffer to the highlight colour.
pub const PEAK_MAX: f32 = 2.5;

/// Longest frame delta the backdrop will believe: a debugger pause or a
/// minimized window must not teleport the drift or finish a ripple.
pub const DT_MAX: f32 = 0.1;

/// Whether the animated backdrop runs this frame: reduced motion opts out.
pub fn animated(reduced: bool) -> bool {
    !reduced
}

/// The ripple amplitude for an onset peak, clamped.
pub fn onset_amp(peak: f32) -> f32 {
    if peak.is_finite() {
        peak.clamp(0.0, PEAK_MAX)
    } else {
        0.0
    }
}

/// Seconds since the previous paint, clamped.
pub fn paint_dt(prev: Option<std::time::Instant>, now: std::time::Instant) -> f32 {
    match prev {
        Some(prev) => now.duration_since(prev).as_secs_f32().clamp(0.0, DT_MAX),
        None => 0.0,
    }
}

/// The plasma field at normalized coordinates, in roughly `[-0.1, 1.1]`.
///
/// The three band terms with the drift folded in. Written as a
/// sum of separable products so the caller can precompute per-row and
/// per-column tables: per pixel it is five multiplies and five adds. This is
/// the test oracle for the table form used by `render`.
#[cfg(test)]
pub fn plasma(u: f32, v: f32, drift: f32) -> f32 {
    0.48 + 0.25 * (3.0 * u + drift).sin() * (4.0 * v - drift).cos()
        + 0.21 * (2.0 * u + 4.0 * v + drift).cos()
        + 0.08 * (5.0 * u - 3.0 * v - drift).sin()
}

/// The ripple's added field at normalized distance `d`: a ring that starts at
/// the centre and travels outwards, fading as it goes.
pub fn ripple(d: f32, phase: f32) -> f32 {
    let phase = phase.clamp(0.0, 1.0);
    let w = d - phase * RADIUS;
    AMP * (-WIDTH_SQ * w * w).exp() * (1.0 - phase)
}

/// The backdrop's band weighting: the reading band is deliberately the
/// darkest part of the surface, brightening to full at the top and bottom
/// edges. `d` is the normalized distance from the centre row - 0 in the band,
/// 1 at the edge, clamped beyond - matching the `rim` term in `render`.
///
/// This is the inverted vignette of the current look; the old radial
/// darkening curve is gone.
#[cfg(test)]
pub fn vignette(d: f32) -> f32 {
    0.38 + 0.62 * d.clamp(0.0, 1.0)
}

/// Palette lookup: `n` in band units (0..3) with linear interpolation. The
/// palette is the active theme's four gradient stops, so the backdrop is the
/// named look, not a fixed Mist.
pub fn shade(palette: &[[u8; 3]; 4], n: f32) -> [u8; 3] {
    let l = (n * 3.0).clamp(0.0, 2.999);
    let i = l as usize;
    let f = l - i as f32;
    let (a, b) = (palette[i], palette[i + 1]);
    [
        (a[0] as f32 + (b[0] as f32 - a[0] as f32) * f).round() as u8,
        (a[1] as f32 + (b[1] as f32 - a[1] as f32) * f).round() as u8,
        (a[2] as f32 + (b[2] as f32 - a[2] as f32) * f).round() as u8,
    ]
}

/// Two opposing pools per band. Pack centre, radius and displacement into
/// the same float4 for the software painter and the pixel shader.
pub fn pools(aspect: f32, t: f32, levels: [f32; 3]) -> [[f32; 4]; 6] {
    std::array::from_fn(|i| {
        let b = i % 3;
        let side = if i < 3 { -1. } else { 1. };
        let a = levels[b];
        let phase = t * (b + 1) as f32 + i as f32 * 2.4;
        let x = (b as f32 - 1.) * 0.35 + 0.065 * phase.sin() + 0.045 * a * (phase + 1.).cos();
        let y = 0.395 + 0.067 * phase.cos() - a * [0.14, 0.10, 0.08][b];
        let radius = [0.34, 0.26, 0.23][b]
            * (0.95 + 0.09 * phase.sin() + a * 0.28)
            * aspect.clamp(0.65, 1.6).sqrt()
            * 0.86;
        [side * x * aspect, side * y, radius, a]
    })
}

/// Low-resolution fallback. A shared displacement bends the boundaries
/// between the pools, which blend by density where they meet.
pub fn render_tide(buf: &mut [u8], aspect: f32, t: f32, levels: [f32; 3]) {
    let palette = crate::themes::THEMES[crate::themes::TIDE].gradient;
    let sources = pools(aspect, t, levels);
    for (i, pixel) in buf.chunks_exact_mut(4).enumerate() {
        let x = ((i % WIDTH) as f32 + 0.5) / WIDTH as f32 - 0.5;
        let y = ((i / WIDTH) as f32 + 0.5) / HEIGHT as f32 - 0.5;
        let u = x * aspect + 0.064 * (9. * y + t).sin();
        let v = y + 0.065 * (7. * u - t).sin() + 0.022 * (17. * u + 2. * t).cos();
        let mut rgb = [0.; 3];
        let mut total = 0.;
        for (j, [cx, cy, r, a]) in sources.iter().copied().enumerate() {
            let d = ((u - cx).hypot(v - cy) / r - 0.17 * a * (23. * (u + v) + a * 6.).sin()).abs();
            let w = (1. + a * 0.45) / (1. + d.powi(4) * 2.);
            total += w;
            for k in 0..3 {
                rgb[k] += w * palette[1 + j % 3][k] as f32;
            }
        }
        let rim = ((y.abs() - 0.06) * 2.7).clamp(0., 1.);
        let glow = (1.45 * total).min(1.) * (0.22 + 0.78 * rim);
        for k in 0..3 {
            let base = palette[0][k] as f32;
            pixel[2 - k] = (base + (rgb[k] / total.max(0.001) - base) * glow) as u8;
        }
        pixel[3] = 255;
    }
}

#[cfg(test)]
#[test]
fn tide_responds_to_each_band_and_keeps_the_centre_dark() {
    let mut idle = vec![0; WIDTH * HEIGHT * 4];
    render_tide(&mut idle, 1.78, 1., [0.; 3]);
    for i in 0..3 {
        let mut buf = idle.clone();
        let mut levels = [0.; 3];
        levels[i] = 1.;
        render_tide(&mut buf, 1.78, 1., levels);
        assert!(
            idle.iter()
                .zip(&buf)
                .filter(|(a, b)| a.abs_diff(**b) > 15)
                .count()
                > 1500
        );
        let row = HEIGHT / 2 * WIDTH * 4;
        assert!(buf[row..row + WIDTH * 4]
            .chunks_exact(4)
            .all(|p| p[..3].iter().all(|v| *v < 85)));
    }
}

/// The software renderer: a reusable set of per-pixel and per-row tables.
pub struct Mist {
    w: usize,
    h: usize,
    scale: f32,
    /// Normalized distance from the centre, per pixel: static.
    dist: Vec<f32>,
    // Per-frame tables with the drift folded in. Recomputed each frame:
    // ~1100 sin/cos, negligible next to 32k pixels.
    col_1: Vec<f32>, // sin(3u + r)
    col_2: Vec<f32>, // cos(2u)
    col_3: Vec<f32>, // sin(2u)
    col_4: Vec<f32>, // sin(5u - r)
    col_5: Vec<f32>, // cos(5u - r)
    row_1: Vec<f32>, // cos(4v - r)
    row_2: Vec<f32>, // cos(4v + r)
    row_3: Vec<f32>, // sin(4v + r)
    row_4: Vec<f32>, // cos(3v)
    row_5: Vec<f32>, // sin(3v)
}

impl Mist {
    pub fn new(w: usize, h: usize, scale: f32) -> Self {
        let (cx, cy) = (w as f32 * 0.5, h as f32 * 0.5);
        let mut dist = vec![0.0; w * h];
        for y in 0..h {
            for x in 0..w {
                let u = (x as f32 + 0.5 - cx) / scale;
                let v = (y as f32 + 0.5 - cy) / scale;
                dist[y * w + x] = (u * u + v * v).sqrt();
            }
        }
        Self {
            w,
            h,
            scale,
            dist,
            col_1: vec![0.0; w],
            col_2: vec![0.0; w],
            col_3: vec![0.0; w],
            col_4: vec![0.0; w],
            col_5: vec![0.0; w],
            row_1: vec![0.0; h],
            row_2: vec![0.0; h],
            row_3: vec![0.0; h],
            row_4: vec![0.0; h],
            row_5: vec![0.0; h],
        }
    }

    fn table_plasma(&self, x: usize, y: usize) -> f32 {
        0.48 + 0.25 * self.col_1[x] * self.row_1[y]
            + 0.21 * (self.col_2[x] * self.row_2[y] - self.col_3[x] * self.row_3[y])
            + 0.08 * (self.col_4[x] * self.row_4[y] - self.col_5[x] * self.row_5[y])
    }

    /// Render one frame into `buf` (BGRA, `w*h*4` bytes).
    ///
    /// `ripple` is `(phase, amplitude)` while a ripple is alive. The ripple
    /// branch is one bool checked per pixel; it is uniform for the whole frame,
    /// so the predictor skips the exp entirely when no ripple is running.
    pub fn render(
        &mut self,
        buf: &mut [u8],
        drift: f32,
        beat: Option<(f32, f32)>,
        palette: &[[u8; 3]; 4],
    ) {
        assert_eq!(buf.len(), self.w * self.h * 4);
        let (w, h, scale) = (self.w, self.h, self.scale);
        let (cx, cy) = (w as f32 * 0.5, h as f32 * 0.5);
        for x in 0..w {
            let u = (x as f32 + 0.5 - cx) / scale;
            self.col_1[x] = (3.0 * u + drift).sin();
            self.col_2[x] = (2.0 * u).cos();
            self.col_3[x] = (2.0 * u).sin();
            self.col_4[x] = (5.0 * u - drift).sin();
            self.col_5[x] = (5.0 * u - drift).cos();
        }
        for y in 0..h {
            let v = (y as f32 + 0.5 - cy) / scale;
            self.row_1[y] = (4.0 * v - drift).cos();
            self.row_2[y] = (4.0 * v + drift).cos();
            self.row_3[y] = (4.0 * v + drift).sin();
            self.row_4[y] = (3.0 * v).cos();
            self.row_5[y] = (3.0 * v).sin();
        }
        let (phase, amp) = beat.map_or((0.0, 0.0), |(p, a)| (p.clamp(0.0, 1.0), a));
        let paper = *palette == crate::themes::THEMES[crate::themes::RISO].gradient;
        let night = *palette == crate::themes::THEMES[crate::themes::ASCII_NIGHT].gradient;
        let mut lights = [(0.0, 0.0, 0.0); 6];
        if !paper && !night {
            let spread = (w as f32 / h as f32 * 0.36).min(0.96);
            let (sn, cs) = drift.sin_cos();
            let size = 1.0 + 0.20 * amp.min(1.0) * (1.0 - phase);
            let centers = [
                (-spread + 0.075 * sn, -0.31 + 0.054 * cs, 0.245),
                (0.04 - 0.057 * cs, 0.40 - 0.064 * sn, 0.29),
                (spread - 0.075 * sn, -0.28 - 0.054 * cs, 0.20),
            ];
            for (i, (x, y, radius)) in centers.into_iter().enumerate() {
                let inv = 1.0 / (radius * size * h as f32);
                lights[i] = (cx + x * h as f32, cy + y * h as f32, inv);
                lights[i + 3] = (cx - x * h as f32, cy - y * h as f32, inv);
            }
        }
        let ripple_on = amp > 0.0 && phase < 1.0;
        for y in 0..h {
            for x in 0..w {
                let i = y * w + x;
                let n = self.table_plasma(x, y);
                let d = self.dist[i];
                let n = if ripple_on {
                    n + ripple(d, phase) * amp
                } else {
                    n
                };
                // Keep paper light under dark text. This fallback is only
                // 240x135, so use a small screen and simplified cross marks.
                let rim = ((y as f32 + 0.5 - cy).abs() / cy).min(1.0);
                let (rgb, vig) = if paper {
                    let dot = if (x + y) % 2 == 0 { 0.82 } else { 0.31 };
                    let weight = dot * (0.16 + 0.84 * rim * rim);
                    let ink = shade(palette, n * 0.66);
                    let mut rgb = palette[3];
                    for (c, pigment) in rgb.iter_mut().zip(ink) {
                        *c = (*c as f32 + weight * (pigment as f32 - *c as f32)) as u8;
                    }
                    (rgb, 1.0)
                } else if night {
                    let cross = (x % 4 == 1 && y % 5 < 3) || (y % 5 == 1 && x % 4 < 3);
                    let strength = if cross { 0.22 + 0.7 * rim } else { 0.12 };
                    (shade(palette, n), strength)
                } else {
                    let mut light = 0.06 + n * 0.34;
                    for (j, &(lx, ly, inv)) in lights.iter().enumerate() {
                        let dx = (x as f32 + 0.5 - lx) * inv;
                        let dy = (y as f32 + 0.5 - ly) * inv;
                        let weight = if j < 3 { 0.48 } else { 0.73 };
                        let falloff = 1.0 + 0.6 * (dx * dx + dy * dy);
                        light += weight / (falloff * falloff);
                    }
                    (shade(palette, light), 0.38 + 0.62 * rim)
                };
                let [r, g, b] = rgb;
                let o = i * 4;
                buf[o] = (b as f32 * vig).round() as u8;
                buf[o + 1] = (g as f32 * vig).round() as u8;
                buf[o + 2] = (r as f32 * vig).round() as u8;
                buf[o + 3] = 255;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn plasma_is_bounded_and_moves_with_drift() {
        for u in [-1.0, 0.0, 0.4, 1.2] {
            for v in [-0.7, 0.0, 0.6] {
                let at_rest = plasma(u, v, 0.0);
                assert!(at_rest > -0.1 && at_rest < 1.1, "plasma {at_rest}");
                assert!((plasma(u, v, 1.3) - at_rest).abs() > 1e-4, "drift matters");
            }
        }
    }

    /// Phase 0: the ring sits on the centre and the edge is untouched.
    #[test]
    fn the_ripple_starts_at_the_centre() {
        assert!((ripple(0.0, 0.0) - AMP).abs() < 1e-6);
        assert!(ripple(1.0, 0.0) < 1e-9, "edge: {}", ripple(1.0, 0.0));
    }

    /// Half-way: the ring has travelled to phase * radius and is halfway faded.
    #[test]
    fn the_ripple_travels_outwards_and_fades() {
        let ring = 0.5 * RADIUS;
        assert!((ripple(ring, 0.5) - AMP * 0.5).abs() < 1e-5);
        assert!(ripple(ring, 0.5) > ripple(ring + 0.4, 0.5));
        assert_eq!(ripple(0.0, 1.0), 0.0, "dead at the end of its life");
        assert!(ripple(0.0, 0.5) < ripple(0.0, 0.0));
    }

    /// The band weight is lowest through the reading band and rises to full
    /// at the edge: the inverse of a classic vignette.
    #[test]
    fn the_vignette_brightens_monotonically_to_the_edge() {
        assert!(
            (vignette(0.0) - 0.38).abs() < 1e-6,
            "the reading band is darkest"
        );
        let mut last = vignette(0.0);
        for step in 1..=14 {
            let d = step as f32 * 0.1;
            let v = vignette(d);
            assert!(v >= last - 1e-6, "not monotone at d={d}");
            last = v;
        }
        assert!((vignette(1.0) - 1.0).abs() < 1e-5);
        assert!((vignette(2.0) - 1.0).abs() < 1e-5, "clamped past the edge");
    }

    #[test]
    fn the_palette_walks_from_dark_to_highlight() {
        assert_eq!(shade(&DEFAULT_PALETTE, -0.5), DEFAULT_PALETTE[0]);
        assert_eq!(shade(&DEFAULT_PALETTE, 0.0), DEFAULT_PALETTE[0]);
        assert_eq!(
            shade(&DEFAULT_PALETTE, 1.0 / 3.0),
            DEFAULT_PALETTE[1],
            "exact band boundary"
        );
        assert_eq!(shade(&DEFAULT_PALETTE, 2.0 / 3.0), DEFAULT_PALETTE[2]);
        assert_eq!(shade(&DEFAULT_PALETTE, 1.0), DEFAULT_PALETTE[3]);
        assert_eq!(
            shade(&DEFAULT_PALETTE, 5.0),
            DEFAULT_PALETTE[3],
            "clamped at the top"
        );
    }

    /// The backdrop palette is the active theme's, not a fixed Mist: every
    /// named theme's four stops come back exactly at the band boundaries.
    #[test]
    fn the_shader_reproduces_each_named_theme() {
        for theme in crate::themes::THEMES {
            let p = &theme.gradient;
            for k in 0..4 {
                assert_eq!(shade(p, k as f32 / 3.0), p[k], "{} stop {k}", theme.name);
            }
            assert_eq!(shade(p, 1.0), p[3], "{} top", theme.name);
        }
    }

    #[test]
    fn an_onset_peak_is_clamped() {
        assert_eq!(onset_amp(100.0), PEAK_MAX);
        assert_eq!(onset_amp(0.3), 0.3);
        assert_eq!(onset_amp(-2.0), 0.0);
        assert_eq!(onset_amp(f32::NAN), 0.0);
    }

    #[test]
    fn the_frame_delta_is_clamped() {
        let t0 = Instant::now();
        assert_eq!(paint_dt(None, t0), 0.0);
        let dt = paint_dt(Some(t0), t0 + Duration::from_millis(16));
        assert!((dt - 0.016).abs() < 1e-5, "dt {dt}");
        assert_eq!(paint_dt(Some(t0), t0 + Duration::from_secs(5)), DT_MAX);
    }

    #[test]
    fn reduced_motion_skips_the_animated_backdrop() {
        assert!(!animated(true));
        assert!(animated(false));
        assert_eq!(BASE, crate::themes::THEMES[0].gradient[0]);
    }

    /// The buffer comes out BGRA with an opaque alpha, and is deterministic.
    #[test]
    fn the_buffer_is_opaque_bgra_and_deterministic() {
        let mut m = Mist::new(16, 9, 3.0);
        let mut a = vec![0u8; 16 * 9 * 4];
        let mut b = vec![0u8; 16 * 9 * 4];
        m.render(&mut a, 0.4, None, &DEFAULT_PALETTE);
        m.render(&mut b, 0.4, None, &DEFAULT_PALETTE);
        assert_eq!(a, b);
        for px in a.chunks_exact(4) {
            assert_eq!(px[3], 255);
        }
        assert!(a.iter().any(|&c| c != 0 && c != 255), "not a flat fill");
    }

    /// The ripple is a ring, not a centre lift: for a fixed phase its maximum
    /// is exactly where the ring has travelled, `phase * RADIUS`, and every
    /// other radius is dimmer.
    #[test]
    fn the_ripple_peaks_where_the_ring_is() {
        for phase in [0.0, 0.25, 0.5, 0.75] {
            let ring = phase * RADIUS;
            let peak = ripple(ring, phase);
            assert!(peak > 0.0, "phase {phase}: the ring is gone");
            for d in [0.0, ring - 0.05, ring + 0.05, ring + 0.2, ring + 0.5, 1.6] {
                if d < 0.0 {
                    continue;
                }
                assert!(
                    ripple(d, phase) <= peak + 1e-7,
                    "phase {phase}: d={d} beat the ring at {ring}"
                );
            }
        }
    }

    /// Away from the ring the ripple only decays: the envelope is a Gaussian
    /// centred on the ring, so every step outwards is strictly dimmer.
    #[test]
    fn the_ripple_falls_off_monotonically_outwards() {
        for phase in [0.0, 0.3, 0.6] {
            let ring = phase * RADIUS;
            let mut last = ripple(ring, phase);
            for step in 1..=8 {
                let d = ring + step as f32 * 0.08;
                let v = ripple(d, phase);
                assert!(v < last, "phase {phase}: d={d} did not fall from {last}");
                last = v;
            }
        }
    }

    /// The ring's peak fades with age: at the ring, `ripple` is
    /// `AMP * (1 - phase)`, so each later phase is strictly dimmer, and the
    /// ripple is dead at the end of its life.
    #[test]
    fn the_ripple_fades_as_it_ages() {
        let mut last = ripple(0.0, 0.0);
        for step in 1..=10 {
            let phase = step as f32 * 0.1;
            let v = ripple(phase * RADIUS, phase);
            assert!(v < last, "phase {phase}: grew from {last} to {v}");
            last = v;
        }
        assert_eq!(ripple(0.0, 1.0), 0.0, "dead at the end of its life");
    }

    #[test]
    fn a_zero_amplitude_ripple_changes_nothing() {
        let (w, h) = (12, 8);
        let mut m = Mist::new(w, h, 4.0);
        let mut plain = vec![0u8; w * h * 4];
        let mut zero = vec![0u8; w * h * 4];
        m.render(&mut plain, 0.9, None, &DEFAULT_PALETTE);
        m.render(&mut zero, 0.9, Some((0.2, 0.0)), &DEFAULT_PALETTE);
        assert_eq!(plain, zero);
    }

    #[test]
    fn the_table_renderer_matches_the_direct_formula() {
        let (w, h, scale, drift) = (9, 7, 4.0, 0.37);
        let mut m = Mist::new(w, h, scale);
        let mut buf = vec![0u8; w * h * 4];
        m.render(&mut buf, drift, None, &DEFAULT_PALETTE);
        for y in 0..h {
            for x in 0..w {
                let u = (x as f32 + 0.5 - w as f32 * 0.5) / scale;
                let v = (y as f32 + 0.5 - h as f32 * 0.5) / scale;
                assert!((m.table_plasma(x, y) - plasma(u, v, drift)).abs() < 1e-5);
            }
        }
    }

    /// The brightest regions stay outside the reading band, for the orb look.
    /// The default theme is Riso (a paper look) now, so name a theme that
    /// takes the orb branch explicitly.
    #[test]
    fn both_edges_glow_more_than_the_reading_band() {
        let palette = crate::themes::THEMES[crate::themes::SPEAKER].gradient;
        let mut m = Mist::new(WIDTH, HEIGHT, SCALE);
        let mut buf = vec![0; WIDTH * HEIGHT * 4];
        for drift in [0.0, 1.5, 3.0, 4.5] {
            m.render(&mut buf, drift, None, &palette);
            let energy = |row: usize| -> u32 {
                buf[row * WIDTH * 4..(row + 1) * WIDTH * 4]
                    .chunks_exact(4)
                    .map(|px| px[0] as u32)
                    .sum()
            };
            assert!(energy(20) > energy(HEIGHT / 2));
            assert!(energy(HEIGHT - 21) > energy(HEIGHT / 2));
        }
    }
}
