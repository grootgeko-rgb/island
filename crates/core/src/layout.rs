//! Pure layout: state → draw commands.
//!
//! One parametric layout rather than two layouts that cross-fade, because the
//! island has to *morph*: the artwork must travel from a 26 px circle to a
//! 112 px rounded square along the same curve the window grows on. Every
//! dimension below is an interpolation on the single `expand` parameter, so
//! there is exactly one source of truth for where things are.
//!
//! No GPU, no Win32, no clock — `build` is a pure function of state, which makes
//! the whole visual design unit-testable and keeps per-frame work to a handful
//! of spring steps.
//!
//! Note: `Draw` owns its strings, so a build allocates a handful of small
//! `String`s (title, artist, two lyric runs, two clocks). That was once
//! described here as "state change only", which was wrong — `build` runs per
//! frame. It is a few hundred nanoseconds against a multi-millisecond raster, so
//! it is left alone deliberately; if the paint path ever gets cheap enough for
//! it to matter, the fix is borrowed `&str` in `Draw::Text`, not a cache.

use crate::geometry::{hit_rounded, lerp, smoothstep, Color, Radii, Rect};
use crate::theme::Theme;

// --- geometry tokens -------------------------------------------------------

pub const PILL_W: f32 = 200.0;
pub const PILL_H: f32 = 34.0;
pub const PILL_R: f32 = PILL_H / 2.0;

pub const BAR_W: f32 = 760.0;
pub const BAR_H: f32 = 180.0;
pub const BAR_R: f32 = 28.0;

/// Window size at a given morph progress. The platform layer sizes and anchors
/// the window from this; the layout itself always works in local coordinates
/// with the shape at the origin.
pub fn window_size(expand: f32) -> (f32, f32) {
    let t = expand.clamp(0.0, 1.0);
    (lerp(PILL_W, BAR_W, t), lerp(PILL_H, BAR_H, t))
}

/// Corner radius of the outer shape at a given morph progress.
pub fn window_radius(expand: f32) -> f32 {
    lerp(PILL_R, BAR_R, expand.clamp(0.0, 1.0))
}

// --- draw commands ---------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Play,
    Pause,
    Prev,
    Next,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

#[derive(Clone, Debug)]
pub enum Draw {
    /// Ambient drop shadow. Painted first, behind everything.
    Shadow {
        rect: Rect,
        radii: Radii,
        blur: f32,
        color: Color,
    },
    Fill {
        rect: Rect,
        radii: Radii,
        color: Color,
    },
    /// The island's own opaque surface. Its own variant rather than another
    /// `Fill` because it is the one layer that never changes once the shape has
    /// settled: the renderer caches it together with the shadow and the ring,
    /// and anything that is *not* the body can be redrawn on top of that cache.
    /// `backdrop`, when present, is a four-stop gradient painted across the
    /// shape instead of the flat `color` (the named-theme island surface).
    Body {
        rect: Rect,
        radii: Radii,
        color: Color,
        backdrop: Option<[Color; 4]>,
    },
    /// 1 px outline. Load-bearing on a white island: without it the shape
    /// dissolves into a light wallpaper.
    Ring {
        rect: Rect,
        radii: Radii,
        width: f32,
        color: Color,
    },
    /// Album artwork; the renderer resolves it from its texture cache.
    Art {
        rect: Rect,
        radii: Radii,
        opacity: f32,
    },
    /// `fill`: `Some(frac)` karaoke-fills the run to `frac` of its advance
    /// width; `None` draws solid text. `weight` is a CSS-style font weight.
    Text {
        rect: Rect,
        px: f32,
        weight: u16,
        color: Color,
        align: Align,
        text: String,
        fill: Option<f32>,
    },
    Meter {
        rect: Rect,
        levels: [f32; 3],
        color: Color,
    },
    Icon {
        rect: Rect,
        icon: Icon,
        color: Color,
    },
}

// --- state -----------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct LyricView<'a> {
    pub text: &'a str,
    pub next: Option<&'a str>,
    /// Karaoke fill fraction of the active line, `0.0..=1.0`.
    pub fill: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct State<'a> {
    /// Morph progress, `0.0` collapsed → `1.0` fully open.
    pub expand: f32,
    pub title: &'a str,
    pub artist: &'a str,
    pub has_art: bool,
    pub playing: bool,
    /// `0.0..=1.0` through the track.
    pub progress: f32,
    /// Position and length in ms, for the clock beside the scrub bar. A length
    /// of `0` means the source does not know it, so the clock stays hidden.
    pub position_ms: f64,
    pub duration_ms: f64,
    /// Three normalised level-meter values for the collapsed pill.
    pub meter: [f32; 3],
    pub lyric: Option<LyricView<'a>>,
}

