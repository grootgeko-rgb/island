//! The fullscreen kinetic lyric surface.
//!
//! The island is a 760x180 card: enough for one line, not for motion. This is a
//! separate, opaque, *activatable* window that covers the screen while it is
//! open. It paints through GDI into a full-screen DIB and blits once per frame;
//! the band keeps its own layered, alpha-blended path untouched.
//!
//! Everything that decides *what* to show lives in `island_core::motion`: the
//! plane layout, the camera and the position → unit selection. This module only
//! turns that into pixels, which keeps the parts that can be wrong testable
//! headless.
//!
//! Colours are blended against the flat background by hand because the surface
//! is opaque: GDI text has no per-draw alpha, but over a known background a
//! shade is exactly the same thing.

use island_core::lrc::{Lyrics, TimingQuality};
use island_core::motion;
use island_core::Artwork;
use std::ffi::c_void;
use std::ptr;
use std::time::{Duration, Instant};

use crate::controls;
use crate::themes::NamedTheme;
use crate::timing::RenderMode;

use windows_sys::Win32::Foundation::{COLORREF, HWND, RECT, SIZE};
use windows_sys::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreatePen, CreateSolidBrush, DeleteDC, DeleteObject, FillRect,
    GetDC, GetStockObject, GetTextExtentPoint32W, LineTo, MoveToEx, ReleaseDC, RoundRect,
    SelectObject, SetBkMode, SetTextColor, StretchDIBits, TextOutW, ValidateRect, BITMAPINFO,
    BLACK_PEN, DEFAULT_GUI_FONT, DIB_RGB_COLORS, HBITMAP, HBRUSH, HDC, HFONT, HGDIOBJ, HPEN,
    NULL_PEN, PS_SOLID, SRCCOPY, TRANSPARENT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClientRect, SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION,
};

/// The default page background, used until a theme is applied.
const BG: (u8, u8, u8) = (0x0b, 0x0c, 0x10);
/// The default ink, used until a theme is applied.
const INK: (u8, u8, u8) = (0xfa, 0xfa, 0xff);

/// Text is drawn opaque, so an "alpha" is just a blend towards the background.
fn shade_of(alpha: f32, ink: (u8, u8, u8), bg: (u8, u8, u8)) -> COLORREF {
    blended(ink, alpha, bg)
}

/// `rgb` laid over the flat background at `alpha`: GDI has no per-draw alpha,
/// so a fade is exactly a blend towards what is already behind it.
fn blended(rgb: (u8, u8, u8), alpha: f32, bg: (u8, u8, u8)) -> COLORREF {
    let a = alpha.clamp(0.0, 1.0);
    let mix = |f: u8, b: u8| (f as f32 * a + b as f32 * (1.0 - a)).round() as u32;
    mix(rgb.0, bg.0) | (mix(rgb.1, bg.1) << 8) | (mix(rgb.2, bg.2) << 16)
}

fn solid(rgb: (u8, u8, u8)) -> COLORREF {
    rgb.0 as u32 | ((rgb.1 as u32) << 8) | ((rgb.2 as u32) << 16)
}

/// An sRGB triple as the tuple the GDI helpers take.
fn rgb(c: [u8; 3]) -> (u8, u8, u8) {
    (c[0], c[1], c[2])
}

/// Whether Windows is set to reduce animations. `SPI_GETCLIENTAREAANIMATION`
/// is the shell's own "animation effects" switch, so the fullscreen view
/// follows the same preference the rest of the desktop does.
pub fn reduced_motion() -> bool {
    let mut animations: i32 = 1;
    unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            &mut animations as *mut i32 as *mut c_void,
            0,
        );
    }
    animations == 0
}

struct FontSlot {
    px: i32,
    weight: i32,
    handle: HFONT,
}

/// The motion model for the current lyric document, rebuilt only when the
/// document identity changes.
///
/// `key` is the app's lyrics generation: it moves when a query is issued for a
/// new track (and on a forced refresh), which is exactly when `App::lyrics` is
/// replaced. A pointer would not do: `App::lyrics` is an `Option<Lyrics>` field
/// living at one address for the whole process, so `&Lyrics` can be identical
/// across a track change. Sidecar lyrics never change, so a key that stays put
/// for them is correct.
/// The identity of a `TrackCache` entry: the lyrics generation, the measured
/// surface, the timing mode and the document's optional duration.
type TrackKey = (u64, (i32, i32), RenderMode, Option<u64>);

#[derive(Default)]
struct TrackCache {
    /// The document identity plus the surface it was measured on and the
    /// timing mode it was built for: word positions depend on the ladder-sized
    /// widths, and line timing changes the units themselves.
    key: Option<TrackKey>,
    track: motion::Track,
    /// How many times the plane was built. A dev counter, not state; the unit
    /// test uses it to prove the cache really hits.
    builds: u32,
}

/// Whether LineSync/Estimated word synthesis is enabled (`ISLAND_WORD_SYNTH=0` disables it).
pub(crate) fn word_synth_enabled() -> bool {
    std::env::var("ISLAND_WORD_SYNTH").map_or(true, |v| v != "0")
}

impl TrackCache {
    /// Build the plane for `lyrics` at `size` in `mode`, measuring every unit
    /// with `measure`, unless this document was already built for this surface
    /// and mode.
    fn ensure(
        &mut self,
        key: u64,
        mode: RenderMode,
        lyrics: &Lyrics,
        size: (i32, i32),
        measure: &mut dyn FnMut(&str) -> f32,
    ) {
        if self.key == Some((key, size, mode, lyrics.duration_ms)) {
            return;
        }
        self.key = Some((key, size, mode, lyrics.duration_ms));
        let (synth, line_spans) = mode.plane_flags();
        if mode.approximate() && !lyrics.is_synced() {
            // Plain text has no positions of its own. The app normally hands
            // over its paced reading copy, but a raw document is paced here
            // rather than refused: once per document identity, never per
            // frame. The source document is left untouched.
            let view = crate::timing::reading_copy(lyrics, lyrics.duration_ms.unwrap_or(0));
            self.track =
                motion::Track::from_lyrics_measured_mode(&view, synth, line_spans, measure);
        } else {
            self.track =
                motion::Track::from_lyrics_measured_mode(lyrics, synth, line_spans, measure);
        }
        self.builds += 1;
        if std::env::var_os("ISLAND_TRACE").is_some() {
            crate::trace(&format!(
                "fullscreen track key={key} units={} word_timed={} synth={} line_units={} mode={}",
                self.track.len(),
                self.track.is_word_timed(),
                self.track.is_synthesized(),
                self.track.is_line_units(),
                mode.label()
            ));
        }
    }
}

/// Samples kept for the fullscreen frame-time trace.
const FRAME_SAMPLES: usize = 120;

/// Frame times of the last window, plus the process counters at its start.
/// A fixed array: recording a frame never allocates.
///
/// Shared with the D3D render thread (`d3d.rs`), which feeds it Clear +
/// Present durations while the GDI painter is bypassed. Only one of the two
/// feeds it at a time, so the trace lines never duplicate.
pub(crate) struct FrameRing {
    ms: [f32; FRAME_SAMPLES],
    /// Delivery interval between consecutive paints, same window.
    interval_ms: [f32; FRAME_SAMPLES],
    next: usize,
    window: Option<(Instant, u64)>,
    last: Option<Instant>,
    /// Scene cache outcomes in this window: a hit restores the last drawing
    /// instead of running D2D again. The ratio is the `cache=` trace field.
    hits: u32,
    misses: u32,
}

impl FrameRing {
    pub(crate) fn new() -> Self {
        Self {
            ms: [0.0; FRAME_SAMPLES],
            interval_ms: [0.0; FRAME_SAMPLES],
            next: 0,
            window: None,
            last: None,
            hits: 0,
            misses: 0,
        }
    }

    /// One frame reused the last drawing.
    pub(crate) fn hit(&mut self) {
        self.hits += 1;
    }

    /// One frame had to be drawn.
    pub(crate) fn miss(&mut self) {
        self.misses += 1;
    }

