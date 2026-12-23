//! Shared motion for the audio-driven backgrounds.
use crate::beat::{self, BeatFrame, BANDS};
use crate::themes;
use std::time::Instant;

// The legacy float4 pair the shader's existing uniforms mirror, plus the
// six-band analysis. The phase integrates speed, so a decrease in volume
// never reverses the travelling waves.
#[derive(Default, Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub bands: [f32; 4], // bass, mid, treble, impulse
    pub wave: [f32; 4],  // seconds, integrated phase, dominant band, orientation
    /// The six smoothed band levels, low to high.
    pub bands6: [f32; BANDS],
    /// The detector's six onset flashes.
    pub onsets: [f32; BANDS],
    /// Each onset's echo life, 0..1.
    pub echo_life: [f32; BANDS],
    /// Each onset's echo amplitude, held until its life ends.
    pub echo_amp: [f32; BANDS],
    /// The detector's global impulse.
    pub impulse: f32,
    /// The detector's integrated wave phase.
    pub phase: f32,
    /// Seconds since the first sample.
    pub seconds: f32,
}

/// Per-band rise and fall rates of the six-band smoother, low to high: low
/// bands keep a long tail (a kick's body), high bands snap and let go fast.
const RISE: [f32; BANDS] = [85.0, 80.0, 75.0, 85.0, 95.0, 110.0];
const FALL: [f32; BANDS] = [6.0, 7.0, 8.0, 9.0, 11.0, 14.0];

#[derive(Default)]
pub struct Motion {
    last: Option<Instant>,
    frame: Frame,
    previous: [f32; 3],
    previous_impulse: f32,
    cooldown: f32,
}

impl Motion {
    /// Legacy entry point, kept for the GDI software painter: three band
    /// levels, no detector state. The six-band fields stay empty.
    pub fn sample(&mut self, input: [f32; 3]) -> Frame {
        let now = Instant::now();
        let dt = self
            .last
            .replace(now)
            .map_or(1. / 60., |prev| (now - prev).as_secs_f32().min(0.05));
        self.advance(dt, input)
    }

    /// The detector's full frame: six bands, onsets, echo, impulse, phase.
    pub fn sample6(&mut self, input: BeatFrame) -> Frame {
        let now = Instant::now();
        let dt = self
            .last
            .replace(now)
            .map_or(1. / 60., |prev| (now - prev).as_secs_f32().min(0.05));
        self.advance6(dt, input)
    }

    fn advance(&mut self, dt: f32, input: [f32; 3]) -> Frame {
        let f = &mut self.frame;
        let mut strongest = 0;
        let mut rise = 0.0_f32;
        for i in 0..3 {
            let v = input[i];
            let rate = if v > f.bands[i] {
                [28., 24., 35.][i]
            } else {
                [6., 8., 12.][i]
            };
            f.bands[i] += (v - f.bands[i]) * (1. - (-rate * dt).exp());
            if v > input[strongest] {
                strongest = i;
            }
            rise = rise.max(v - self.previous[i]);
        }
        self.previous = input;
        self.cooldown -= dt;
        if rise > 0.065 && input[strongest] > 0.15 && self.cooldown <= 0. {
            f.bands[3] = (input[strongest] * 1.35 + rise).min(1.);
            f.wave[2] = strongest as f32;
            f.wave[3] = (f.wave[3] + 2.4 + rise) % std::f32::consts::TAU;
            self.cooldown = 0.105;
        } else if f.bands[3] < 0.08 && input[strongest] > 0.05 {
            f.wave[2] = strongest as f32;
        }
        f.bands[3] *= (-2.6 * dt).exp();
        f.wave[0] += dt;
        f.wave[1] += dt * (1.1 + 2.8 * f.bands[0] + 0.8 * f.bands[1] + 0.4 * f.bands[2]);
        f.seconds = f.wave[0];
        f.impulse = f.bands[3];
        f.phase = f.wave[1];
        *f
    }