impl<'a> Default for State<'a> {
    fn default() -> Self {
        Self {
            expand: 0.0,
            title: "",
            artist: "",
            has_art: false,
            playing: false,
            progress: 0.0,
            position_ms: 0.0,
            duration_ms: 0.0,
            meter: [0.0, 0.0, 0.0],
            lyric: None,
        }
    }
}

/// Everything a click can land on, in local coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Button {
    pub icon: Icon,
    pub rect: Rect,
}

// --- build -----------------------------------------------------------------

pub fn build(state: &State<'_>, theme: &Theme) -> Vec<Draw> {
    let t = state.expand.clamp(0.0, 1.0);
    let (w, h) = window_size(t);
    let radius = window_radius(t);

    let mut out: Vec<Draw> = Vec::with_capacity(16);

    let outer = Rect::new(0.0, 0.0, w, h);
    out.push(Draw::Shadow {
        rect: outer.inset(1.0),
        radii: Radii::all(radius),
        blur: lerp(10.0, 26.0, t),
        color: theme.shadow,
    });
    out.push(Draw::Body {
        rect: outer,
        radii: Radii::all(radius),
        color: theme.surface,
        backdrop: theme.backdrop,
    });

    // Artwork: circle → rounded square, on the same curve as the window.
    let art = art_rect(t);
    if state.has_art {
        out.push(Draw::Art {
            rect: art,
            radii: Radii::all(lerp(13.0, 24.0, t)),
            opacity: 1.0,
        });
    } else {
        out.push(Draw::Fill {
            rect: art,
            radii: Radii::all(lerp(13.0, 24.0, t)),
            color: theme.unsung,
        });
    }

    // Text column.
    let text_x = art.right() + lerp(8.0, 24.0, t);
    let title_px = lerp(12.5, 22.0, t);
    let artist_px = lerp(10.5, 13.5, t);
    // Open, the text owns the whole column: at 55 % the title ellipsised
    // mid-name while half the card sat empty.
    let text_w = lerp(w - text_x - 34.0, w - text_x - 28.0, t).max(0.0);

    out.push(Draw::Text {
        rect: Rect::new(text_x, lerp(6.0, 24.0, t), text_w, title_px * 1.4),
        px: title_px,
        weight: 600,
        color: theme.text_primary,
        align: Align::Left,
        text: state.title.to_string(),
        fill: None,
    });
    let artist_rect = Rect::new(text_x, lerp(19.0, 55.0, t), text_w, artist_px * 1.4);
    out.push(Draw::Text {
        rect: artist_rect,
        px: artist_px,
        weight: 400,
        color: theme.text_secondary,
        align: Align::Left,
        text: state.artist.to_string(),
        fill: None,
    });

    // Level meter: collapsed only, fades out as the bar opens.
    let meter_alpha = 1.0 - smoothstep(0.0, 0.30, t);
    if meter_alpha > 0.01 {
        out.push(Draw::Meter {
            rect: Rect::new(w - 30.0, (h - 12.0) * 0.5, 18.0, 12.0),
            levels: state.meter,
            color: theme.meter.scale_alpha(meter_alpha),
        });
    }

    // Transport: expanded only, fades in with the bar.
    for button in transport_buttons(t, state.playing) {
        out.push(Draw::Icon {
            rect: button.rect,
            icon: button.icon,
            color: theme.text_primary.scale_alpha(smoothstep(0.45, 1.0, t)),
        });
    }

    // Scrub bar along the bottom edge.
    let scrub_alpha = smoothstep(0.55, 1.0, t);
    if scrub_alpha > 0.01 {
        let track = scrub_track(w, h);
        out.push(Draw::Fill {
            rect: track,
            radii: Radii::all(2.0),
            color: theme.scrub.scale_alpha(scrub_alpha),
        });
        let filled = track.w * state.progress.clamp(0.0, 1.0);
        out.push(Draw::Fill {
            rect: Rect::new(track.x, track.y, filled, track.h),
            radii: Radii::all(2.0),
            color: theme.accent.scale_alpha(scrub_alpha),
        });
        out.push(Draw::Fill {
            rect: Rect::new(track.x + filled - 4.0, track.mid_y() - 4.0, 8.0, 8.0),
            radii: Radii::all(4.0),
            color: theme.accent.scale_alpha(scrub_alpha),
        });
        // The clock is what makes a 3 px bar legible as a progress bar instead
        // of a stray rule: it names the scale.
        if state.duration_ms > 0.0 {
            let (elapsed, total) = scrub_labels(w, h);
            for (rect, align, text) in [
                (elapsed, Align::Left, fmt_clock(state.position_ms)),
                (total, Align::Right, fmt_clock(state.duration_ms)),
            ] {
                out.push(Draw::Text {
                    rect,
                    px: 10.0,
                    weight: 400,
                    color: theme.text_secondary.scale_alpha(scrub_alpha),
                    align,
                    text,
                    fill: None,
                });
            }
        }
    }

    // Lyrics: the reason the thing opens. One active line with the next one
    // peeled underneath, centred in the text column. The band lives below the
    // artist line and above the transport row, so it only has room once the card
    // is nearly open; fading it in earlier just stacked it on the artist name.
    let lyric_alpha = smoothstep(0.88, 1.0, t);
    if lyric_alpha > 0.01 {
        if let Some(lyric) = state.lyric {
            let nominal = lyric_region(w, h);
            // Belt and braces: never climb into the artist line mid-morph. At
            // full open this clamp is exactly a no-op.
            let region = Rect::new(
                nominal.x,
                nominal.y.max(artist_rect.bottom() + 2.0),
                nominal.w,
                nominal.h,
            );
            out.push(Draw::Text {
                rect: Rect::new(region.x, region.y + 2.0, region.w, 26.0),
                px: 22.0,
                weight: 600,
                color: theme.text_primary.scale_alpha(lyric_alpha),
                align: Align::Center,
                text: lyric.text.to_string(),
                fill: Some(lyric.fill),
            });
            if let Some(next) = lyric.next {
                out.push(Draw::Text {
                    rect: Rect::new(region.x, region.y + 30.0, region.w, 16.0),
                    px: 14.0,
                    weight: 400,
                    color: theme.text_secondary.scale_alpha(lyric_alpha * 0.75),
                    align: Align::Center,
                    text: next.to_string(),
                    fill: None,
                });
            }
        }
    }

    // Hairline last, so it sits on top of everything including artwork edges.
    out.push(Draw::Ring {
        rect: outer.inset(0.5),
        radii: Radii::all(radius - 0.5),
        width: 1.0,
        color: theme.surface_edge,
    });

    out
}