    /// Record one painted frame. Every `FRAME_SAMPLES` frames, narrate the
    /// window: median and p99 frame time and delivery interval, CPU share and
    /// working set. `theme` is the active named theme index, appended so a
    /// switch is visible in the same line.
    pub(crate) fn record(&mut self, elapsed: Duration, theme: usize) {
        let now = Instant::now();
        let cpu = crate::process_cpu_100ns();
        let (start, cpu_start) = *self.window.get_or_insert((now, cpu));
        let interval = self
            .last
            .map_or(0.0, |prev| now.duration_since(prev).as_secs_f32() * 1000.0);
        self.last = Some(now);
        self.ms[self.next] = elapsed.as_secs_f32() * 1000.0;
        self.interval_ms[self.next] = interval;
        self.next = (self.next + 1) % FRAME_SAMPLES;
        if self.next != 0 {
            return;
        }
        if std::env::var_os("ISLAND_TRACE").is_some() {
            // Sorting a copy keeps the ring intact and stays on the stack.
            let mut sorted = self.ms;
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let mut sorted_interval = self.interval_ms;
            sorted_interval.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let wall = now.duration_since(start).as_secs_f64().max(1e-9);
            let cpu_pct = cpu.saturating_sub(cpu_start) as f64 / (wall * 1e7) * 100.0;
            let ws_mb = crate::process_memory().0 as f64 / 1_048_576.0;
            let total = self.hits + self.misses;
            let cache = if total == 0 {
                0.0
            } else {
                self.hits as f64 / total as f64
            };
            crate::trace(&format!(
                "fullscreen frame p50={:.2} p99={:.2} cpu={:.1} ws={:.1} cache={:.2} theme={}",
                percentile(&sorted, 0.50),
                percentile(&sorted, 0.99),
                cpu_pct,
                ws_mb,
                cache,
                theme
            ));
            // The interval is its own line: delivery cadence, not draw cost.
            crate::trace(&format!(
                "fullscreen interval p50={:.2} p99={:.2}",
                percentile(&sorted_interval, 0.50),
                percentile(&sorted_interval, 0.99)
            ));
            self.hits = 0;
            self.misses = 0;
        }
        self.window = Some((now, cpu));
    }
}

/// Linear-interpolated percentile of a sorted sample.
fn percentile(sorted: &[f32; FRAME_SAMPLES], p: f64) -> f32 {
    let rank = p * (sorted.len() - 1) as f64;
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        sorted[lo] + (sorted[hi] - sorted[lo]) * (rank - lo as f64) as f32
    }
}

/// Font ladder, defined at 1080p and scaled by screen height: the largest unit
/// is 190 px, the floor 48 px, in 12 px steps.
const LADDER_TOP_1080: u32 = 190;
const LADDER_STEP_1080: u32 = 12;
const LADDER_FLOOR_1080: u32 = 48;
/// The floor never drops below this, however small the screen.
const LADDER_FLOOR_MIN: u32 = 24;

/// Share of the screen width lyric text may use before it steps down a rung.
pub(crate) const MAX_WIDTH_FRACTION: f32 = 0.72;

/// One design size scaled to this screen height. The back buffer is the
/// window's client rect, which the fullscreen window sizes to the screen.
fn scaled(size: u32, screen_h: i32) -> u32 {
    (size as f32 * screen_h.max(1) as f32 / 1080.0).round() as u32
}

/// The smallest rung at this screen height: 48 px at 1080p, never below 24.
pub(crate) fn font_floor(screen_h: i32) -> u32 {
    scaled(LADDER_FLOOR_1080, screen_h).max(LADDER_FLOOR_MIN)
}

/// The `down`-th rung of the ladder, largest first, clamped to the floor.
fn ladder_size(screen_h: i32, down: u32) -> u32 {
    let floor = font_floor(screen_h);
    let top = scaled(LADDER_TOP_1080, screen_h).max(floor);
    let step = scaled(LADDER_STEP_1080, screen_h).max(1);
    top.saturating_sub(down.saturating_mul(step)).max(floor)
}

/// The largest ladder size at which `text` fits `max_width`, or the floor when
/// none does. Pure: `measure` stands in for GDI text extents.
pub(crate) fn fit_font_size(
    text: &str,
    max_width: i32,
    screen_h: i32,
    measure: &mut dyn FnMut(&str, i32) -> i32,
) -> u32 {
    let floor = font_floor(screen_h);
    let mut down = 0;
    loop {
        let px = ladder_size(screen_h, down);
        if px == floor || measure(text, px as i32) <= max_width {
            return px;
        }
        down += 1;
    }
}

/// Width of a unit as it will be drawn: measured at the ladder size
/// `fit_font_size` picks for it. Shared by the GDI painter and the D2D
/// renderer, so the plane's word steps and the painted pixels agree.
pub(crate) fn drawn_width(
    text: &str,
    max_width: i32,
    screen_h: i32,
    measure: &mut dyn FnMut(&str, i32) -> i32,
) -> f32 {
    let px = fit_font_size(text, max_width, screen_h, measure) as i32;
    measure(text, px) as f32
}

/// Split `text` into at most two lines when it cannot fit `max_width` at
/// `font_size`, choosing the word boundary that minimises the wider line.
/// `None` when it already fits, or when there is no boundary to split at (a
/// single word is never character-split).
pub(crate) fn wrap_two_lines(
    text: &str,
    max_width: i32,
    font_size: i32,
    measure: &mut dyn FnMut(&str, i32) -> i32,
) -> Option<(String, String)> {
    if measure(text, font_size) <= max_width {
        return None;
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    if words.len() < 2 {
        return None;
    }
    let mut best: Option<(usize, i32)> = None;
    for split in 1..words.len() {
        let left = words[..split].join(" ");
        let right = words[split..].join(" ");
        let widest = measure(&left, font_size).max(measure(&right, font_size));
        if best.is_none_or(|(_, w)| widest < w) {
            best = Some((split, widest));
        }
    }
    let (split, _) = best?;
    Some((words[..split].join(" "), words[split..].join(" ")))
}

/// Painter's order for the visible window: faintest first, stable on ties, so
/// the centre unit lands on top and stays crisp. At most four items, so a
/// fixed array and an insertion sort, no allocation.
pub(crate) fn draw_order(items: &[(usize, f32)]) -> [(usize, f32); motion::VisibleWindow::MAX] {
    let mut order = [(0, 0.0); motion::VisibleWindow::MAX];
    order[..items.len()].copy_from_slice(items);
    for k in 1..items.len() {
        let mut j = k;
        while j > 0 && order[j].1 < order[j - 1].1 {
            order.swap(j, j - 1);
            j -= 1;
        }
    }
    order
}

// --- light trail -----------------------------------------------------------

/// Trail pens, brightest first. The GDI painter and the D2D renderer share the
/// count so the alpha buckets match.
pub(crate) const TRAIL_PENS: usize = 6;
/// Stroke width of every trail segment, in device pixels.
pub(crate) const TRAIL_WIDTH: f32 = 3.0;
/// Samples along the trail curve: 18 segments, as 2.1 drew them.
pub(crate) const TRAIL_STEPS: usize = 18;
/// Sideways bow of the trail, in px: enough that it reads as a stroke rather
/// than a ruler between the two points.
const TRAIL_BOW: f32 = 70.0;

/// The trail curve: a quadratic bezier from the previous unit to the current
/// one, bowed perpendicular to the move, sampled at [`TRAIL_STEPS`] points.
///
/// Pure, so the GDI pens and the D2D path provably draw the same stroke and
/// the geometry is testable without a window.
pub(crate) fn trail_points(from: (f32, f32), to: (f32, f32)) -> [(f32, f32); TRAIL_STEPS + 1] {
    let (x0, y0) = from;
    let (x1, y1) = to;
    let (dx, dy) = (x1 - x0, y1 - y0);
    let len = (dx * dx + dy * dy).sqrt().max(1.0);
    let (mx, my) = (
        (x0 + x1) * 0.5 - dy / len * TRAIL_BOW,
        (y0 + y1) * 0.5 + dx / len * TRAIL_BOW,
    );
    let mut points = [(0.0, 0.0); TRAIL_STEPS + 1];
    points[0] = (x0, y0);
    for (k, point) in points.iter_mut().enumerate().skip(1) {
        let t = k as f32 / TRAIL_STEPS as f32;
        let it = 1.0 - t;
        *point = (
            it * it * x0 + 2.0 * it * t * mx + t * t * x1,
            it * it * y0 + 2.0 * it * t * my + t * t * y1,
        );
    }
    points
}

/// Pen index for the segment ending at sample `step`: brightest at the head,
/// fading into the tail.
pub(crate) fn trail_pen(step: usize) -> usize {
    let t = step as f32 / TRAIL_STEPS as f32;
    ((1.0 - t) * (TRAIL_PENS - 1) as f32) as usize
}

/// Opacity of pen `step`, brightest first: 0.60, 0.51, 0.42, 0.33, 0.23, 0.14.
pub(crate) fn trail_pen_alpha(step: usize) -> f32 {
    0.55 * (1.0 - step as f32 / TRAIL_PENS as f32) + 0.05
}

/// What one fullscreen frame showed: the phase drives the lyric trace, the
/// line names its text, and the flag drives the frame timer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Painted {
    pub phase: motion::MotionPhase,
    /// Lyric line of the shown unit, for the trace's text.
    pub line: Option<usize>,
    /// Any motion still in flight (camera travel, cross-fade, pre-roll).
    pub in_flight: bool,
    /// Line mode's teleprompter progress, `0..=1`, for the trace's additive
    /// `scroll=` field. `None` for the word and forced planes.
    pub scroll: Option<f32>,
}