    fn advance6(&mut self, dt: f32, input: BeatFrame) -> Frame {
        let f = &mut self.frame;
        for (i, band) in f.bands6.iter_mut().enumerate() {
            let v = input.levels[i];
            let rate = if v > *band { RISE[i] } else { FALL[i] };
            *band += (v - *band) * (1. - (-rate * dt).exp());
        }
        // The legacy shader view: bass3/mid3/treble3 are fixed sums of two
        // neighbouring bands, and the impulse is the detector's.
        let legacy = beat::legacy3(f.bands6);
        f.bands = [legacy[0], legacy[1], legacy[2], input.impulse];
        f.onsets = input.onsets;
        f.echo_life = input.echo_life;
        f.echo_amp = input.echo_amp;
        f.impulse = input.impulse;
        // Integrate the phase on the render clock: the detector's phase is
        // block-quantized and holds when no packets arrive.
        f.phase += dt
            * (0.55
                + 1.8 * f.bands6[beat::KICK]
                + 1.2 * f.bands6[beat::BASS]
                + 1.0 * f.bands6[beat::GUITAR]
                + 1.5 * input.impulse);
        f.seconds += dt;
        f.wave[0] = f.seconds;
        f.wave[1] = f.phase;
        let strongest = (0..3)
            .max_by(|a, b| legacy[*a].total_cmp(&legacy[*b]))
            .unwrap_or(0);
        self.cooldown -= dt;
        if input.impulse > self.previous_impulse && input.impulse > 0.2 && self.cooldown <= 0. {
            f.wave[2] = strongest as f32;
            f.wave[3] = (f.wave[3] + 2.4 + input.impulse) % std::f32::consts::TAU;
            self.cooldown = 0.105;
        } else if f.impulse < 0.08 && legacy[strongest] > 0.05 {
            f.wave[2] = strongest as f32;
        }
        self.previous_impulse = input.impulse;
        *f
    }
}

/// Per-pixel scalars every software field shares: the normalized position,
/// its polar form and the two wave terms the preview fields read.
struct Field {
    x: f32,
    y: f32,
    r: f32,
    theta: f32,
    ripple: f32,
    band_term: f32,
}

/// The frame's animation scalars, unpacked once per frame.
struct Anim {
    t: f32,
    phase: f32,
    band: f32,
    low: f32,
    mid: f32,
    high: f32,
    hit: f32,
}