/// Artwork rect at a given morph progress. Exported because the artwork cross-
/// fade needs to know where the shape will be before the morph finishes.
pub fn art_rect(t: f32) -> Rect {
    let t = t.clamp(0.0, 1.0);
    let size = lerp(26.0, 112.0, t);
    Rect::new(lerp(4.0, 24.0, t), lerp(4.0, 28.0, t), size, size)
}

/// Right-hand lyric block when fully open.
/// Where the lyric block sits when the bar is open: the full text column,
/// *below* the title and artist, rather than a narrow right-hand strip. At 25 px
/// the old `w * 0.42` region could not fit an ordinary lyric line, so every line
/// was clipped mid-word.
/// The scrub track, shared by the renderer and the seek hit test so a click
/// always lands where the bar is drawn.
pub fn scrub_track(w: f32, h: f32) -> Rect {
    let (left, right) = scrub_ends(w);
    Rect::new(
        left + SCRUB_LABEL_W,
        h - 11.0,
        (right - left - SCRUB_LABEL_W * 2.0).max(0.0),
        4.0,
    )
}

/// Space reserved at each end of the scrub row for the clock. Reserved even
/// when the length is unknown, so the bar never moves under the pointer.
pub const SCRUB_LABEL_W: f32 = 38.0;

fn scrub_ends(w: f32) -> (f32, f32) {
    let text_x = art_rect(1.0).right() + 24.0;
    (text_x, w - 24.0)
}

/// The two clock labels: elapsed on the left, total flush right.
pub fn scrub_labels(w: f32, h: f32) -> (Rect, Rect) {
    let (left, right) = scrub_ends(w);
    (
        Rect::new(left, h - 16.0, SCRUB_LABEL_W, 14.0),
        Rect::new(right - SCRUB_LABEL_W, h - 16.0, SCRUB_LABEL_W, 14.0),
    )
}