impl Painted {
    fn idle() -> Self {
        Self {
            phase: motion::MotionPhase::Idle,
            line: None,
            in_flight: false,
            scroll: None,
        }
    }
}

/// Whether a frame still has motion to deliver: the camera is travelling, or
/// a pre-roll / fade-out is changing the text's opacity.
fn in_flight(phase: motion::MotionPhase, cam: motion::Camera) -> bool {
    cam.settled < 1.0
        || matches!(
            phase,
            motion::MotionPhase::PreRoll { .. } | motion::MotionPhase::FadingOut { .. }
        )
}

/// Whether the light trail is drawn this frame: it belongs to the word plane's
/// camera move, never to the line teleprompter, and reduced motion drops it.
pub(crate) fn trail_visible(
    mode: RenderMode,
    phase: motion::MotionPhase,
    settled: f32,
    reduced: bool,
) -> bool {
    !mode.scrolls()
        && !reduced
        && settled < 1.0
        && matches!(
            phase,
            motion::MotionPhase::Active { .. } | motion::MotionPhase::FadingOut { .. }
        )
        && phase.index().is_some_and(|index| index > 0)
}

/// The 240x135 Mist backdrop: one reusable DIB, its header (StretchDIBits
/// needs it) and the software renderer. Freed with the back buffer.
struct MistSurface {
    bitmap: HBITMAP,
    bits: *mut u8,
    info: BITMAPINFO,
    mist: crate::mist::Mist,
    waves: crate::waves::Motion,
}

impl MistSurface {
    fn new(dc: HDC) -> Option<Self> {
        let (w, h) = (crate::mist::WIDTH as i32, crate::mist::HEIGHT as i32);
        let (bitmap, bits) = unsafe { crate::create_dib(dc, w, h) };
        if bitmap.is_null() || bits.is_null() {
            if !bitmap.is_null() {
                unsafe { DeleteObject(bitmap) };
            }
            return None;
        }
        Some(Self {
            bitmap,
            bits: bits as *mut u8,
            info: crate::dib_info(w, h),
            waves: Default::default(),
            mist: crate::mist::Mist::new(
                crate::mist::WIDTH,
                crate::mist::HEIGHT,
                crate::mist::SCALE,
            ),
        })
    }

    /// Render the small buffer, then stretch it over the whole back buffer.
    /// `SRCCOPY` with the DC's default `COLORONCOLOR` stretch mode: nearest
    /// pixel, no halftone averaging.
    ///
    /// The look is chosen by the explicit theme index, never by comparing
    /// gradient arrays: two themes may legitimately share a stop, and a
    /// palette comparison would then paint the wrong one.
    #[allow(clippy::too_many_arguments)]
    fn paint(
        &mut self,
        dc: HDC,
        w: i32,
        h: i32,
        drift: f32,
        audio: (Option<(f32, f32)>, [f32; 3]),
        theme_index: usize,
        art: Option<&Artwork>,
    ) -> bool {
        let len = crate::mist::WIDTH * crate::mist::HEIGHT * 4;
        let buf = unsafe { std::slice::from_raw_parts_mut(self.bits, len) };
        if (crate::themes::SPEAKER..=crate::themes::NORDIC_AURORA).contains(&theme_index) {
            crate::waves::render_art(
                buf,
                w as f32 / h as f32,
                theme_index,
                self.waves.sample(audio.1),
                art,
            );
        } else if theme_index == crate::themes::TIDE {
            crate::mist::render_tide(buf, w as f32 / h as f32, drift, audio.1);
        } else {
            self.mist.render(
                buf,
                drift,
                audio.0,
                &crate::themes::theme(theme_index).gradient,
            );
        }
        unsafe {
            StretchDIBits(
                dc,
                0,
                0,
                w,
                h,
                0,
                0,
                crate::mist::WIDTH as i32,
                crate::mist::HEIGHT as i32,
                self.bits as *const c_void,
                &self.info,
                DIB_RGB_COLORS,
                SRCCOPY,
            ) > 0
        }
    }
}

impl Drop for MistSurface {
    fn drop(&mut self) {
        unsafe { DeleteObject(self.bitmap) };
    }
}

/// Whether the timing pill has anything to do for this plane: the painter's
/// form of the UI's `Action::enabled(can_toggle_timing)`. Word and reading
/// planes offer no choice, and without forced-word synthesis the line is the
/// only honest unit, so the pill is drawn greyed instead of acting.
pub(crate) fn timing_pill_enabled(mode: RenderMode, synth: bool) -> bool {
    synth && matches!(mode, RenderMode::Line | RenderMode::Forced)
}

/// The left edge of the status marker: just outside the drawn run, so it never
/// overlaps the lyric and the lyric never moves for it.
pub(crate) fn status_origin(center_x: f32, half_width: f32, px: f32) -> f32 {
    center_x + half_width + px * 0.35
}

/// Owns the fullscreen back buffer and the GDI objects reused every frame.
pub struct Fullscreen {
    dc: HDC,
    bitmap: HBITMAP,
    prev: HGDIOBJ,
    size: (i32, i32),
    fonts: Vec<FontSlot>,
    font: Option<(i32, i32)>,
    /// Trail pens, brightest first.
    pens: Vec<HPEN>,
    bg: HBRUSH,
    /// The plane for the current lyric document, reused across frames.
    track: TrackCache,
    /// The last 120 frame times, for the trace line.
    frames: FrameRing,
    /// Loopback beat capture, present only while fullscreen is open with
    /// motion enabled. Dropped with the back buffer.
    beat: Option<crate::beat::BeatDetector>,
    /// Last onset sequence the render path consumed.
    beat_seq: u32,
    /// The Mist backdrop, allocated on the first animated frame and freed
    /// with the back buffer.
    mist: Option<MistSurface>,
    /// Seconds since the last onset, and that onset's clamped peak.
    ripple_age: f32,
    ripple_amp: f32,
    /// Plasma drift, advanced by wall time: background motion, never the
    /// playback clock.
    drift: f32,
    /// When the previous fullscreen frame was painted, for the frame delta.
    last_paint: Option<Instant>,
    /// The flat backdrop for reduced motion: the active theme's dark end.
    mist_bg: HBRUSH,
    /// The named theme the pens, brushes, palette and ink currently belong to.
    theme_key: Option<usize>,
    /// The active theme index, echoed in the frame trace.
    theme_index: usize,
    /// Whether forced-word synthesis is available, read once: the painter
    /// consults it every frame the bar is up, and it is a process constant.
    synth_enabled: bool,
    /// The bar's labels, refilled in place: no per-frame `Vec<String>`.
    labels: controls::Labels,
    /// The control bar's pill brushes and pens, keyed by the colour they were
    /// made for: the row alternates enabled and disabled pills, so one slot
    /// per colour would thrash. A handful at most, remade on a theme switch.
    bar_fills: Vec<(COLORREF, HBRUSH)>,
    bar_pens: Vec<(COLORREF, HPEN)>,
    /// The offset pill's backing brush per alpha bucket, so its fade does not
    /// create and delete a brush every frame.
    pill_brushes: [Option<HBRUSH>; PILL_ALPHA_STEPS + 1],
    /// Base backdrop and ink of that theme.
    bg_rgb: (u8, u8, u8),
    ink: (u8, u8, u8),
}

/// Alpha buckets for the offset pill's cached brushes: 1/16 is far below
/// what the eye resolves on a 300 ms fade.
const PILL_ALPHA_STEPS: usize = 16;

/// Cap of the bar's per-colour GDI object caches: the row uses at most the
/// enabled and disabled colour of one theme, so this is never reached in
/// practice and only bounds a pathological palette.
const MAX_CACHED_GDI: usize = 8;

impl Fullscreen {
    pub fn new() -> Self {
        unsafe {
            let dc = CreateCompatibleDC(ptr::null_mut());
            let (bitmap, _) = crate::create_dib(dc, 8, 8);
            let prev = SelectObject(dc, bitmap);
            SetBkMode(dc, TRANSPARENT as i32);
            let bg = CreateSolidBrush(solid(BG));
            let mist_bg = CreateSolidBrush(solid((
                crate::mist::BASE[0],
                crate::mist::BASE[1],
                crate::mist::BASE[2],
            )));
            let pens = (0..TRAIL_PENS)
                .map(|step| {
                    CreatePen(
                        PS_SOLID,
                        TRAIL_WIDTH as i32,
                        shade_of(trail_pen_alpha(step), INK, BG),
                    )
                })
                .collect();
            Self {
                dc,
                bitmap,
                prev,
                size: (8, 8),
                fonts: Vec::new(),
                font: None,
                pens,
                bg,
                track: TrackCache::default(),
                frames: FrameRing::new(),
                beat: None,
                beat_seq: 0,
                mist: None,
                ripple_age: 0.0,
                ripple_amp: 0.0,
                drift: 0.0,
                last_paint: None,
                mist_bg,
                theme_key: None,
                theme_index: 0,
                synth_enabled: word_synth_enabled(),
                labels: controls::Labels::default(),
                bar_fills: Vec::new(),
                bar_pens: Vec::new(),
                pill_brushes: [None; PILL_ALPHA_STEPS + 1],
                bg_rgb: BG,
                ink: INK,
            }
        }
    }