// Software fallback for machines without Direct3D. Use the same time,
// pulse, dominant frequency and palettes with a cheaper scalar field. The
// cover is optional: the album-art look samples it directly when present.
pub fn render_art(
    buf: &mut [u8],
    aspect: f32,
    theme: usize,
    frame: Frame,
    art: Option<&island_core::Artwork>,
) {
    use crate::mist::{shade, HEIGHT, WIDTH};
    let palette = &themes::theme(theme).gradient;
    let [t, phase, band, angle] = frame.wave;
    let [low, mid, high, hit] = frame.bands;
    let anim = Anim {
        t,
        phase,
        band,
        low,
        mid,
        high,
        hit,
    };
    // The theme is resolved once, not per pixel: each arm is a plain function
    // of the shared per-pixel and per-frame scalars.
    let field: fn(&Field, &Anim) -> f32 = match theme {
        themes::SMOKE => |p, a| {
            let d = p.x.hypot(p.y)
                - 0.36
                - 0.038 * (p.theta * 3. + a.t).sin()
                - 0.05 * p.ripple
                - 0.035 * a.low;
            (-130. * d * d).exp() * (0.72 + 0.25 * (p.theta * 4. - a.phase + 24. * d).cos())
        },
        // The preview themes, simplified for the 240x135 GDI
        // fallback: same palette, cheap scalar field, same band drives.
        themes::ASCII_HORIZON => |p, a| {
            let horizon = (-4.2 * (p.y - 0.14 * (p.x * 2.1 + a.phase).sin()).abs()).exp();
            let glyph = ((p.x * 45. + 2. * a.band).sin() * (p.y * 45. - a.phase * 2.).cos()).abs();
            0.10 + 0.52 * horizon + 0.40 * glyph * (0.35 + 0.65 * a.mid) + 0.20 * p.band_term
        },
        themes::PRISMATIC_SILK => |p, a| {
            let fold = (p.x * 4.8 + p.y * 2.6 + a.phase * 1.6).sin()
                + 0.42 * (p.y * 8.5 - p.x * 3.2 - a.phase * 2.).cos();
            0.34 + 0.30 * fold + 0.22 * a.high * (p.x - p.y + a.phase).sin() + 0.20 * p.band_term
        },
        themes::CAESAR_BURGUNDY => |p, a| {
            let satin = (p.x * 5.2 + p.y * 2.8 + a.phase).sin()
                + 0.55 * (p.x * 2.9 - p.y * 4.6 - a.phase * 0.8).cos();
            0.30 + 0.28 * satin + 0.18 * a.low * (p.x + p.y * 2.).sin() + 0.20 * p.band_term
        },
        themes::PAINTED_SKY => |p, a| {
            // The buffer's y is top-down, so the sky is at -y.
            let sky = (0.5 - p.y).clamp(0., 1.);
            let cloud = 0.5 + 0.5 * (p.x * 3.1 - a.phase * 0.3 + p.y * 2.2).sin();
            let star = if (p.x * 13.5 + p.y * 7.0).sin() > 0.82 {
                0.35 * (1. + a.mid)
            } else {
                0.
            };
            0.22 + 0.55 * sky + 0.25 * cloud * (0.4 + 0.6 * a.low) + star + 0.15 * p.band_term
        },
        themes::ALBUM_ART => |p, a| {
            // No cover texture in the fallback: prism orbs tinted by the
            // theme's own stops, the same shape as the shader's cover path.
            let orb =
                (-((p.x * p.x + p.y * p.y) * 6.)).exp() * (0.5 + 0.5 * (p.x * 3. + a.phase).sin());
            0.30 + 0.28 * (p.x * 2.4 - p.y * 3.4 + a.phase * 0.5).sin()
                + orb * (0.5 + 0.5 * a.mid)
                + 0.20 * p.band_term
        },
        themes::LANTERN_MIST => |p, a| {
            let ridge = -0.30 + 0.07 * (p.x * 2.6 + 0.8).sin();
            let above: f32 = if p.y < ridge { 1. } else { 0. };
            let ember = (-((p.x * p.x + (p.y + 0.1) * (p.y + 0.1)) * 30.)).exp();
            0.14 + 0.42 * above + 0.30 * ember * (0.5 + 0.5 * a.low) + 0.20 * p.band_term
        },
        themes::NORDIC_AURORA => |p, a| {
            let curtain =
                (-((p.y - 0.22 + 0.08 * (p.x * 2.1 + a.phase * 0.35).sin()).powi(2)) * 16.).exp();
            let second =
                (-((p.y + 0.24 + 0.06 * (p.x * 1.7 - a.phase * 0.3).cos()).powi(2)) * 14.).exp();
            0.12 + 0.55
                * (curtain + 0.7 * second)
                * (0.4 + 0.6 * (0.5 + 0.5 * (p.x * 1.4 + a.phase).sin()))
                + 0.20 * a.high * (p.x * 22.).sin()
                + 0.20 * p.band_term
        },
        _ => |p, a| {
            let ring = (p.r - (1. - a.hit) * 0.72) * 9.;
            0.32 + (p.r * 19. - a.phase * 2.8 + p.ripple).cos() * (0.18 + 0.24 * a.low)
                + (p.theta * 10. + a.phase).sin() * (0.08 + 0.16 * a.mid)
                + (p.r * 68. - 9. * a.t).sin() * a.high * 0.12
                + a.hit * (-ring * ring).exp() * 0.5
        },
    };
    for (i, pixel) in buf.chunks_exact_mut(4).enumerate() {
        let x = ((i % WIDTH) as f32 + 0.5) / WIDTH as f32 - 0.5;
        let y = ((i / WIDTH) as f32 + 0.5) / HEIGHT as f32 - 0.5;
        let r = (x * aspect).hypot(y);
        let theta = y.atan2(x);
        let ripple = hit * (theta * (3. + 3. * band) + angle - phase).sin();
        let band_term = (theta * (2. + 2. * band) + phase).sin();
        let p = Field {
            x,
            y,
            r,
            theta,
            ripple,
            band_term,
        };
        let v = field(&p, &anim);
        let level = v * (0.28 + 0.72 * (y.abs() * 3.6).min(1.));
        let [red, green, blue] = match art {
            // The cover replaces the palette for the album-art look, lit by
            // the same audio field: the fallback shows the playing track.
            Some(cover) if theme == themes::ALBUM_ART => {
                let c = cover.sample_bilinear(x + 0.5, y + 0.5);
                let gain = (0.35 + 0.65 * v.clamp(0.0, 1.0) + 0.25 * mid).clamp(0.2, 1.5);
                let ch = |shift: u32| (((c >> shift) & 0xFF) as f32 * gain).clamp(0.0, 255.0) as u8;
                [ch(16), ch(8), ch(0)]
            }
            _ => shade(palette, level),
        };
        pixel.copy_from_slice(&[blue, green, red, 255]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn software_waves_follow_dominant_band() {
        for theme in themes::SPEAKER..=themes::NORDIC_AURORA {
            let draw = |band| {
                let mut buf = vec![0; crate::mist::WIDTH * crate::mist::HEIGHT * 4];
                render_art(
                    &mut buf,
                    1.78,
                    theme,
                    Frame {
                        bands: [0.6, 0.3, 0.2, 0.85],
                        wave: [1., 1.5, band, 0.8],
                        ..Frame::default()
                    },
                    None,
                );
                buf
            };
            let bass = draw(0.);
            for band in [1., 2.] {
                assert!(
                    bass.iter()
                        .zip(draw(band))
                        .filter(|(a, b)| a.abs_diff(*b) > 10)
                        .count()
                        > 500
                );
            }
        }
    }

    #[test]
    fn the_album_art_fallback_shows_the_cover() {
        let frame = Frame {
            bands: [0.6, 0.3, 0.2, 0.5],
            wave: [1., 1.5, 0., 0.8],
            ..Frame::default()
        };
        let cover = |px| island_core::Artwork {
            width: 2,
            height: 2,
            pixels: vec![px; 4],
        };
        let draw = |art: Option<&island_core::Artwork>| {
            let mut buf = vec![0; crate::mist::WIDTH * crate::mist::HEIGHT * 4];
            render_art(&mut buf, 1.78, themes::ALBUM_ART, frame, art);
            buf
        };
        let (red, blue) = (cover(0xFFFF_0000), cover(0xFF00_00FF));
        let plain = draw(None);
        let with_red = draw(Some(&red));
        let with_blue = draw(Some(&blue));
        assert!(
            plain
                .iter()
                .zip(&with_red)
                .filter(|(a, b)| a.abs_diff(**b) > 10)
                .count()
                > 500,
            "the cover changes the fallback"
        );
        // Buffer is BGRA: a red cover must be red-dominant, a blue one blue.
        let channel = |buf: &[u8], i: usize| buf.chunks_exact(4).map(|p| p[i] as u32).sum::<u32>();
        assert!(channel(&with_red, 2) > channel(&with_red, 0));
        assert!(channel(&with_blue, 0) > channel(&with_blue, 2));
    }

    #[test]
    fn dominant_band_changes_shape_and_each_hit_rotates() {
        let mut motion = Motion::default();
        let mut last = Frame::default();
        for i in [0, 1, 2, 2] {
            let mut input = [0.1; 3];
            input[i] = 0.9;
            let f = motion.advance(0.016, input);
            assert_eq!(f.wave[2], i as f32);
            assert_ne!(f.wave[3], last.wave[3]);
            assert!(f.bands[3] > 0.9 && f.wave[1] > last.wave[1]);
            for _ in 0..120 {
                last = motion.advance(0.016, [0.; 3]);
            }
            assert!(last.bands.iter().all(|x| *x < 0.01));
        }
    }

    #[test]
    fn the_six_band_frame_derives_the_legacy_three() {
        let mut motion = Motion::default();
        let input = BeatFrame {
            levels: [0.2, 0.3, 0.4, 0.1, 0.5, 0.2],
            ..BeatFrame::default()
        };
        // One second at 240 Hz: the smoother has fully settled.
        let mut frame = Frame::default();
        for _ in 0..240 {
            frame = motion.advance6(1.0 / 240.0, input);
        }
        for (got, want) in frame.bands6.iter().zip(input.levels) {
            assert!((got - want).abs() < 1e-3, "{:?}", frame.bands6);
        }
        // Fixed weights: Kick+Bass, Guitar+Vocal, Violin+Hats.
        assert!((frame.bands[0] - 0.5).abs() < 1e-3);
        assert!((frame.bands[1] - 0.5).abs() < 1e-3);
        assert!((frame.bands[2] - 0.7).abs() < 1e-3);
        // A loud pair saturates its group instead of exceeding 1.
        let loud = BeatFrame {
            levels: [1.0; BANDS],
            ..BeatFrame::default()
        };
        for _ in 0..240 {
            frame = motion.advance6(1.0 / 240.0, loud);
        }
        assert_eq!(frame.bands[..3], [1.0; 3]);
    }

    #[test]
    fn the_detector_fields_pass_through_and_each_hit_rotates_once() {
        let mut motion = Motion::default();
        let input = BeatFrame {
            onsets: [0.9, 0.1, 0.0, 0.0, 0.0, 0.0],
            echo_life: [0.5; BANDS],
            echo_amp: [0.4; BANDS],
            impulse: 0.5,
            phase: 2.5,
            ..BeatFrame::default()
        };
        let first = motion.advance6(0.016, input);
        assert_eq!(first.onsets, input.onsets);
        assert_eq!(first.echo_life, input.echo_life);
        assert_eq!(first.echo_amp, input.echo_amp);
        assert_eq!(first.impulse, 0.5);
        // The phase integrates on the render clock instead of copying the
        // detector's: bands6 are still zero on this first frame, so only the
        // base rate and the impulse contribute.
        let expected = 0.016 * (0.55 + 1.5 * 0.5);
        assert!((first.phase - expected).abs() < 1e-6, "{}", first.phase);
        assert_eq!(first.wave[1], first.phase);
        assert_eq!(first.bands[3], 0.5);
        let rotated = first.wave[3];
        assert_ne!(rotated, 0.0);
        // Inside the 105 ms cooldown a new impulse does not rotate again.
        let second = motion.advance6(
            0.016,
            BeatFrame {
                impulse: 0.7,
                ..input
            },
        );
        assert_eq!(second.wave[3], rotated);
        // After the cooldown it does.
        for _ in 0..10 {
            motion.advance6(0.016, BeatFrame::default());
        }
        let third = motion.advance6(
            0.016,
            BeatFrame {
                impulse: 0.8,
                ..BeatFrame::default()
            },
        );
        assert_ne!(third.wave[3], rotated);
    }

    #[test]
    fn the_six_band_frame_stays_finite() {
        let mut motion = Motion::default();
        for i in 0..600 {
            let t = i as f32 / 60.0;
            let input = BeatFrame {
                levels: std::array::from_fn(|b| (0.5 + 0.5 * (t * (b as f32 + 1.)).sin()).max(0.)),
                echo_life: [1.0; BANDS],
                impulse: (t * 3.).sin().abs(),
                phase: t,
                ..BeatFrame::default()
            };
            let frame = motion.advance6(1.0 / 60.0, input);
            assert!(frame.bands.iter().all(|v| v.is_finite()));
            assert!(frame.bands6.iter().all(|v| v.is_finite()));
            assert!(frame.wave.iter().all(|v| v.is_finite()));
            assert!(frame.impulse.is_finite() && frame.phase.is_finite());
        }
    }
}
