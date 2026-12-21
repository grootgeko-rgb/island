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

/// The default palette: the first named theme (Mist · Lilac Orbs), dark to
/// light. The shader itself takes any four-stop palette - the active named
/// theme's gradient - so this is only the fallback and the reduced-motion base.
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
const AMP: f32 = 0.19;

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

/// Radial darkening: 1.0 at the centre, 0.55 at the edge and beyond.
pub fn vignette(d: f32) -> f32 {
    let t = ((d - 0.45) / (1.4 - 0.45)).clamp(0.0, 1.0);
    1.0 - 0.45 * t * t * (3.0 - 2.0 * t)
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
        let ripple_on = amp > 0.0 && phase < 1.0;
        for y in 0..h {
            for x in 0..w {
                let i = y * w + x;
                let n = 0.48
                    + 0.25 * self.col_1[x] * self.row_1[y]
                    + 0.21 * (self.col_2[x] * self.row_2[y] - self.col_3[x] * self.row_3[y])
                    + 0.08 * (self.col_4[x] * self.row_4[y] - self.col_5[x] * self.row_5[y]);
                let d = self.dist[i];
                let n = if ripple_on {
                    n + ripple(d, phase) * amp
                } else {
                    n
                };
                let [r, g, b] = shade(palette, n);
                let vig = vignette(d);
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

    #[test]
    fn the_vignette_darkens_monotonically_to_the_edge() {
        assert!((vignette(0.0) - 1.0).abs() < 1e-6);
        let mut last = vignette(0.0);
        for step in 1..=14 {
            let d = step as f32 * 0.1;
            let v = vignette(d);
            assert!(v <= last + 1e-6, "not monotone at d={d}");
            last = v;
        }
        assert!((vignette(1.4) - 0.55).abs() < 1e-5);
        assert!((vignette(2.0) - 0.55).abs() < 1e-5, "clamped past the edge");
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
        assert_eq!(BASE, [0x0b, 0x0c, 0x10]);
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

    /// A ripple at phase 0 lifts the centre far more than the corner.
    #[test]
    fn the_ripple_lifts_the_centre_more_than_the_corner() {
        let (w, h) = (24, 14);
        let mut m = Mist::new(w, h, 6.0);
        let mut plain = vec![0u8; w * h * 4];
        let mut beat = vec![0u8; w * h * 4];
        m.render(&mut plain, 0.3, None, &DEFAULT_PALETTE);
        m.render(&mut beat, 0.3, Some((0.0, 1.0)), &DEFAULT_PALETTE);
        let delta = |buf: &[u8], x: usize, y: usize| {
            let o = (y * w + x) * 4;
            (buf[o] as i32 - plain[o] as i32).abs()
                + (buf[o + 1] as i32 - plain[o + 1] as i32).abs()
                + (buf[o + 2] as i32 - plain[o + 2] as i32).abs()
        };
        let centre = delta(&beat, w / 2, h / 2);
        let corner = delta(&beat, 0, 0);
        assert!(centre > 0, "the centre brightened");
        assert!(centre > corner, "centre {centre} vs corner {corner}");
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

    /// The separable-table renderer agrees with the readable formula. One
    /// unit of tolerance: the product form is the same sum, re-associated.
    #[test]
    fn the_table_renderer_matches_the_direct_formula() {
        let (w, h, scale, drift) = (9, 7, 4.0, 0.37);
        let mut m = Mist::new(w, h, scale);
        let mut buf = vec![0u8; w * h * 4];
        m.render(&mut buf, drift, None, &DEFAULT_PALETTE);
        let near = |a: u8, b: u8, what: &str, x: usize, y: usize| {
            assert!(
                (a as i32 - b as i32).abs() <= 1,
                "{what} at {x},{y}: {a} vs {b}"
            );
        };
        for y in 0..h {
            for x in 0..w {
                let u = (x as f32 + 0.5 - w as f32 * 0.5) / scale;
                let v = (y as f32 + 0.5 - h as f32 * 0.5) / scale;
                let d = (u * u + v * v).sqrt();
                let [r, g, b] = shade(&DEFAULT_PALETTE, plasma(u, v, drift));
                let vig = vignette(d);
                let o = (y * w + x) * 4;
                near(buf[o], (b as f32 * vig).round() as u8, "blue", x, y);
                near(buf[o + 1], (g as f32 * vig).round() as u8, "green", x, y);
                near(buf[o + 2], (r as f32 * vig).round() as u8, "red", x, y);
            }
        }
    }
}