    /// The back buffer, reallocated only when the client size changes.
    fn ensure(&mut self, w: i32, h: i32) {
        if self.size == (w, h) {
            return;
        }
        unsafe {
            if !self.bitmap.is_null() {
                SelectObject(self.dc, self.prev);
                DeleteObject(self.bitmap);
            }
            let (bitmap, _) = crate::create_dib(self.dc, w, h);
            self.prev = SelectObject(self.dc, bitmap);
            self.bitmap = bitmap;
        }
        self.size = (w, h);
    }

    /// Adopt a named theme: its full four-stop backdrop gradient, ink and the
    /// pens that carry the ink. GDI objects are recreated only when the theme
    /// actually changes.
    ///
    /// The gradient is the whole point: the named look is the shader's palette,
    /// not just its darkest stop used as a flat background. The plasma indexes
    /// this palette exactly the same way, and the liquid/orb colours
    /// are these same stops.
    fn apply_theme(&mut self, index: usize, theme: &NamedTheme) {
        if self.theme_key == Some(index) {
            return;
        }
        self.theme_key = Some(index);
        self.theme_index = index;
        self.bg_rgb = rgb(theme.base());
        self.ink = rgb(theme.text);
        let (ink, bg) = (rgb(theme.trail()), self.bg_rgb);
        crate::trace(&format!(
            "fullscreen theme index={index} name={} stop0=#{:02x}{:02x}{:02x}",
            theme.name, theme.gradient[0][0], theme.gradient[0][1], theme.gradient[0][2]
        ));
        // Every cached object was made for the old colours.
        self.drop_cached_gdi();
        unsafe {
            // A failed create keeps the previous object: drawing with a null
            // handle would silently lose the backdrop, and GDI out-of-memory
            // is far more likely to be transient than the old brush is wrong.
            let brush = CreateSolidBrush(solid(bg));
            if !brush.is_null() {
                DeleteObject(self.bg);
                self.bg = brush;
            }
            let mist = CreateSolidBrush(solid(bg));
            if !mist.is_null() {
                DeleteObject(self.mist_bg);
                self.mist_bg = mist;
            }
            // All-or-nothing: a partially built pen set would mix old and new
            // inks, and deleting the old pens while one is still referenced
            // would be worse than keeping the old set.
            let mut fresh = Vec::with_capacity(TRAIL_PENS);
            for step in 0..TRAIL_PENS {
                let pen = CreatePen(
                    PS_SOLID,
                    TRAIL_WIDTH as i32,
                    shade_of(trail_pen_alpha(step), ink, bg),
                );
                if pen.is_null() {
                    break;
                }
                fresh.push(pen);
            }
            if fresh.len() == TRAIL_PENS {
                for pen in self.pens.drain(..) {
                    DeleteObject(pen);
                }
                self.pens = fresh;
            } else {
                for pen in fresh {
                    DeleteObject(pen);
                }
            }
        }
    }

    /// Delete every GDI object cached for the bar and the pill. Called when
    /// the theme changes (their colours are stale) and when fullscreen closes.
    fn drop_cached_gdi(&mut self) {
        unsafe {
            for (_, brush) in self.bar_fills.drain(..) {
                DeleteObject(brush);
            }
            for (_, pen) in self.bar_pens.drain(..) {
                DeleteObject(pen);
            }
            for slot in &mut self.pill_brushes {
                if let Some(brush) = slot.take() {
                    DeleteObject(brush);
                }
            }
        }
    }

    /// The cached brush for `color`, created once per colour.
    fn bar_brush(&mut self, color: COLORREF) -> HBRUSH {
        if let Some((_, brush)) = self.bar_fills.iter().find(|(c, _)| *c == color) {
            return *brush;
        }
        let brush = unsafe { CreateSolidBrush(color) };
        if brush.is_null() {
            return ptr::null_mut();
        }
        // The bar only ever uses a couple of colours; a cap turns a runaway
        // palette into one eviction instead of a leak.
        if self.bar_fills.len() >= MAX_CACHED_GDI {
            let (_, old) = self.bar_fills.remove(0);
            unsafe { DeleteObject(old) };
        }
        self.bar_fills.push((color, brush));
        brush
    }

    /// The cached pen for `color`, created once per colour.
    fn bar_pen(&mut self, color: COLORREF) -> HPEN {
        if let Some((_, pen)) = self.bar_pens.iter().find(|(c, _)| *c == color) {
            return *pen;
        }
        let pen = unsafe { CreatePen(PS_SOLID, 1, color) };
        if pen.is_null() {
            return ptr::null_mut();
        }
        if self.bar_pens.len() >= MAX_CACHED_GDI {
            let (_, old) = self.bar_pens.remove(0);
            unsafe { DeleteObject(old) };
        }
        self.bar_pens.push((color, pen));
        pen
    }

    /// The offset pill's backing brush for an alpha bucket, created on first
    /// use and reused while the bucket repeats.
    fn pill_brush(&mut self, alpha: f32) -> HBRUSH {
        let bucket = ((alpha * 0.85).clamp(0.0, 1.0) * PILL_ALPHA_STEPS as f32).round() as usize;
        if let Some(brush) = self.pill_brushes[bucket] {
            return brush;
        }
        let color = blended(
            (0x12, 0x12, 0x18),
            bucket as f32 / PILL_ALPHA_STEPS as f32,
            self.bg_rgb,
        );
        let brush = unsafe { CreateSolidBrush(color) };
        if !brush.is_null() {
            self.pill_brushes[bucket] = Some(brush);
        }
        brush
    }

    /// The theme's ink at `alpha`, over its backdrop.
    fn shade(&self, alpha: f32) -> COLORREF {
        shade_of(alpha, self.ink, self.bg_rgb)
    }

    fn font(&mut self, px: i32, weight: i32) -> HFONT {
        if let Some(slot) = self.fonts.iter().find(|f| f.px == px && f.weight == weight) {
            return slot.handle;
        }
        let handle = crate::text::fullscreen_font(px, weight);
        self.fonts.push(FontSlot { px, weight, handle });
        handle
    }

    fn select_font(&mut self, px: i32, weight: i32) {
        if self.font == Some((px, weight)) {
            return;
        }
        let handle = self.font(px, weight);
        if !handle.is_null() {
            unsafe { SelectObject(self.dc, handle) };
            self.font = Some((px, weight));
        }
    }

    fn measure(&mut self, text: &str, px: i32, weight: i32) -> (i32, i32) {
        self.select_font(px, weight);
        let wide: Vec<u16> = text.encode_utf16().collect();
        let mut size = SIZE { cx: 0, cy: 0 };
        unsafe { GetTextExtentPoint32W(self.dc, wide.as_ptr(), wide.len() as i32, &mut size) };
        (size.cx, size.cy)
    }

    /// The width `draw_unit` will paint for `text` on this surface.
    fn unit_width(&mut self, text: &str, screen_w: i32, screen_h: i32) -> f32 {
        let max_width = (screen_w as f32 * MAX_WIDTH_FRACTION) as i32;
        let mut measure = |s: &str, px: i32| self.measure(s, px, 700).0;
        drawn_width(text, max_width, screen_h, &mut measure)
    }