/// Track clock: `m:ss`, or `h:mm:ss` past the hour. Negatives and NaN clamp to
/// zero rather than printing garbage in a corner of the card.
pub fn fmt_clock(ms: f64) -> String {
    let total = if ms.is_finite() {
        (ms.max(0.0) / 1000.0).round() as u64
    } else {
        0
    };
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// The lyric block sits between the artist line and the transport row. At 48 px
/// it holds a 22 px active line plus a 14 px preview of the next one.
pub fn lyric_region(w: f32, h: f32) -> Rect {
    let text_x = art_rect(1.0).right() + 24.0;
    // 78..104 active, 108..124 next, then a gap before the transport row at 132.
    let top = (h - 102.0).max(0.0);
    Rect::new(text_x, top, (w - text_x - 28.0).max(0.0), 48.0)
}

/// Transport buttons, in local coordinates, for both drawing and hit-testing.
/// Returned empty while collapsed, so a click before the bar is open cannot
/// hit an invisible control.
pub fn transport_buttons(t: f32, playing: bool) -> Vec<Button> {
    let t = t.clamp(0.0, 1.0);
    if smoothstep(0.45, 1.0, t) <= 0.01 {
        return Vec::new();
    }
    let (w, h) = window_size(t);
    let text_x = art_rect(t).right() + lerp(8.0, 24.0, t);
    let central = if playing { Icon::Pause } else { Icon::Play };
    // 30 px boxes on a 42 px pitch. At 24 px the row read as three small marks
    // marooned in the corner; this is the size of a real transport control.
    const BOX: f32 = 30.0;
    const PITCH: f32 = 42.0;
    let total = BOX + PITCH * 2.0;
    // Centred in the text column so the row lines up with the lyric block and
    // the scrub track, rather than hanging off the artwork's edge.
    let mut x = (text_x + (w - 28.0)) * 0.5 - total * 0.5;
    let mut out = Vec::with_capacity(3);
    for icon in [Icon::Prev, central, Icon::Next] {
        out.push(Button {
            icon,
            rect: Rect::new(x, h - 48.0, BOX, BOX),
        });
        x += PITCH;
    }
    out
}

/// Is this local point on the island shape? Used by `WM_NCHITTEST` so clicks in
/// the transparent corners pass through to the window underneath.
pub fn hit_local(expand: f32, px: f32, py: f32) -> bool {
    let (w, h) = window_size(expand);
    hit_rounded(Rect::new(0.0, 0.0, w, h), window_radius(expand), px, py)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme;

    fn state() -> State<'static> {
        State {
            expand: 0.0,
            title: "Track Name",
            artist: "Artist",
            has_art: true,
            playing: true,
            progress: 0.35,
            position_ms: 71_000.0,
            duration_ms: 189_000.0,
            meter: [0.4, 0.8, 0.2],
            lyric: Some(LyricView {
                text: "the line",
                next: Some("next line"),
                fill: 0.5,
            }),
        }
    }

    /// A player prints its clock as m:ss, and only grows an hour when it must.
    #[test]
    fn the_clock_formats_like_a_player() {
        assert_eq!(fmt_clock(0.0), "0:00");
        assert_eq!(fmt_clock(2_400.0), "0:02");
        assert_eq!(fmt_clock(189_000.0), "3:09");
        assert_eq!(fmt_clock(3_600_000.0), "1:00:00");
        assert_eq!(fmt_clock(-5.0), "0:00", "a negative clock must not print");
        assert_eq!(fmt_clock(f64::NAN), "0:00");
    }

    /// The clock reserves room at both ends of the scrub row, and the bar is
    /// thick enough to read as a control rather than a rule.
    #[test]
    fn the_scrub_row_reserves_room_for_its_clock() {
        let track = scrub_track(BAR_W, BAR_H);
        let (elapsed, total) = scrub_labels(BAR_W, BAR_H);
        assert!(track.h >= 4.0, "a 3 px track vanished at a glance");
        assert!(
            elapsed.right() <= track.x,
            "the elapsed label must end before the bar starts"
        );
        assert!(
            total.x >= track.right(),
            "the total label must start after the bar ends"
        );
        assert!(
            (total.right() - (BAR_W - 24.0)).abs() < 0.5,
            "the total sits on the right margin"
        );
        // Both labels share the bar's centre line, so the row reads as one line.
        let bar_mid = track.y + track.h * 0.5;
        assert!((elapsed.y + elapsed.h * 0.5 - bar_mid).abs() < 3.0);
        assert!((total.y + total.h * 0.5 - bar_mid).abs() < 3.0);
    }

    /// The open bar stacks bands vertically: artist, lyric, transport, scrub.
    /// They must not overlap or the transport glyphs land on top of the lyric.
    #[test]
    fn expanded_bands_do_not_overlap() {
        use crate::theme;
        let state = State {
            expand: 1.0,
            title: "Basement Sessions",
            artist: "Karriem Riggins",
            has_art: true,
            playing: true,
            progress: 0.4,
            position_ms: 71_000.0,
            duration_ms: 189_000.0,
            meter: [0.5; 3],
            lyric: Some(LyricView {
                text: "and the needle drops on a quiet room",
                next: Some("we let the evening say the rest"),
                fill: 0.5,
            }),
        };
        let mut text: Vec<Rect> = Vec::new();
        let mut icons: Vec<Rect> = Vec::new();
        let mut scrub: Vec<Rect> = Vec::new();
        for d in build(&state, &theme::light()) {
            match d {
                Draw::Text {
                    rect,
                    align: Align::Center,
                    ..
                } => text.push(rect),
                Draw::Icon { rect, .. } => icons.push(rect),
                // The scrub track and its knob are the only short fills.
                Draw::Fill { rect, .. } if rect.h <= 8.5 => scrub.push(rect),
                _ => {}
            }
        }
        assert_eq!(text.len(), 2, "expected active and next lyric lines");
        assert_eq!(icons.len(), 3, "expected a transport row");

        let overlap = |a: Rect, b: Rect| {
            a.x < b.right() && b.x < a.right() && a.y < b.bottom() && b.y < a.bottom()
        };
        for t in &text {
            for i in &icons {
                assert!(
                    !overlap(*t, *i),
                    "lyric {t:?} collides with transport {i:?}"
                );
            }
            for s in &scrub {
                assert!(!overlap(*t, *s), "lyric {t:?} collides with scrub {s:?}");
            }
        }
        for i in &icons {
            for s in &scrub {
                assert!(
                    !overlap(*i, *s),
                    "transport {i:?} collides with scrub {s:?}"
                );
            }
        }
    }

    #[test]
    fn window_grows_between_pill_and_bar() {
        assert_eq!(window_size(0.0), (PILL_W, PILL_H));
        assert_eq!(window_size(1.0), (BAR_W, BAR_H));
        let (w, h) = window_size(0.5);
        assert!(w > PILL_W && w < BAR_W);
        assert!(h > PILL_H && h < BAR_H);
    }

    #[test]
    fn collapsed_hides_lyrics_and_controls() {
        let th = theme::light();
        let s = state();
        let draws = build(&s, &th);
        assert!(
            !draws
                .iter()
                .any(|d| matches!(d, Draw::Text { fill: Some(_), .. })),
            "collapsed pill must not render karaoke text"
        );
        assert!(
            !draws.iter().any(|d| matches!(d, Draw::Icon { .. })),
            "collapsed pill must not render transport icons"
        );
        assert!(
            draws.iter().any(|d| matches!(d, Draw::Meter { .. })),
            "collapsed pill shows the level meter"
        );
    }

    #[test]
    fn expanded_shows_karaoke_and_transport() {
        let th = theme::light();
        let mut s = state();
        s.expand = 1.0;
        let draws = build(&s, &th);
        assert_eq!(
            draws
                .iter()
                .filter(|d| matches!(d, Draw::Text { fill: Some(_), .. }))
                .count(),
            1
        );
        assert_eq!(
            draws
                .iter()
                .filter(|d| matches!(d, Draw::Icon { .. }))
                .count(),
            3
        );
        assert!(
            !draws.iter().any(|d| matches!(d, Draw::Meter { .. })),
            "meter should be gone when open"
        );
    }

    #[test]
    fn artwork_morphs_from_circle_to_square() {
        let small = art_rect(0.0);
        let large = art_rect(1.0);
        assert_eq!(small.w, small.h);
        assert_eq!(large.w, large.h);
        assert!(large.w > small.w * 3.0);
        // The circle case: radius is exactly half the box.
        assert!((small.h * 0.5 - 13.0).abs() < 1e-6);
    }

    #[test]
    fn hit_testing_matches_the_shape_not_the_window() {
        // Window corners are empty when collapsed: clicks must pass through.
        assert!(!hit_local(0.0, 0.5, 0.5));
        assert!(!hit_local(0.0, PILL_W - 0.5, PILL_H - 0.5));
        // Middle is solid.
        assert!(hit_local(0.0, PILL_W * 0.5, PILL_H * 0.5));
        // Open, the same relative corner is still outside, the centre is inside.
        assert!(!hit_local(1.0, 1.0, 1.0));
        assert!(hit_local(1.0, BAR_W * 0.5, BAR_H * 0.5));
    }

    #[test]
    fn layout_has_no_nans_at_any_morph_progress() {
        let th = theme::light();
        for i in 0..=20 {
            let mut s = state();
            s.expand = i as f32 / 20.0;
            for d in build(&s, &th) {
                match d {
                    Draw::Fill { rect, .. } | Draw::Body { rect, .. } => {
                        assert!(rect.x.is_finite() && rect.w.is_finite() && rect.w >= 0.0);
                    }
                    _ => {}
                }
            }
        }
    }
}