    /// Draw one run. `x` is the anchor, `y` the vertical centre.
    #[allow(clippy::too_many_arguments)]
    fn draw(
        &mut self,
        text: &str,
        x: f32,
        y: f32,
        px: f32,
        weight: i32,
        color: COLORREF,
        center: bool,
    ) {
        if text.is_empty() {
            return;
        }
        let px = px.round().max(8.0) as i32;
        let (tw, th) = self.measure(text, px, weight);
        let x = if center { x - tw as f32 * 0.5 } else { x };
        let y = y - th as f32 * 0.5;
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            SetTextColor(self.dc, color);
            TextOutW(
                self.dc,
                x.round() as i32,
                y.round() as i32,
                wide.as_ptr(),
                wide.len() as i32,
            );
        }
    }

    /// Draw one plane unit at its camera-relative position.
    ///
    /// The size comes from the font ladder: the largest rung at which the
    /// whole unit fits the 0.72 safe width, with no horizontal-only
    /// compression, so glyphs keep their aspect ratio. A multi-word line may
    /// wrap to two centered lines once even the floor cannot fit it.
    #[allow(clippy::too_many_arguments)]
    fn draw_unit(
        &mut self,
        track: &motion::Track,
        lyrics: &Lyrics,
        index: usize,
        cam: motion::Camera,
        cx: f32,
        cy: f32,
        screen_w: i32,
        screen_h: i32,
        alpha: f32,
    ) {
        let (px, py) = track.point(index);
        self.draw_unit_at(
            track,
            lyrics,
            index,
            cx + (px - cam.x),
            cy + (py - cam.y),
            screen_w,
            screen_h,
            alpha,
            None,
        );
    }

    /// Draw one unit centred on an explicit surface point. Line mode places
    /// the teleprompter slots this way: horizontal centre fixed, vertical
    /// offset from the scroll, never from the camera. `status`, when set, is
    /// drawn just outside the measured run: it is never part of the text the
    /// ladder or the wrap sees.
    #[allow(clippy::too_many_arguments)]
    fn draw_unit_at(
        &mut self,
        track: &motion::Track,
        lyrics: &Lyrics,
        index: usize,
        sx: f32,
        sy: f32,
        screen_w: i32,
        screen_h: i32,
        alpha: f32,
        status: Option<&str>,
    ) {
        // Cull before rasterising: the ribbon runs off screen within a verse.
        if sx < -screen_w as f32 * 0.5
            || sx > screen_w as f32 * 1.5
            || sy < -(screen_h as f32)
            || sy > screen_h as f32 * 3.0
        {
            return;
        }
        let text = track.text(index, lyrics);
        if text.is_empty() {
            return;
        }
        let max_width = (screen_w as f32 * MAX_WIDTH_FRACTION) as i32;
        let mut measure = |s: &str, px: i32| self.measure(s, px, 700).0;
        let size = fit_font_size(text, max_width, screen_h, &mut measure);
        // Only whole lines wrap, and only at the floor: a word that does not
        // fit there is left to clip the margin rather than broken mid-word.
        let wrap = if size == font_floor(screen_h)
            && matches!(
                lyrics.timing,
                TimingQuality::LineSync | TimingQuality::Estimated
            ) {
            wrap_two_lines(text, max_width, size as i32, &mut measure)
        } else {
            None
        };
        let half = match wrap {
            Some((first, second)) => {
                // The two line centres sit half a line above and below the
                // unit centre, so the block stays centered on the plane point.
                let half = size as f32 * 0.5;
                self.draw(
                    &first,
                    sx,
                    sy - half,
                    size as f32,
                    700,
                    self.shade(alpha),
                    true,
                );
                self.draw(
                    &second,
                    sx,
                    sy + half,
                    size as f32,
                    700,
                    self.shade(alpha),
                    true,
                );
                let a = self.measure(&first, size as i32, 700).0 as f32;
                let b = self.measure(&second, size as i32, 700).0 as f32;
                a.max(b) * 0.5
            }
            None => {
                self.draw(text, sx, sy, size as f32, 700, self.shade(alpha), true);
                self.measure(text, size as i32, 700).0 as f32 * 0.5
            }
        };
        if let Some(status) = status {
            let px = (size as f32 * 0.5).max(10.0);
            self.draw(
                status,
                status_origin(sx, half, size as f32),
                sy,
                px,
                400,
                self.shade(alpha * 0.5),
                false,
            );
        }
    }

    /// The light trail: the camera's own path from the previous point to the
    /// current one, drawn as a fading comet tail under the arriving word.
    ///
    /// Chosen over the type echo (needs outlined text, which the GDI path does
    /// not have without a second font pass) and the speed lines (radial strokes
    /// read as decoration rather than direction). The trail *is* the camera
    /// move, so a forward and a backward seek look different for free.
    fn trail(
        &mut self,
        track: &motion::Track,
        index: usize,
        cam: motion::Camera,
        cx: f32,
        cy: f32,
    ) {
        let (pax, pay) = track.point(index - 1);
        let (pbx, pby) = track.point(index);
        let points = trail_points(
            (cx + pax - cam.x, cy + pay - cam.y),
            (cx + pbx - cam.x, cy + pby - cam.y),
        );
        for (k, point) in points.iter().enumerate().skip(1) {
            let pen = self.pens[trail_pen(k)];
            let last = points[k - 1];
            unsafe {
                SelectObject(self.dc, pen);
                MoveToEx(self.dc, last.0 as i32, last.1 as i32, ptr::null_mut());
                LineTo(self.dc, point.0 as i32, point.1 as i32);
            }
        }
    }

    /// Truncate `text` on an ellipsis so it cannot run into the Esc hint.
    fn fit(&mut self, text: &str, px: i32, max_w: f32) -> String {
        if self.measure(text, px, 400).0 as f32 <= max_w {
            return text.to_string();
        }
        // Grow one kept prefix and one reused probe: no per-character clone,
        // so measuring the ellipsis costs no allocation after the first.
        let mut out = String::new();
        let mut probe = String::new();
        for ch in text.chars() {
            out.push(ch);
            probe.clear();
            probe.push_str(&out);
            probe.push('…');
            if self.measure(&probe, px, 400).0 as f32 > max_w {
                out.pop();
                break;
            }
        }
        out.push('…');
        out
    }

    /// Which control-bar button is under this point, laid out exactly as the
    /// painter lays it out. `w`/`h` are the surface size: the caller knows the
    /// screen even before the first frame.
    pub fn control_hit(
        &mut self,
        w: i32,
        h: i32,
        x: f32,
        y: f32,
        theme_name: &str,
        timing: Option<&str>,
    ) -> Option<controls::Action> {
        let mut labels = std::mem::take(&mut self.labels);
        labels.update(theme_name, timing);
        let (refs, len) = labels.refs();
        let mut measure = |s: &str, px: i32| self.measure(s, px, 600).0 as f32;
        let buttons = controls::layout(w, h, &refs[..len], &mut measure);
        let hit = controls::hit(&buttons, x, y);
        self.labels = labels;
        hit
    }

    /// The control bar: a row of pills, drawn only while it is up. Its brush
    /// and pen are cached until their colour changes, and its fonts are
    /// dropped with the session (`release`).
    fn draw_controls(&mut self, theme: &NamedTheme, mode: RenderMode) {
        let (w, h) = self.size;
        let timing = mode.timing_label();
        let timing_enabled = timing.is_some() && timing_pill_enabled(mode, self.synth_enabled);
        // Taken out so the strings can be borrowed while `self` is borrowed
        // mutably by the GDI calls; put back with its buffers at the end.
        let mut labels = std::mem::take(&mut self.labels);
        labels.update(theme.name, timing);
        let (refs, len) = labels.refs();
        let mut measure = |s: &str, px: i32| self.measure(s, px, 600).0 as f32;
        let buttons = controls::layout(w, h, &refs[..len], &mut measure);
        let px = controls::font_px(h) as f32;
        for index in 0..len {
            let (action, text) = refs[index];
            let (_, rect) = buttons[index];
            // The same gate the click path consults: a pill with nothing to
            // switch is drawn greyed in its slot, never hidden or moved, so
            // the row never reflows.
            let enabled = action.enabled(timing_enabled);
            let (fill, border, ink) = if enabled {
                (
                    solid(rgb(theme.hud_bg)),
                    solid(rgb(theme.hud_border)),
                    solid(rgb(theme.hud_text)),
                )
            } else {
                (
                    blended(rgb(theme.hud_bg), 0.55, self.bg_rgb),
                    blended(rgb(theme.hud_border), 0.45, self.bg_rgb),
                    blended(rgb(theme.hud_text), 0.35, self.bg_rgb),
                )
            };
            let brush = self.bar_brush(fill);
            let pen = self.bar_pen(border);
            unsafe {
                let prev_brush = SelectObject(self.dc, brush);
                let prev_pen = SelectObject(self.dc, pen);
                RoundRect(
                    self.dc,
                    rect.x.round() as i32,
                    rect.y.round() as i32,
                    rect.right().round() as i32,
                    rect.bottom().round() as i32,
                    rect.h.round() as i32,
                    rect.h.round() as i32,
                );
                SelectObject(self.dc, prev_brush);
                SelectObject(self.dc, prev_pen);
            }
            self.draw(text, rect.mid_x(), rect.mid_y(), px, 600, ink, true);
        }
        self.labels = labels;
    }

    /// Free the back buffer. Called when fullscreen closes: the surface is
    /// transient, and an 8 MB DIB parked for the rest of the process would be a
    /// footprint regression for a feature that is not even on screen.
    pub fn release(&mut self) {
        // The capture thread belongs to the open session: Drop signals it and
        // joins with a bounded wait before the atomics go away.
        self.beat = None;
        self.beat_seq = 0;
        // The Mist surface is the other transient allocation: its DIB goes
        // with the back buffer, and the next open starts from a clean phase.
        self.mist = None;
        self.ripple_age = 0.0;
        self.ripple_amp = 0.0;
        self.drift = 0.0;
        self.last_paint = None;
        // The bar and pill objects belong to the open session too.
        self.drop_cached_gdi();
        // Fonts belong to the session too: the bar's labels create them while
        // it is open, and Esc gives every GDI handle back.
        unsafe {
            SelectObject(self.dc, GetStockObject(DEFAULT_GUI_FONT));
            for slot in self.fonts.drain(..) {
                if !slot.handle.is_null() {
                    DeleteObject(slot.handle);
                }
            }
        }
        self.font = None;
        if !self.bitmap.is_null() {
            unsafe {
                SelectObject(self.dc, self.prev);
                DeleteObject(self.bitmap);
            }
            self.bitmap = ptr::null_mut();
        }
        self.size = (0, 0);
    }

    /// Text of the unit at `index` in the cached plane, for trace output.
    pub fn track_text<'a>(&self, index: usize, lyrics: &'a Lyrics) -> &'a str {
        self.track.track.text(index, lyrics)
    }

    /// Paint one frame. The returned phase is what the trace reports; the
    /// in-flight flag keeps the frame timer fast until the motion settles.
    /// `mode` is the resolved timing plane, `theme_index`/`theme` the named
    /// look, and `bar_visible` whether the controls bar is up.
    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &mut self,
        hwnd: HWND,
        lyrics: Option<&Lyrics>,
        lyrics_key: u64,
        mode: RenderMode,
        theme_index: usize,
        theme: &NamedTheme,
        at_ms: u64,
        is_playing: bool,
        held_at_end: bool,
        reduced: bool,
        title: &str,
        hud: Option<(&str, f32)>,
        bar_visible: bool,
        art: Option<&Artwork>,
    ) -> Painted {
        let now = Instant::now();
        let dt = crate::mist::paint_dt(self.last_paint, now);
        self.last_paint = Some(now);
        let mut rc: RECT = unsafe { std::mem::zeroed() };
        if unsafe { GetClientRect(hwnd, &mut rc) } == 0 {
            return Painted::idle();
        }
        let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
        if w <= 0 || h <= 0 {
            return Painted::idle();
        }
        self.ensure(w, h);
        self.apply_theme(theme_index, theme);

        let full = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        // The Mist backdrop covers every pixel when it runs; reduced motion
        // gets the flat base instead, and a failed allocation falls back to
        // the ordinary background.
        if !(crate::mist::animated(reduced) && self.paint_mist(w, h, dt, art)) {
            let brush = if reduced { self.mist_bg } else { self.bg };
            unsafe { FillRect(self.dc, &full, brush) };
        }

        let (cx, cy) = (w as f32 * 0.5, h as f32 * 0.5);
        let mut painted = Painted::idle();
        let mut message = None;

        if let Some(lyrics) = lyrics {
            // The cache is moved out so the measurer can borrow `self`
            // (fonts, DC) while the plane is built; then it goes back. A plain
            // document is paced into a reading copy by the cache instead of
            // being refused: the app normally hands that copy over already.
            let mut cache = std::mem::take(&mut self.track);
            cache.ensure(lyrics_key, mode, lyrics, (w, h), &mut |text| {
                self.unit_width(text, w, h)
            });
            self.track = cache;
            if self.track.track.is_empty() {
                message = Some("No lyrics for this track");
            } else {
                // The draw helpers take &mut self, so the cached plane is
                // moved out for the pass and put back after: a move, not an
                // allocation.
                let track = std::mem::take(&mut self.track.track);
                let phase = track.state(at_ms, is_playing, held_at_end);
                // Pre-roll drives the camera onto the upcoming unit;
                // everything else uses the adaptive ease (and the word
                // lookahead) of the selected unit.
                let cam = match phase {
                    motion::MotionPhase::PreRoll { index, .. } => {
                        track.preroll_camera(at_ms, index, reduced)
                    }
                    _ => track.camera_at(at_ms, reduced),
                };
                painted = Painted {
                    phase,
                    line: phase.index().and_then(|i| track.line(i)),
                    in_flight: in_flight(phase, cam),
                    scroll: None,
                };

                if mode.scrolls() {
                    // The teleprompter: previous above, current centred,
                    // next below, scrolled by the transition into the
                    // current line. No karaoke fill and no trail: the line
                    // is one uniform ink. The approximate-timing marker
                    // rides beside the current line, outside its measured
                    // text, so the plane never shifts for it.
                    let scroll = track.line_scroll(at_ms, reduced);
                    painted.scroll = Some(scroll.progress);
                    let status = mode.status();
                    let current = status.map(|_| scroll.into);
                    for slot in track.line_window(at_ms, reduced).items() {
                        let marker = if current == Some(slot.index) {
                            status
                        } else {
                            None
                        };
                        self.draw_unit_at(
                            &track,
                            lyrics,
                            slot.index,
                            cx,
                            cy + slot.dy,
                            w,
                            h,
                            slot.alpha,
                            marker,
                        );
                    }
                } else {
                    // The trail is the camera's move, under the arriving word.
                    // Kept to Active/FadingOut exactly as 2.2 had it, and
                    // never in line mode.
                    if trail_visible(mode, phase, cam.settled, reduced) {
                        if let Some(index) = phase.index() {
                            self.trail(&track, index, cam, cx, cy);
                        }
                    }
                    // At most four units, faintest first, so the centre is
                    // painted last.
                    let window = track.visible_words(at_ms, phase, cam.settled);
                    for &(index, alpha) in draw_order(window.items())[..window.len()].iter() {
                        self.draw_unit(&track, lyrics, index, cam, cx, cy, w, h, alpha);
                    }
                }
                self.track.track = track;
            }
        } else {
            message = Some("No lyrics for this track");
        }

        if let Some(message) = message {
            let px = (h as f32 / 24.0).clamp(18.0, 40.0);
            self.draw(message, cx, cy, px, 400, self.shade(0.45), true);
        }

        // No chrome on the window; name the track and the way out.
        let chrome = (h / 60).clamp(12, 36) as f32;
        let y = h as f32 - 30.0;
        let title = self.fit(title, chrome as i32, w as f32 - 220.0);
        self.draw(&title, 32.0, y, chrome, 400, self.shade(0.32), false);
        let (tw, _) = self.measure("Esc  close", chrome as i32, 400);
        self.draw(
            "Esc  close",
            w as f32 - 32.0 - tw as f32,
            y,
            chrome,
            400,
            self.shade(0.32),
            false,
        );

        // The offset pill: bottom-centre, above the track line and above the
        // control bar when that is up. Its alpha is already faded by the
        // caller (or pinned under reduced motion), and GDI gets that alpha by
        // blending towards the background.
        let lift = if bar_visible {
            controls::bar_height(h) + 10.0
        } else {
            0.0
        };
        if let Some((text, alpha)) = hud {
            if alpha > 0.01 {
                let px = (h / 50).clamp(14, 40);
                let weight = 600;
                let (tw, th) = self.measure(text, px, weight);
                let pad_x = (px as f32 * 0.9) as i32;
                let pad_y = (px as f32 * 0.45) as i32;
                let pw = tw + pad_x * 2;
                let ph = th + pad_y * 2;
                let x = (w - pw) / 2;
                let top = h - 30 - chrome as i32 - 26 - ph - lift as i32;
                // The backing fades with the pill, so its brush is cached per
                // alpha bucket instead of being created and deleted per frame.
                let brush = self.pill_brush(alpha);
                unsafe {
                    let pen = GetStockObject(NULL_PEN);
                    let prev_brush = SelectObject(self.dc, brush);
                    let prev_pen = SelectObject(self.dc, pen);
                    RoundRect(self.dc, x, top, x + pw, top + ph, ph, ph);
                    SelectObject(self.dc, prev_brush);
                    SelectObject(self.dc, prev_pen);
                }
                self.draw(
                    text,
                    w as f32 * 0.5,
                    top as f32 + ph as f32 * 0.5,
                    px as f32,
                    weight,
                    blended(self.ink, alpha, self.bg_rgb),
                    true,
                );
            }
        }

        // The control bar: only while it is up, and every GDI object it needs
        // is created and deleted inside this draw.
        if bar_visible {
            self.draw_controls(theme, mode);
        }

        unsafe {
            let window = GetDC(hwnd);
            BitBlt(window, 0, 0, w, h, self.dc, 0, 0, SRCCOPY);
            ReleaseDC(hwnd, window);
            // The timer paints outside WM_PAINT; clear the update region so the
            // default paint handler does not run for nothing.
            ValidateRect(hwnd, ptr::null());
        }
        painted
    }

    /// Advance the backdrop state and draw the Mist plasma. Returns whether it
    /// painted; the caller falls back to the flat background when it did not.
    fn paint_mist(&mut self, w: i32, h: i32, dt: f32, art: Option<&Artwork>) -> bool {
        // One onset cursor for the whole frame: the ripple and the trace line
        // share it, so the line still fires exactly once per onset.
        if let Some(beat) = &self.beat {
            if let Some((seq, peak)) = beat.atoms().take_onset(self.beat_seq) {
                self.beat_seq = seq;
                self.ripple_age = 0.0;
                self.ripple_amp = crate::mist::onset_amp(peak);
                let energy = beat.atoms().bass_energy();
                crate::trace(&format!(
                    "beat onset seq={seq} peak={peak:.3} energy={energy:.6}"
                ));
            }
        }
        self.ripple_age += dt;
        if self.ripple_age >= crate::mist::LIFE {
            // Bounded: a finished ripple is exactly zero, not a tiny tail
            // that runs forever.
            self.ripple_age = crate::mist::LIFE;
            self.ripple_amp = 0.0;
        }
        self.drift += dt * crate::mist::DRIFT_PER_SEC;
        let phase = (self.ripple_age / crate::mist::LIFE).clamp(0.0, 1.0);
        let ripple = (self.ripple_amp > 0.0).then_some((phase, self.ripple_amp));
        if self.mist.is_none() {
            self.mist = MistSurface::new(self.dc);
        }
        let Some(surface) = &mut self.mist else {
            return false;
        };
        let levels = self.beat.as_ref().map_or([0.; 3], |b| b.atoms().levels());
        surface.paint(
            self.dc,
            w,
            h,
            self.drift,
            (ripple, levels),
            self.theme_index,
            art,
        )
    }

    /// Record one painted frame for the `[trace] fullscreen frame` line. The
    /// theme index is echoed so a switch is visible in the log even when the
    /// frame rate says nothing changed.
    pub fn record_frame(&mut self, elapsed: Duration, theme_index: usize) {
        self.frames.record(elapsed, theme_index);
    }

    /// The beat detector's shared state, when the session is running. The
    /// snapshot publisher reads it without consuming the GDI painter's
    /// ripple cursor (each side keeps its own sequence).
    pub fn beat_atoms(&self) -> Option<&std::sync::Arc<crate::beat::BeatAtoms>> {
        self.beat.as_ref().map(|beat| beat.atoms())
    }

    /// Start loopback beat capture for this fullscreen session unless motion
    /// is reduced (plan invariant). Idempotent: a second open keeps the
    /// running detector.
    pub fn start_beat(&mut self, reduced: bool) {
        if reduced || self.beat.is_some() {
            return;
        }
        self.beat = Some(crate::beat::BeatDetector::start());
    }
}

impl Drop for Fullscreen {
    fn drop(&mut self) {
        self.drop_cached_gdi();
        unsafe {
            SelectObject(self.dc, GetStockObject(BLACK_PEN));
            for pen in &self.pens {
                DeleteObject(*pen);
            }
            for slot in &self.fonts {
                if !slot.handle.is_null() {
                    DeleteObject(slot.handle);
                }
            }
            DeleteObject(self.bg);
            DeleteObject(self.mist_bg);
            if !self.bitmap.is_null() {
                SelectObject(self.dc, self.prev);
                DeleteObject(self.bitmap);
            }
            DeleteDC(self.dc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(lines: &str) -> Lyrics {
        Lyrics::parse_lrc(lines).expect("timed lyrics")
    }

    /// The acceptance for the cache: the plane is built on the first frame of
    /// a document and then reused, and a new document identity rebuilds it.
    #[test]
    fn the_plane_is_rebuilt_only_when_the_document_identity_changes() {
        let mut cache = TrackCache::default();
        let a = doc("[00:01.00]one two\n[00:03.00]three\n");
        let mut measure = |t: &str| t.chars().count() as f32 * 90.0;
        cache.ensure(7, RenderMode::Forced, &a, (1920, 1080), &mut measure);
        assert_eq!(cache.builds, 1);
        // LineSync synthesizes words by default: "one", "two", "three".
        assert_eq!(cache.track.len(), 3);
        assert!(!cache.track.is_word_timed());
        assert!(cache.track.is_synthesized());
        cache.ensure(7, RenderMode::Forced, &a, (1920, 1080), &mut measure);
        assert_eq!(cache.builds, 1, "the same key must hit the cache");
        // Widths are surface-dependent: the same document on a new size is a
        // new plane.
        cache.ensure(7, RenderMode::Forced, &a, (3840, 2160), &mut measure);
        assert_eq!(cache.builds, 2, "a resize rebuilds the plane");
        // The timing mode is part of the identity: line timing is other units.
        cache.ensure(7, RenderMode::Line, &a, (1920, 1080), &mut measure);
        assert_eq!(cache.builds, 3, "a timing change rebuilds the plane");
        assert_eq!(cache.track.len(), 2, "one unit per line");
        assert!(cache.track.is_line_units());
        let b = doc("[00:05.00]other\n");
        cache.ensure(8, RenderMode::Line, &b, (1920, 1080), &mut measure);
        assert_eq!(cache.builds, 4, "a new key is a new document");
        assert_eq!(cache.track.len(), 1);
    }

    #[test]
    fn synthesized_trace_text_is_the_unit_word_not_the_parent_line() {
        let mut cache = TrackCache::default();
        let l = doc("[00:01.00]we let the evening say the rest\n");
        let mut measure = |t: &str| t.chars().count() as f32 * 90.0;
        cache.ensure(42, RenderMode::Forced, &l, (1920, 1080), &mut measure);
        assert!(!cache.track.is_word_timed());
        assert!(cache.track.is_synthesized());
        let sel = cache.track.active(1_000).unwrap().index;
        assert_eq!(sel, 0);
        assert_eq!(cache.track.text(sel, &l), "we");
        assert_ne!(cache.track.text(sel, &l), l.lines[0].text);
        assert_eq!(cache.track.text(3, &l), "evening");
    }

    /// The timing pill follows the plane: it is absent for word-timed and
    /// reading documents, and greyed - but still laid out - when synthesis is
    /// unavailable.
    #[test]
    fn the_timing_pill_is_enabled_only_when_it_can_switch() {
        assert!(timing_pill_enabled(RenderMode::Line, true));
        assert!(timing_pill_enabled(RenderMode::Forced, true));
        assert!(!timing_pill_enabled(RenderMode::Line, false));
        assert!(!timing_pill_enabled(RenderMode::Forced, false));
        assert!(!timing_pill_enabled(RenderMode::Word, true));
        assert!(!timing_pill_enabled(RenderMode::Reading, true));
    }

    /// The approximate marker is placed from the drawn run, never inside it:
    /// its origin is always past the text's right edge.
    #[test]
    fn the_status_marker_sits_outside_the_measured_text() {
        for (half, px) in [(0.0, 10.0), (120.0, 48.0), (360.0, 190.0)] {
            assert!(status_origin(640.0, half, px) > 640.0 + half);
        }
    }

    /// A plain document handed straight to the painter is paced into a reading
    /// copy on the cache miss instead of being refused. The app's own copy is
    /// already paced, so it builds the same line plane.
    #[test]
    fn a_plain_document_builds_the_reading_line_plane() {
        let plain = Lyrics::plain("one\ntwo\nthree");
        let mut measure = |t: &str| t.chars().count() as f32 * 90.0;
        let mut cache = TrackCache::default();
        cache.ensure(1, RenderMode::Reading, &plain, (1920, 1080), &mut measure);
        assert_eq!(cache.builds, 1);
        assert_eq!(cache.track.len(), 3, "one unit per line");
        assert!(cache.track.is_line_units());

        let view = crate::timing::reading_copy(&plain, 9_000);
        let mut app_copy = TrackCache::default();
        app_copy.ensure(1, RenderMode::Reading, &view, (1920, 1080), &mut measure);
        assert_eq!(app_copy.track.len(), 3);
        assert!(app_copy.track.is_line_units());
    }

    #[test]
    fn frame_percentiles_are_linear_interpolated() {
        let mut samples = [0.0f32; FRAME_SAMPLES];
        for (i, v) in samples.iter_mut().enumerate() {
            *v = i as f32;
        }
        assert!((percentile(&samples, 0.50) - 59.5).abs() < 1e-3);
        assert!((percentile(&samples, 0.99) - 117.81).abs() < 1e-3);
        assert_eq!(percentile(&samples, 1.0), 119.0);
    }

    /// The in-flight predicate: camera travel and the pre-roll / fade-out
    /// cross-fades keep the 16 ms timer; a fully settled Active frame does not.
    #[test]
    fn in_flight_covers_travel_and_the_phase_cross_fades() {
        let settled = motion::Camera {
            x: 0.0,
            y: 0.0,
            settled: 1.0,
        };
        let moving = motion::Camera {
            x: 0.0,
            y: 0.0,
            settled: 0.5,
        };
        let active = motion::MotionPhase::Active {
            index: 1,
            alpha: 1.0,
        };
        assert!(!in_flight(active, settled));
        assert!(in_flight(active, moving), "camera travel is motion");
        assert!(in_flight(
            motion::MotionPhase::PreRoll {
                index: 2,
                alpha: 0.5
            },
            settled
        ));
        assert!(in_flight(
            motion::MotionPhase::FadingOut {
                index: 1,
                alpha: 0.5
            },
            settled
        ));
        assert!(!in_flight(motion::MotionPhase::Idle, settled));
    }

    /// Line mode never draws the word trail; the word planes keep it.
    #[test]
    fn line_mode_never_trails() {
        let active = motion::MotionPhase::Active {
            index: 3,
            alpha: 1.0,
        };
        assert!(trail_visible(RenderMode::Word, active, 0.2, false));
        assert!(trail_visible(RenderMode::Forced, active, 0.2, false));
        assert!(
            !trail_visible(RenderMode::Line, active, 0.2, false),
            "the teleprompter has no camera move to trace"
        );
        // The other gates still apply on the word planes.
        assert!(!trail_visible(RenderMode::Word, active, 1.0, false));
        assert!(!trail_visible(RenderMode::Word, active, 0.2, true));
        assert!(!trail_visible(
            RenderMode::Word,
            motion::MotionPhase::Active {
                index: 0,
                alpha: 1.0
            },
            0.2,
            false
        ));
    }

    /// Half the font size per character: a stand-in for GDI text extents.
    fn half_px(text: &str, px: i32) -> i32 {
        text.chars().count() as i32 * px / 2
    }

    #[test]
    fn a_short_word_takes_the_largest_rung() {
        let mut m = |t: &str, px: i32| half_px(t, px);
        assert_eq!(fit_font_size("go", 1_000, 1080, &mut m), 190);
        // Nothing to measure is never a reason to shrink.
        assert_eq!(fit_font_size("", 1_000, 1080, &mut m), 190);
    }

    /// The measured-width seam: the width the plane uses is the extent at the
    /// same rung the ladder picks for the draw.
    #[test]
    fn drawn_width_uses_the_ladder_size() {
        let mut m = |t: &str, px: i32| half_px(t, px);
        assert_eq!(drawn_width("go", 1_000, 1080, &mut m), 190.0);
        let px = fit_font_size("abcdefghij", 900, 1080, &mut m);
        assert_eq!(
            drawn_width("abcdefghij", 900, 1080, &mut m),
            (10 * px / 2) as f32
        );
    }

    #[test]
    fn an_oversized_word_steps_down_one_rung_at_a_time() {
        // 10 chars: 950 px at 190, 890 at the next rung, 178.
        let mut m = |t: &str, px: i32| half_px(t, px);
        assert_eq!(fit_font_size("abcdefghij", 900, 1080, &mut m), 178);
    }

    #[test]
    fn a_word_too_wide_at_the_floor_returns_the_floor_without_compressing() {
        // UNFORGETTABLE: 13 chars, 312 px at 48 > 300. The floor is returned
        // and the draw path uses it unchanged: no horizontal-only squeeze.
        let mut m = |t: &str, px: i32| half_px(t, px);
        assert_eq!(fit_font_size("UNFORGETTABLE", 300, 1080, &mut m), 48);
        assert_eq!(ladder_size(1080, 99), 48, "the ladder ends at the floor");
    }

    #[test]
    fn the_ladder_scales_with_screen_height_and_clamps_the_floor() {
        // The floor: 48 px at 1080p, scaled up and down...
        assert_eq!(font_floor(1080), 48);
        assert_eq!(font_floor(1440), 64);
        assert_eq!(font_floor(768), 34);
        // ...but never below 24 px.
        assert_eq!(font_floor(400), 24);
        // The rungs scale too: the top and one step down.
        assert_eq!(ladder_size(1080, 0), 190);
        assert_eq!(ladder_size(1080, 1), 178);
        assert_eq!(ladder_size(1440, 0), 253);
        assert_eq!(ladder_size(1440, 1), 237);
        assert_eq!(ladder_size(768, 0), 135);
        // The step scales too (12 * 768/1080 rounds to 9), so the second rung
        // is top - step = 126, not the rounded 178 * scale = 127.
        assert_eq!(ladder_size(768, 1), 126);
    }

    #[test]
    fn a_short_line_does_not_wrap() {
        let mut m = |t: &str, px: i32| half_px(t, px);
        assert_eq!(wrap_two_lines("hello", 1_000, 48, &mut m), None);
    }

    #[test]
    fn a_long_line_wraps_balanced() {
        let text = "one two three four five six seven eight nine ten";
        let (max, px) = (1_000, 48);
        let mut m = |t: &str, px: i32| half_px(t, px);
        let (a, b) = wrap_two_lines(text, max, px, &mut m).expect("two lines");
        assert_eq!(format!("{a} {b}"), text, "no word is lost");
        assert!(m(&a, px) <= max && m(&b, px) <= max, "both lines fit");
        // Balanced: no other boundary gives a narrower wider line.
        let widest = m(&a, px).max(m(&b, px));
        let words: Vec<&str> = text.split_whitespace().collect();
        for split in 1..words.len() {
            let l = words[..split].join(" ");
            let r = words[split..].join(" ");
            assert!(m(&l, px).max(m(&r, px)) >= widest);
        }
    }

    #[test]
    fn a_single_long_word_is_never_split() {
        // The documented edge: it clips the margin instead of breaking.
        let mut m = |t: &str, px: i32| half_px(t, px);
        assert_eq!(wrap_two_lines("UNFORGETTABLE", 10, 48, &mut m), None);
    }

    #[test]
    fn a_line_exactly_at_the_boundary_fits() {
        // "abc de" is 6 chars: 144 px at 48.
        let mut m = |t: &str, px: i32| half_px(t, px);
        assert_eq!(wrap_two_lines("abc de", 144, 48, &mut m), None);
        assert!(wrap_two_lines("abc de", 143, 48, &mut m).is_some());
    }

    #[test]
    fn the_visible_window_is_painted_faintest_first() {
        let items = [(3, 0.05), (4, 0.71), (5, 1.0), (6, 0.10)];
        assert_eq!(
            &draw_order(&items)[..items.len()],
            &[(3, 0.05), (6, 0.10), (4, 0.71), (5, 1.0)]
        );
        // Stable on ties: equal alphas keep their index order.
        let ties = [(1, 0.5), (2, 0.5)];
        assert_eq!(&draw_order(&ties)[..ties.len()], &[(1, 0.5), (2, 0.5)]);
    }

    /// The trail is the camera's own path: it starts on the previous unit,
    /// ends on the current one and bows sideways instead of cutting a ruler.
    #[test]
    fn the_trail_runs_from_the_previous_point_to_the_current_one() {
        let points = trail_points((100.0, 50.0), (400.0, 50.0));
        assert_eq!(points[0], (100.0, 50.0));
        assert_eq!(points[TRAIL_STEPS], (400.0, 50.0));
        // A pure function: the same move always gives the same stroke.
        assert_eq!(points, trail_points((100.0, 50.0), (400.0, 50.0)));
        // The horizontal move stays monotonic in x...
        for pair in points.windows(2) {
            assert!(pair[1].0 >= pair[0].0);
        }
        // ...while the sampled midpoint bows off the straight line, by half
        // the bow at t = 0.5 (the quadratic weights sum to 1).
        let mid = points[TRAIL_STEPS / 2];
        assert!((mid.0 - 250.0).abs() < 1.0, "midpoint x: {mid:?}");
        assert!(mid.1 > 50.0 + 30.0, "expected a sideways bow, got {mid:?}");
        // A zero-length move still yields a finite curve (len is floored).
        let still = trail_points((10.0, 10.0), (10.0, 10.0));
        assert!(still.iter().all(|p| p.0.is_finite() && p.1.is_finite()));
    }

    /// The alpha buckets are the 2.1 pens: brightest at the head, fading into
    /// the tail, and never brighter again along the stroke.
    #[test]
    fn the_trail_fades_from_the_head_to_the_tail() {
        for k in 2..=TRAIL_STEPS {
            assert!(
                trail_pen(k) <= trail_pen(k - 1),
                "pen went backwards at {k}"
            );
        }
        assert_eq!(trail_pen(TRAIL_STEPS), 0, "the head is the brightest pen");
        // 18 samples never reach t = 0, so the very last pen is unused: the
        // first segment already sits at pen 4, exactly as the GDI loop did.
        assert_eq!(trail_pen(1), 4);
        assert!((trail_pen_alpha(0) - 0.6).abs() < 1e-6);
        assert!(trail_pen_alpha(0) > trail_pen_alpha(TRAIL_PENS - 1));
        assert!(trail_pen_alpha(TRAIL_PENS - 1) > 0.0);
    }
}
