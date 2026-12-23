//! The Windows shell: window(s), reveal behaviour, animation clock, stats.
//!
//! Usage:
//!   island.exe                          hover the top-centre edge to reveal
//!   island.exe --selftest               reveal, expand, hold, collapse, hide
//!   island.exe --selftest --hold 3000   longer hold, to look at it
//!   island.exe --selftest --idle 3000   also measure CPU while parked
//!   island.exe --selftest --live        the same run against the real player
//!   island.exe --print-track            what Windows says is playing, then exit
//!   island.exe --print-track --follow 10   sample it for ten seconds
//!   island.exe --sessions               every media session Windows knows about
//!   island.exe --version                which commit this executable was built from
//!   island.exe --build-id               the same identifier as one bare token
//!   island.exe --diagnostics            build identity + environment + sessions
//!   island.exe --lyrics-file x.lrc --fullscreen-preview   open the motion view at once
//!
//! Why two windows: the island must be *hidden* by default but must still know
//! when the pointer approaches, and a hidden window receives no mouse input.
//! Polling `GetCursorPos` on a timer would break the 0 %-idle requirement, so a
//! 6 px, alpha-1/255 sensor strip sits at the top centre and generates real
//! `WM_MOUSEMOVE` events for free. It is invisible but hit-testable, and at
//! 120x3 px the clicks it can swallow are negligible.

mod art;
mod autostart;
mod beat;
mod build_info;
mod controls;
mod d3d;
mod fullscreen;
mod hud;
mod json;
mod lyrics;
mod mist;
mod net;
mod palette;
mod record;
mod render;
mod settings;
mod smtc;
mod text;
mod themes;
mod timing;
mod tray;
mod waves;

use record::{Command, MonoClock, Observation, Reading, RealClock, Recorder};

use island_core::anim::{Animated, Spring};
use island_core::layout;
use island_core::playback::{Decision, DemoSource, PlaybackSource, PositionClock, Snapshot};
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use std::boxed::Box;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, FILETIME, HANDLE, HINSTANCE, HWND, LPARAM,
    LRESULT, POINT, SIZE, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteObject, GetDC, InvalidateRect, ReleaseDC,
    SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION,
    DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, RGBQUAD,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::Threading::{CreateMutexW, GetCurrentProcess, GetProcessTimes};
use windows_sys::Win32::UI::HiDpi::{
    GetDpiForWindow, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, ReleaseCapture, SetCapture, SetFocus, UnregisterHotKey, MOD_ALT, MOD_CONTROL,
    VK_ESCAPE, VK_H, VK_M, VK_OEM_4, VK_OEM_6, VK_SPACE, VK_T,
};
use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, KillTimer, LoadCursorW,
    PostQuitMessage, RegisterClassW, SetCursor, SetForegroundWindow, SetLayeredWindowAttributes,
    SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, UpdateLayeredWindow,
    CREATESTRUCTW, GWLP_USERDATA, HTCLIENT, HTTRANSPARENT, HWND_TOPMOST, IDC_ARROW, LWA_ALPHA, MSG,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOW, SW_SHOWNOACTIVATE, ULW_ALPHA, WM_DESTROY,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ERASEBKGND, WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCCREATE, WM_NCHITTEST, WM_SETCURSOR, WM_TIMER, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

/// Transparent gutter reserved for the halo, in device pixels.
const MARGIN: i32 = 16;
/// Each timer is one-shot: killed on entry, re-armed only while something moves.
const TIMER_ANIM: usize = 1;
const TIMER_HOLD: usize = 2;
const TIMER_IDLE: usize = 3;
/// Hover watch: the only thing that polls, and only while the pointer is near.
const TIMER_WATCH: usize = 4;
const TIMER_POLL: usize = 5;
/// How often to ask Windows what is playing, while the island is on screen.
const POLL_MS: u32 = 500;
/// The same poll, faster, while something is actually playing or right after a
/// session/track/state change: a paused-to-playing switch should be noticed in
/// a fraction of a second, not up to half of one. Parked (hidden) the island
/// has no poll timer at all, so this never costs idle CPU.
const PLAYING_POLL_MS: u32 = 250;
/// One follow-up poll after a transition, to let a browser finish publishing
/// its new timeline. Still only while visible.
const SETTLE_POLL_MS: u32 = 150;
/// The lyric worker's wake-up message: a reply is waiting in the channel, so
/// drain it now instead of waiting for the next poll tick.
pub(crate) const WM_APP_LYRICS: u32 = 0x8000 + 2;
/// The fullscreen animation tick: one 15.625 ms system tick (~64 Hz). A 16 ms
/// request rounds up to two ticks (~32 Hz delivery), which no paint speed can
/// fix; 15 ms lands on the first tick.
const FRAME_MS: u32 = 15;
/// While the island is on screen and playing, keep presenting. Nothing is
/// animating once the card settles, so without this the picture is a still
/// image: the bar, the karaoke fill and the level meter all froze. 10 Hz is
/// smooth for motion this slow (the scrubber crosses ~2 px a second) and costs
/// a fraction of the 60 Hz animation loop.
const PRESENT_MS: u32 = 100;
/// The same tick, faster, while the lyric band is on screen. A lyric line
/// changes on a timestamp, so a 100 ms tick can put it up to 100 ms late — and
/// "the lyrics are a little behind" is exactly what that looks like. At 20 Hz
/// the worst case is 50 ms, and the repaint itself is a cached-chrome blit.
const PRESENT_LYRICS_MS: u32 = 50;
/// How often pointer messages may re-arm the hover watch. A continuously
/// moving pointer still gets its grace period extended this often.
const WATCH_TOUCH_MS: u32 = 1_000;
/// How often the watch tick re-reads the real cursor position while near.
const WATCH_MS: u32 = 150;

/// Reveal sensor. Deliberately small: this strip swallows clicks, so it earns
/// its size. 3 px at the very top edge is far less likely to be a deliberate
/// click target than 6 px was. See ADR-0002.
const SENSOR_W: i32 = 120;
const SENSOR_H: i32 = 3;

/// Global hotkey: an entry point that does not depend on the sensor at all.
const HOTKEY_ID: i32 = 0xB1D;
/// Esc while the fullscreen surface is open. Registered for exactly that
/// lifetime: the island never takes focus by design, so a focus-based key
/// handler alone could not be trusted to see it.
const FULLSCREEN_HOTKEY_ID: i32 = 0xB1E;
/// When the hotkey reveals the island, the pointer is elsewhere — hold it long
/// enough to be seen and used before the hover watcher takes over.
const HOTKEY_REVEAL_MS: u32 = 3_000;
/// Wait before hiding once the pointer leaves (collapsed / expanded).
const GRACE_COLLAPSED_MS: u32 = 320;
const GRACE_EXPANDED_MS: u32 = 2_200;
/// Show the island briefly at launch so it is discoverable at all.
const STARTUP_MS: u32 = 1_600;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Named-mutex guard so a second instance cannot silently steal the global
/// hotkey and park a duplicate island on top of the first.
///
/// Windows already refuses the duplicate `RegisterHotKey`, but it does so with a
/// warning buried in a console the user may never see, and the second window
/// still appears. Failing fast at startup is the honest behaviour.
struct SingleInstance(HANDLE);

impl SingleInstance {
    fn acquire(name: &str) -> Option<Self> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let handle = CreateMutexW(ptr::null_mut(), 1, wide.as_ptr());
            if handle.is_null() {
                // Cannot tell whether we are the only instance; do not block startup.
                return Some(Self(ptr::null_mut()));
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return None;
            }
            Some(Self(handle))
        }
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        unsafe {
            if !self.0.is_null() {
                CloseHandle(self.0);
            }
        }
    }
}

/// Which transport glyph is under a shape-local point, if any.
///
/// Kept pure so the click map can be tested without a window: a mis-sized
/// button is otherwise only discoverable by clicking the real thing.
fn transport_hit(expand: f32, playing: bool, sx: f32, sy: f32) -> Option<layout::Icon> {
    if expand <= 0.55 {
        return None;
    }
    layout::transport_buttons(expand, playing)
        .into_iter()
        // 24 px glyphs are still a modest target; allow a few px of slop.
        // Neighbours are 34 px apart, so 5 px of slop meets exactly and never
        // overlaps.
        .find(|b| b.rect.inset(-5.0).contains(sx, sy))
        .map(|b| b.icon)
}

/// Is this click on the expanded card a request for the fullscreen view?
///
/// The lyric band is the affordance: it is the content that fullscreen exists
/// to show, and the widget has no keyboard focus to bind Enter to. Clicks
/// elsewhere on the card keep toggling the expansion.
fn fullscreen_hit(open: bool, expand: f32, has_lyrics: bool, sx: f32, sy: f32) -> bool {
    if !open || expand <= 0.9 || !has_lyrics {
        return false;
    }
    let (w, h) = layout::window_size(expand);
    layout::lyric_region(w, h).contains(sx, sy)
}

/// Where a point on the scrub track lands in the track, in milliseconds.
/// Pure, so the mapping is testable without a window or a media session.
fn scrub_target_ms(track: island_core::Rect, sx: f32, duration_ms: f64) -> Option<f64> {
    if track.w <= 0.0 || duration_ms <= 0.0 {
        return None;
    }
    let fraction = ((sx - track.x) / track.w).clamp(0.0, 1.0) as f64;
    Some(fraction * duration_ms)
}

/// Options resolved from the command line, kept in one struct so `App::new`
/// stays readable and under the argument-count lint.
#[derive(Clone, Debug)]
struct Options {
    selftest: bool,
    demo: bool,
    hold: Duration,
    idle_ms: Option<u32>,
    /// `--probe N`: drive frames for N ms, seeking once, and report what the
    /// pixels do. It measures the shipped paint path rather than a mock.
    probe_ms: Option<u32>,
    /// Lyrics read from a file instead of the network, for offline use and for
    /// checking the open card without waiting on LRCLIB.
    sidecar: Option<island_core::lrc::Lyrics>,
    /// Milliseconds added to the playback position before it picks a lyric line.
    lyric_offset: f64,
    /// Which script the lyrics should be in when the source offers both.
    script: lyrics::Script,
}

/// How often a settled card is redrawn.
///
/// Faster while the lyric band is up: a line change is an event at a timestamp
/// rather than a smooth motion, so the tick *is* the quantisation error on it.
/// A 100 ms tick put every line change up to 100 ms late, which is what "the
/// lyrics are a little behind" looks like when nothing else is wrong.
fn present_interval(expand: f32) -> u32 {
    if expand > 0.9 {
        PRESENT_LYRICS_MS
    } else {
        PRESENT_MS
    }
}

/// Which one-shot timer a frame arms, in ms, or `None` when nothing is left to
/// draw. Kept out of `frame()` so every cadence rule is testable without a
/// window.
///
/// Fullscreen is a motion surface: while it presents it stays at 60 Hz even
/// when the camera has settled, because the word reveal and the trail are
/// continuous. Reduced motion cuts the camera travel, so the only motion left
/// is the 340 ms word cross-fade (`in_flight`): pay for 60 Hz during it, then
/// fall back to the band's tick. The band itself is unchanged.
fn tick_ms(
    fullscreen: bool,
    presenting: bool,
    in_flight: bool,
    moving: bool,
    reduced: bool,
    expand: f32,
) -> Option<u32> {
    if moving {
        return Some(FRAME_MS);
    }
    if !presenting {
        return None;
    }
    if !fullscreen {
        return Some(present_interval(expand));
    }
    if reduced && !in_flight {
        Some(PRESENT_LYRICS_MS)
    } else {
        Some(FRAME_MS)
    }
}

/// Whether an open should try the D3D11 presenter: never under reduced motion
/// (the solid backdrop is the whole frame), never after a failure, and never
/// when the runtime escape hatch is set.
fn want_d3d(reduced: bool, failed: bool, force_gdi: bool) -> bool {
    !reduced && !failed && !force_gdi
}

/// `ISLAND_FORCE_GDI=1` forces the GDI painter, for the fallback smoke and for
/// debugging a D3D regression without a code change.
fn force_gdi() -> bool {
    std::env::var_os("ISLAND_FORCE_GDI").is_some()
}

/// Stand-in for a real spectrum analyser: three bars drifting at different
/// rates while playing, flat when not. Honest about what it is — the artwork
/// slot and the lyric line are the things worth attention.
fn meter_levels(playing: bool, t: f32) -> [f32; 3] {
    if !playing {
        return [0.12; 3];
    }
    [
        0.50 + 0.38 * (t * 2.1).sin(),
        0.58 + 0.40 * (t * 3.3 + 1.1).sin(),
        0.46 + 0.32 * (t * 1.7 + 2.4).sin(),
    ]
    .map(|v| v.clamp(0.08, 1.0))
}

/// SMTC by default; a fixed track for `--selftest` and `--demo`.
fn make_source(demo: bool) -> Box<dyn PlaybackSource> {
    if demo {
        Box::new(DemoSource::new())
    } else {
        Box::new(smtc::SmtcSource::new())
    }
}

/// Identity of a lyric question. Title and artist alone are not enough: the
/// same song has a 193 s single and a 220 s album cut with different timings,
/// and a reply for one must not be shown for the other.
fn lyrics_tag(t: &island_core::playback::Track) -> String {
    format!(
        "{}|{}|{}|{}",
        t.title,
        t.artist,
        t.album,
        (t.duration_ms.max(0.0) / 1000.0).round() as i64
    )
}

/// Which line the island shows at a given moment.
struct LyricLine {
    index: usize,
    next: Option<usize>,
    /// How far through this line playback is, `0.0..=1.0` — the karaoke sweep.
    fill: f32,
}

/// Timed lyrics only: a plain-text document carries no positions, so every
/// line would sit at zero and the band would pin on the last one.
fn lyric_at(lyrics: &island_core::lrc::Lyrics, at_ms: u64) -> Option<LyricLine> {
    if !lyrics.is_synced() {
        return None;
    }
    let index = lyrics.index_at(at_ms)?;
    Some(LyricLine {
        index,
        next: lyrics.next_index(index),
        // Word timings sweep to the sung word; line-only documents fall back to
        // the estimate across the line, so the band is never a still colour.
        fill: lyrics.fill(index, at_ms),
    })
}

/// The M3 `[trace] lyric` gate, shared by the band and the fullscreen surface:
/// one line per selection change, then a 250 ms heartbeat while it stays put.
#[derive(Default)]
pub(crate) struct LyricTrace {
    last: Option<(usize, usize)>,
    last_ms: u64,
}

impl LyricTrace {
    /// Whether this reading should be traced, remembering it when it is.
    pub(crate) fn due(&mut self, sel: usize, drawn: usize, t: u64) -> bool {
        if self.last != Some((sel, drawn)) || t.saturating_sub(self.last_ms) >= 250 {
            self.last = Some((sel, drawn));
            self.last_ms = t;
            true
        } else {
            false
        }
    }

    pub(crate) fn reset(&mut self) {
        self.last = None;
    }
}

/// The `sel`, `drawn` and `fill` a phase reports, shared by the band, the GDI
/// fullscreen painter and the D3D render thread.
///
/// `sel` is the state machine's selected unit and `drawn` the unit whose text
/// is laid out. They agree while a unit is active or fading; during pre-roll
/// the upcoming unit is drawn while the selection is still the previous one,
/// and while idle nothing is drawn (`drawn = 0`).
pub(crate) fn lyric_trace_fields(
    phase: island_core::motion::MotionPhase,
    line: Option<usize>,
    lyrics: Option<&island_core::lrc::Lyrics>,
    at_ms: u64,
) -> (usize, usize, f32) {
    use island_core::motion::MotionPhase;
    match phase {
        MotionPhase::Idle => (0, 0, 0.0),
        MotionPhase::PreRoll { index, alpha } => (index.saturating_sub(1), index, alpha),
        MotionPhase::Active { index, .. } => {
            // The karaoke sweep is the interesting number while active; the
            // phase alpha is always 1.
            let fill = lyrics.zip(line).map_or(1.0, |(l, i)| l.fill(i, at_ms));
            (index, index, fill)
        }
        MotionPhase::FadingOut { index, alpha } => (index, index, alpha),
    }
}

/// Whether a timing toggle is offered for this document: only line-timed
/// (or estimated) lyrics can switch planes, and only when forced-word
/// synthesis is available at all.
fn timing_toggle_available(
    quality: Option<island_core::lrc::TimingQuality>,
    synth_available: bool,
) -> bool {
    quality.is_some_and(|q| timing::TimingMode::toggle_available(q, synth_available))
}

/// One `[trace] lyric` line, the M3 format byte for byte plus the additive
/// `mode` field. `scroll`, when the line plane has one, is appended as another
/// additive field - the base format string is untouched.
#[allow(clippy::too_many_arguments)]
pub(crate) fn lyric_trace_line(
    t: u64,
    position_ms: f64,
    at_ms: u64,
    sel: usize,
    drawn: usize,
    fill: f32,
    next: Option<usize>,
    text: &str,
    lyric_offset: f64,
    track_offset: f64,
    mode: &str,
    scroll: Option<f32>,
) -> String {
    let mut out = format!(
        "lyric t={t} raw={position_ms:.0} g={lyric_offset:.0} r={track_offset:.0} eff={at_ms} sel={sel} drawn={drawn} fill={fill:.3} next={} text={} mode={mode}",
        next.map_or_else(|| "-".to_string(), |i| i.to_string()),
        trace_text(text),
    );
    if let Some(scroll) = scroll {
        use std::fmt::Write;
        let _ = write!(out, " scroll={scroll:.2}");
    }
    out
}

/// Quote a lyric for the trace without touching its script.
///
/// `{:?}` is unambiguous but escapes grapheme-extended characters, so a
/// Malayalam vowel sign would print as `\u{d42}` instead of itself - the trace
/// would no longer show what was drawn. Only quotes, backslashes and control
/// characters are escaped here; every other character is kept verbatim.
fn trace_text(text: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Placeholder lyric pair until the Spotify + LRCLIB pipeline exists.
struct LyricDemo {
    text: String,
    next: String,
    fill: f32,
}

/// The demo band lyric as a timed document, so `--demo --fullscreen-preview`
/// has the same words to animate that the band shows. Two lines alternate
/// every six seconds (the band's fill loop) across the demo track's length.
/// Test-only infrastructure: live playback still uses `lyrics` below.
fn demo_lyrics() -> island_core::lrc::Lyrics {
    const LINES: [&str; 2] = [
        "and the needle drops on a quiet room",
        "we let the evening say the rest",
    ];
    let mut lrc = String::new();
    for i in 0..36usize {
        let at = i * 6;
        lrc.push_str(&format!(
            "[{:02}:{:02}.00]{}\n",
            at / 60,
            at % 60,
            LINES[i % 2]
        ));
    }
    island_core::lrc::Lyrics::parse_lrc(&lrc).expect("demo lyric is valid LRC")
}

/// Everything needed to draw one frame, decoupled from `App` so the complete
/// composition can be exercised headlessly in tests.
struct Scene<'a> {
    expand: f32,
    shown: f32,
    title: &'a str,
    artist: &'a str,
    progress: f32,
    position_ms: f64,
    duration_ms: f64,
    meter: [f32; 3],
    playing: bool,
    lyric: Option<layout::LyricView<'a>>,
}

/// Draw one complete frame: shapes first, then text on top.
///
/// `surface` carries the device size, the halo gutter and the DPI scale; the
/// layout is always evaluated in logical pixels, so everything the text pass
/// receives is multiplied here rather than in `island-core`.
fn compose_frame(
    buf: &mut [u32],
    surface: render::Surface,
    scene: &Scene<'_>,
    raster: &mut text::TextRaster,
    renderer: &mut render::Renderer,
    cover: Option<&island_core::Artwork>,
    theme: &island_core::theme::Theme,
) {
    let state = layout::State {
        expand: scene.expand,
        title: scene.title,
        artist: scene.artist,
        has_art: true,
        playing: scene.playing,
        progress: scene.progress,
        position_ms: scene.position_ms,
        duration_ms: scene.duration_ms,
        meter: scene.meter,
        lyric: scene.lyric,
    };
    // One draw list drives everything: shapes here, text just after. The layout
    // owns positions and colours so the two passes cannot disagree.
    let draws = layout::build(&state, theme);

    let show = scene.shown.clamp(0.0, 1.0);
    let lift = (1.0 - show) * 7.0;
    // `renderer.draw` clears the surface itself. It used to be cleared here as
    // well, which meant a 792 x 200 memset twice per frame for no reason.
    renderer.draw(
        buf,
        surface,
        &draws,
        render::Reveal { lift, alpha: show },
        cover,
    );

    let (m, s) = (surface.margin, surface.scale);
    let items: Vec<text::Item<'_>> = draws
        .iter()
        .filter_map(|d| match d {
            layout::Draw::Text {
                rect,
                px,
                weight,
                color,
                align,
                text,
                fill,
            } => Some(text::Item {
                text: text.as_str(),
                x: rect.x * s + m,
                y: rect.y * s + m - lift * s,
                w: rect.w * s,
                px: *px,
                weight: *weight,
                color: *color,
                accent: theme.accent,
                center: matches!(align, layout::Align::Center),
                right: matches!(align, layout::Align::Right),
                fill: *fill,
                opacity: show,
            }),
            _ => None,
        })
        .collect();
    text::draw_items(raster, buf, surface.w, surface.h, &items, s);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Selftest only: growing open.
    Expand,
    Hold,
    Collapse,
    Hide,
    IdleProbe,
}

struct App {
    mem_dc: HDC,
    bitmap: HBITMAP,
    prev_obj: HGDIOBJ,
    bits: *mut u32,
    canvas: (i32, i32),
    origin: (i32, i32),

    hwnd_island: HWND,
    hwnd_sensor: HWND,
    sensor_rect: (i32, i32, i32, i32),
    /// The fullscreen motion window, hidden until the lyric band is clicked.
    /// It is a separate window so the band's layered paint path stays intact.
    hwnd_full: HWND,
    fullscreen: bool,
    full: fullscreen::Fullscreen,
    /// When fullscreen opened, so the first GDI frame can report how long the
    /// window took to paint. Taken (set to `None`) by that first paint.
    full_opened_at: Option<Instant>,
    /// The reduced-motion preference, read when fullscreen opens.
    full_reduced: bool,
    /// The D3D11 background presenter, when it is running. `None` under
    /// reduced motion, when GDI is forced, or after a D3D failure: in every
    /// one of those cases `Fullscreen::paint` is the renderer.
    d3d: Option<d3d::Session>,
    /// Snapshot handoff to the render thread. The UI thread is its only
    /// writer; the render thread only reads, and neither ever blocks.
    d3d_snap: std::sync::Arc<d3d::SnapshotCell>,
    /// The lyric document and title for the render thread, replaced only when
    /// they change. Separate from the seqlock because a `Lyrics` is not Copy.
    d3d_doc: std::sync::Arc<d3d::DocumentCell>,
    /// The current track's decoded cover, shared with the render thread. The
    /// generation counter makes a re-upload happen once per track, not per
    /// frame, and the lock never blocks the UI thread behind a paint.
    d3d_art: std::sync::Arc<d3d::ArtCell>,
    /// Serial of the document last stored, and the identity it was stored for.
    /// The serial travels in the snapshot; the identity is how a change is
    /// noticed without cloning the document on every poll.
    d3d_doc_gen: u64,
    d3d_doc_key: Option<(u64, bool, String, u8)>,
    /// `self.lyrics` changed since the last publish.
    d3d_doc_dirty: bool,
    /// D3D failed in this fullscreen session: GDI finishes it, and the next
    /// open retries once, so a transient failure is not permanent.
    d3d_failed: bool,
    /// Onset cursor for the snapshot. The GDI painter keeps its own, so the
    /// two never consume each other's onsets.
    d3d_beat_seq: u32,
    /// Gradient stops for the liquid backdrop (`0xRRGGBB`), from the active
    /// named theme. Republished whenever the theme changes.
    d3d_palette: [u32; 4],

    expand: Animated,
    shown: Animated,
    /// Expanded by click — pinned open, does not hide on pointer leave.
    open: bool,

    /// Where playback facts come from: SMTC by default, a fixed demo for
    /// `--selftest` so measurements do not depend on Spotify being open.
    source: AppSource,
    playback_log: PlaybackLog,
    snap: Snapshot,
    /// Where in the track we are, advanced on the wall clock between readings.
    /// The snapshot alone cannot answer this: a browser publishes its timeline
    /// only on user actions, so the bar and the lyrics froze between them.
    clock: PositionClock,
    /// Only set in demo mode; real playback uses `lyrics` below.
    lyric: Option<LyricDemo>,
    /// Lyrics for the current track, once a lookup has landed.
    lyrics: Option<island_core::lrc::Lyrics>,
    /// Track the current `lyrics` belong to, and the one asked for but not yet
    /// answered. A reply whose tag no longer matches is dropped on arrival.
    lyrics_key: String,
    lyrics_pending: String,
    /// Incremented on every request, so a reply to an older request for the
    /// same track cannot replace a newer one.
    lyrics_generation: u64,
    reading: Option<(u64, u64, island_core::lrc::Lyrics)>,
    /// Set by the tray's refresh command; the next request bypasses the cache.
    lyrics_refresh: bool,
    lyrics_tx: Sender<lyrics::Query>,
    latest_request: Arc<AtomicU64>,
    /// Window the lyric worker posts to when a reply is ready: 0 until the
    /// island window exists, so the worker never posts to nothing.
    wake_hwnd: Arc<AtomicIsize>,
    /// Documents kept in memory so Spotify -> YouTube -> Spotify restores the
    /// words with no disk read and no network.
    lyric_memory: lyrics::MemoryCache,
    /// Memory-cache key of the request in flight, saved when its reply lands.
    pending_memory_key: String,
    /// A session/track/state transition just happened: poll once more quickly.
    poll_soon: bool,
    // A hung WinHTTP call may outlive its request. Permit one replacement
    // without accumulating threads when the whole network stack stalls.
    retired_worker: Weak<AtomicU64>,
    pending_since: Instant,
    retry_at: Option<Instant>,
    lyrics_rx: Receiver<lyrics::Fetched>,
    /// Lyrics supplied on the command line; when set the network is never asked.
    sidecar: Option<island_core::lrc::Lyrics>,
    /// Cover for the current track. Held here rather than fetched per frame.
    cover: Option<island_core::Artwork>,
    /// Source serial the current `cover` belongs to, so it is only refreshed
    /// when the source says the artwork actually changed.
    cover_gen: Option<u64>,
    /// Whether `cover` is a decoded thumbnail rather than an app-icon
    /// fallback. Only a decoded thumbnail is handed to the album-art shader.
    cover_real: bool,
    /// Dark island palette derived from `cover`, kept in step with it so the
    /// album-art theme does not re-scan the pixels on every paint.
    cover_palette: Option<palette::CoverPalette>,
    raster: text::TextRaster,
    /// Keeps the shadow, body and ring between frames. The card repaints from a
    /// clock, so without this ~90 % of every repaint redraws pixels that cannot
    /// have changed.
    renderer: render::Renderer,
    /// Device pixels per logical pixel, from the window's DPI. The layout is
    /// logical; this is the only place it becomes physical.
    scale: f32,
    /// Milliseconds added to the playback position before it is used to pick a
    /// lyric line. Cancels output latency the player cannot report. This is the
    /// global calibration.
    lyric_offset: f64,
    /// The same calibration for the recording that is playing, persisted
    /// across runs and adjusted from the tray.
    track_offset: f64,
    /// Identity of the recording `track_offset` belongs to.
    track_offset_key: String,
    /// The offset pill: until when it stays up, and the value it shows. Kept
    /// here for the GDI painter and published to the D3D render thread.
    hud_until: Option<Instant>,
    hud_offset: f64,
    /// Last lyric line traced as `(selected, drawn)`, and when, so the 20 Hz
    /// band does not flood the trace: a line change is logged at once and a
    /// steady reading every 250 ms. Shared with the fullscreen surface, which
    /// never paints at the same time as the band.
    lyric_trace: LyricTrace,
    /// The persisted timing preference: how line-synced lyrics animate.
    timing_mode: timing::TimingMode,
    /// The persisted named fullscreen theme, an index into `themes::THEMES`.
    theme: usize,
    /// The `(theme, reduced)` the compact island last painted with, so a theme
    /// change is traced once instead of every frame.
    island_theme_key: Option<(usize, bool)>,
    /// The fullscreen control bar's visibility state.
    bar: controls::BarState,
    /// Whether the bar was visible at the last frame, so its expiry repaints
    /// once.
    bar_shown: bool,
    /// Which script the lyrics should be in when the source has both.
    script: lyrics::Script,
    /// Should the island be on screen at all.
    want_visible: bool,
    /// Do not hide before this moment; refreshed on every observed pointer move.
    hide_not_before: Instant,
    /// Earliest moment at which pointer messages may re-arm the hover watch.
    watch_due: Instant,
    painted: bool,
    /// Something other than the springs changed what a frame should show — new
    /// playback data, a seek — so repaint even though nothing is animating.
    /// Without this the transport glyphs stayed as first drawn: the audio
    /// paused but the icon never became a triangle.
    dirty: bool,
    /// Dragging the scrub bar, which captures the mouse for the duration.
    scrubbing: bool,
    last_seek: Instant,

    /// Tray menu ticks the Run key; cached so the menu opens with the truth.
    autostart: bool,
    /// The drawn tray icon, kept so it can be destroyed on quit.
    tray_icon: Option<windows_sys::Win32::UI::WindowsAndMessaging::HICON>,

    selftest: bool,
    phase: Phase,
    hold: Duration,
    idle_ms: Option<u32>,
    probe_ms: Option<u32>,
    idle_baseline: Option<u64>,
    finished: bool,

    frames: u32,
    /// Frames painted because the card is presenting, i.e. the settled-card
    /// repaints that keep the bar and the lyric line current. Counted apart so
    /// the selftest can show that the presentation path really runs.
    presented: u32,
    /// Paint time of those settled repaints, kept apart so the number the
    /// chrome cache is supposed to improve can actually be read out.
    presented_ms_sum: f32,
    frame_ms_sum: f32,
    worst_ms: f32,
    ulp_failures: u32,
    ulp_last_error: u32,

    last_tick: Instant,
    t_start: Instant,
    announced: bool,
}

impl App {
    fn new(
        hwnd_island: HWND,
        hwnd_sensor: HWND,
        sensor_rect: (i32, i32, i32, i32),
        opts: Options,
        t_start: Instant,
        recorder: Option<Recorder>,
    ) -> Self {
        unsafe {
            let mem_dc = CreateCompatibleDC(ptr::null_mut());
            let (bitmap, bits) = create_dib(mem_dc, 8, 8);
            let prev_obj = SelectObject(mem_dc, bitmap);
            let mut source = AppSource::new(opts.demo);
            let mut playback_log = PlaybackLog::new(t_start, recorder);
            // Take one reading up front so the first painted frame has real data
            // instead of flashing the empty state.
            let (snap, observation) = source.read(playback_log.enabled());
            let mut clock = PositionClock::new(t_start);
            playback_log.poll(observation, &mut clock, &snap, t_start, true);
            let latest_request = Arc::new(AtomicU64::new(0));
            let wake_hwnd = Arc::new(AtomicIsize::new(0));
            let (lyrics_tx, lyrics_rx) =
                lyrics::spawn_with_trace(trace, latest_request.clone(), wake_hwnd.clone());
            let settings = settings::load();
            Self {
                mem_dc,
                bitmap,
                prev_obj,
                bits,
                canvas: (8, 8),
                origin: (0, 0),
                hwnd_island,
                hwnd_sensor,
                sensor_rect,
                hwnd_full: ptr::null_mut(),
                fullscreen: false,
                full: fullscreen::Fullscreen::new(),
                full_opened_at: None,
                full_reduced: false,
                d3d: None,
                d3d_snap: std::sync::Arc::new(d3d::SnapshotCell::new()),
                d3d_doc: std::sync::Arc::new(d3d::DocumentCell::new()),
                d3d_art: std::sync::Arc::new(d3d::ArtCell::new()),
                d3d_doc_gen: 0,
                d3d_doc_key: None,
                d3d_doc_dirty: true,
                d3d_failed: false,
                d3d_beat_seq: 0,
                d3d_palette: themes::THEMES[0].gradient.map(palette::pack),
                expand: Animated::new(0.0),
                shown: Animated::new(0.0),
                open: opts.selftest,
                source,
                playback_log,
                snap,
                clock,
                autostart: autostart::enabled(&exe_path()),
                tray_icon: None,
                lyric: opts.demo.then(|| LyricDemo {
                    text: "and the needle drops on a quiet room".to_string(),
                    next: "we let the evening say the rest".to_string(),
                    fill: 0.0,
                }),
                // In demo mode the band loops `lyric`, but fullscreen reads
                // `lyrics`: give it the same words as a timed document so the
                // motion surface is exercised without a player. An explicit
                // --lyrics-file wins over the built-in demo document.
                lyrics: opts.sidecar.clone().or_else(|| opts.demo.then(demo_lyrics)),
                lyrics_key: String::new(),
                lyrics_pending: String::new(),
                lyrics_generation: 0,
                reading: None,
                lyrics_refresh: false,
                latest_request,
                wake_hwnd,
                lyric_memory: lyrics::MemoryCache::default(),
                pending_memory_key: String::new(),
                poll_soon: false,
                retired_worker: Weak::new(),
                pending_since: t_start,
                retry_at: None,
                lyrics_tx,
                lyrics_rx,
                sidecar: opts.sidecar,
                cover: None,
                cover_gen: None,
                cover_real: false,
                cover_palette: None,
                raster: text::TextRaster::new(),
                renderer: render::Renderer::cached(),
                scale: 1.0,
                lyric_offset: opts.lyric_offset,
                track_offset: 0.0,
                track_offset_key: String::new(),
                hud_until: None,
                hud_offset: 0.0,
                lyric_trace: LyricTrace::default(),
                timing_mode: settings.timing_mode,
                theme: settings.theme % themes::THEMES.len(),
                island_theme_key: None,
                bar: controls::BarState::default(),
                bar_shown: false,
                script: opts.script,
                want_visible: true,
                hide_not_before: t_start + Duration::from_millis(STARTUP_MS as u64),
                watch_due: t_start,
                painted: false,
                dirty: true,
                scrubbing: false,
                last_seek: t_start,
                selftest: opts.selftest,
                phase: Phase::Expand,
                hold: opts.hold,
                idle_ms: opts.idle_ms,
                probe_ms: opts.probe_ms,
                idle_baseline: None,
                finished: false,
                frames: 0,
                presented: 0,
                presented_ms_sum: 0.0,
                frame_ms_sum: 0.0,
                worst_ms: 0.0,
                ulp_failures: 0,
                ulp_last_error: 0,
                last_tick: t_start,
                t_start,
                announced: false,
            }
        }
    }

    // --- painting ---------------------------------------------------------

    fn ensure_canvas(&mut self, w: i32, h: i32) {
        if self.canvas == (w, h) {
            return;
        }
        unsafe {
            if !self.bitmap.is_null() {
                SelectObject(self.mem_dc, self.prev_obj);
                DeleteObject(self.bitmap);
            }
            let (bitmap, bits) = create_dib(self.mem_dc, w, h);
            self.prev_obj = SelectObject(self.mem_dc, bitmap);
            self.bitmap = bitmap;
            self.bits = bits;
        }
        self.canvas = (w, h);
    }

    /// The pixels just painted, as BGRA rows. Only for `--probe`, which measures
    /// what the island draws instead of trusting what it believes.
    fn painted_pixels(&self) -> &[u8] {
        let len = (self.canvas.0 * self.canvas.1).max(0) as usize;
        // SAFETY: `bits` starts a DIB of exactly `canvas` BGRA pixels, see
        // `ensure_canvas`. Bytes rather than pixels, so every channel is read.
        unsafe {
            let bytes = std::ptr::slice_from_raw_parts(self.bits as *const u8, len * 4);
            &*bytes
        }
    }

    fn paint(&mut self) {
        let scale = self.scale;
        // The gutter scales with the card, or the halo would be clipped on a
        // high-DPI display exactly where it is most visible.
        let margin = (MARGIN as f32 * scale).round();
        let (shape_w, shape_h) = layout::window_size(self.expand.value);
        let cw = (shape_w * scale).ceil() as i32 + (margin * 2.0) as i32;
        let ch = (shape_h * scale).ceil() as i32 + (margin * 2.0) as i32;
        self.ensure_canvas(cw, ch);

        let len = (cw * ch) as usize;
        // SAFETY: `bits` points at a DIB section of exactly cw*ch BGRA pixels
        // owned by `bitmap`, recreated whenever the size changes.
        let buf = unsafe { std::slice::from_raw_parts_mut(self.bits, len) };
        let now = Instant::now();
        // The compact surface follows the same named theme and the same
        // reduced-motion rule as the fullscreen one. Traced once per change,
        // so a theme switch is visible in the log without flooding it.
        let reduced = fullscreen::reduced_motion();
        if self.island_theme_key != Some((self.theme, reduced)) {
            self.island_theme_key = Some((self.theme, reduced));
            let named = themes::theme(self.theme);
            trace(&format!(
                "island theme index={} name={} stop0=#{:02x}{:02x}{:02x} reduced={}",
                self.theme,
                named.name,
                named.gradient[0][0],
                named.gradient[0][1],
                named.gradient[0][2],
                reduced
            ));
        }
        // What the island's clock believes, not what the player's status flag
        // says: a browser's flag is wrong often enough that the transport glyph
        // and the level meter must agree with the bar that is actually moving.
        let playing = self.clock.is_running();
        let position_ms = self.position_ms(now);
        let duration_ms = self.snap.track.as_ref().map_or(0.0, |t| t.duration_ms);
        self.prepare_reading();
        // Idle sources say so plainly instead of pretending to play something.
        // Borrowed, not cloned: the scene only reads them, and the snapshot
        // outlives the frame.
        let title = match self.snap.track.as_ref() {
            Some(t) if !t.title.is_empty() => t.title.as_str(),
            Some(_) => "Untitled",
            None => "Nothing playing",
        };
        let artist = match self.snap.track.as_ref() {
            Some(t) if !t.artist.is_empty() => t.artist.as_str(),
            Some(_) => "",
            None => "Open Spotify to begin",
        };
        // The current lyric line, owned here so the scene can borrow it. The
        // demo loop only runs under --demo; real playback resolves the line
        // from the fetched lyrics at the interpolated position.
        //
        // The offset is applied here, not to the clock: it is a correction for
        // the listener's output latency, so the bar keeps telling the truth
        // about the track while the words land on the beat they are sung to.
        let at_ms = hud::effective_ms(position_ms, self.lyric_offset, self.track_offset);
        // Borrowed when it can be: the document outlives the frame, so only
        // the approximate marker's prefix is actually owned.
        let (lyric_text, lyric_next, lyric_fill): (
            Option<std::borrow::Cow<'_, str>>,
            Option<std::borrow::Cow<'_, str>>,
            f32,
        );
        let mut lyric_sel = None;
        if let Some(demo) = self.lyric.as_mut() {
            let t = self.t_start.elapsed().as_secs_f32();
            demo.fill = (t % 6.0) / 6.0;
            // Owned: the demo is the one branch that mutates `self` (its fill)
            // while the frame still reads it, and it is two short strings.
            lyric_text = Some(std::borrow::Cow::Owned(demo.text.clone()));
            lyric_next = Some(std::borrow::Cow::Owned(demo.next.clone()));
            lyric_fill = demo.fill;
        } else {
            match self
                .reading
                .as_ref()
                .map(|r| &r.2)
                .or(self.lyrics.as_ref())
                .and_then(|l| lyric_at(l, at_ms).map(|v| (l, v)))
            {
                Some((l, view)) => {
                    let text = &l.lines[view.index].text;
                    lyric_text = Some(if self.reading.is_some() {
                        std::borrow::Cow::Owned(format!("≈ {text}"))
                    } else {
                        std::borrow::Cow::Borrowed(text.as_str())
                    });
                    lyric_next = view
                        .next
                        .map(|j| std::borrow::Cow::Borrowed(l.lines[j].text.as_str()));
                    lyric_fill = if self.reading.is_some() {
                        1.
                    } else {
                        view.fill
                    };
                    lyric_sel = Some((view.index, view.next, view.fill));
                }
                None => {
                    lyric_text = None;
                    lyric_next = None;
                    lyric_fill = 0.0;
                }
            }
        }
        // One line per lyric-line change, plus a 250 ms heartbeat: the band
        // repaints at 20 Hz, so a per-frame line would bury every other trace.
        // `drawn` is the index the active text was taken from - today always
        // `sel` - kept as its own value so a renderer that swaps lines shows up
        // here as `drawn != sel`. `raw` is the clock estimate before offsets.
        if let Some((sel, next, fill)) = lyric_sel {
            if std::env::var_os("ISLAND_TRACE").is_some() {
                let drawn = sel;
                let t = self.t_start.elapsed().as_millis() as u64;
                if self.lyric_trace.due(sel, drawn, t) {
                    let text: String = lyric_text
                        .as_deref()
                        .unwrap_or("")
                        .chars()
                        .take(40)
                        .collect();
                    // The band never synthesizes words: it sweeps the line it
                    // was given. Word timings are the only word mode here.
                    let mode = if self
                        .lyrics
                        .as_ref()
                        .is_some_and(|l| l.timing == island_core::lrc::TimingQuality::WordSync)
                    {
                        "word"
                    } else {
                        "line"
                    };
                    self.trace_lyric(
                        t,
                        position_ms,
                        at_ms,
                        sel,
                        drawn,
                        fill,
                        next,
                        &text,
                        mode,
                        None,
                    );
                }
            }
        } else {
            self.lyric_trace.reset();
        }

        let scene = Scene {
            expand: self.expand.value,
            shown: self.shown.value,
            title,
            artist,
            progress: self.clock.progress(now, duration_ms),
            position_ms,
            duration_ms,
            meter: meter_levels(playing, self.t_start.elapsed().as_secs_f32()),
            playing,
            lyric: lyric_text.as_ref().map(|text| layout::LyricView {
                text: text.as_ref(),
                next: lyric_next.as_deref(),
                fill: lyric_fill,
            }),
        };
        // Resolved before the mutable borrows below: the theme is a plain
        // value, and the painter needs `raster` and `renderer` mutably.
        let island_theme = self.island_theme(reduced);
        compose_frame(
            buf,
            render::Surface::new(cw as u32, ch as u32, margin, scale),
            &scene,
            &mut self.raster,
            &mut self.renderer,
            self.cover.as_ref(),
            &island_theme,
        );

        let (sw, _) = screen_size();
        let x = (sw - cw) / 2;
        let y = -(margin as i32);
        self.origin = (x, y);

        unsafe {
            let screen_dc = GetDC(ptr::null_mut());
            let dst = POINT { x, y };
            let size = SIZE { cx: cw, cy: ch };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            // UpdateLayeredWindow doubles as the resize: passing a new dst size
            // resizes the window, so no SetWindowPos churn during the morph.
            let ok = UpdateLayeredWindow(
                self.hwnd_island,
                screen_dc,
                &dst,
                &size,
                self.mem_dc,
                &src,
                0,
                &blend,
                ULW_ALPHA,
            );
            if ok == 0 {
                self.ulp_failures += 1;
                self.ulp_last_error = GetLastError();
            }
            ReleaseDC(ptr::null_mut(), screen_dc);
        }
    }

    // --- clock ------------------------------------------------------------

    fn arm_anim(&self) {
        // Once the D3D presenter is actually up, its Present is the cadence.
        // Arming the 15 ms timer as well would only wake the UI thread to do
        // nothing. While the render thread is still initialising (or after it
        // failed) GDI keeps painting, so the timer stays armed.
        if self.fullscreen && self.d3d.as_ref().is_some_and(|s| s.is_active()) {
            return;
        }
        unsafe { SetTimer(self.hwnd_island, TIMER_ANIM, FRAME_MS, None) };
    }

    fn frame(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f32().min(0.05);
        self.last_tick = now;
        // The pill is timed, not spring-driven: when its deadline passes, one
        // more paint takes it off the surface.
        if self.hud_until.is_some_and(|until| until <= now) {
            self.hud_until = None;
            self.dirty = true;
        }

        let expand_target = if self.open { 1.0 } else { 0.0 };
        let shown_target = if self.want_visible { 1.0 } else { 0.0 };

        let mut moving = self.expand.advance(Spring::snappy(), expand_target, dt);
        moving |= self.shown.advance(Spring::smooth(), shown_target, dt);

        // Fullscreen owns the frame while it is open: the band is off the
        // compositor, and this loop is already the one running.
        if self.fullscreen {
            // Notice a render thread that became ready or died since the last
            // frame: GDI keeps the surface until D3D is actually presenting.
            self.poll_d3d();
            // The bar's deadline is wall-clock: notice its expiry here so the
            // one repaint that erases it happens, then stop.
            let bar_visible = self.bar.visible(self.now_ms());
            if self.bar_shown != bar_visible {
                self.bar_shown = bar_visible;
                self.dirty = true;
                // The pointer's cursor belongs to the bar: hide it when the
                // bar expires, bring it back when it returns. WM_SETCURSOR
                // covers mouse moves; this covers the wall-clock expiry and a
                // key press with the mouse still.
                unsafe {
                    SetCursor(if bar_visible {
                        LoadCursorW(ptr::null_mut(), IDC_ARROW)
                    } else {
                        ptr::null_mut()
                    })
                };
            }
            if self.d3d.as_ref().is_some_and(|s| s.is_active()) {
                // The render thread presents and feeds the frame trace; the UI
                // thread has nothing to paint and must not re-arm the timer.
                return;
            }
            let overlay = self.presenting() || self.hud_active(now) || bar_visible;
            if moving || !self.painted || self.dirty || overlay {
                self.dirty = false;
                let paint_start = Instant::now();
                let in_flight = self.paint_full(now);
                self.full.record_frame(paint_start.elapsed(), self.theme);
                self.painted = true;
                // A frozen clock freezes the motion mid-flight too: do not spin
                // at 60 Hz repainting the same paused frame.
                if let Some(ms) = tick_ms(true, overlay, in_flight, moving, self.full_reduced, 1.0)
                {
                    unsafe { SetTimer(self.hwnd_island, TIMER_ANIM, ms, None) };
                }
            }
            return;
        }

        // Presenting counts as a reason to paint: the springs are settled, so
        // nothing else would ever redraw the clock-derived bar and lyric line.
        if moving || !self.painted || self.dirty || self.presenting() {
            self.dirty = false;
            let paint_start = Instant::now();
            self.paint();
            self.painted = true;
            let frame_ms = paint_start.elapsed().as_secs_f32() * 1000.0;
            self.frames += 1;
            if !moving && self.presenting() {
                self.presented += 1;
                self.presented_ms_sum += frame_ms;
            }
            self.frame_ms_sum += frame_ms;
            self.worst_ms = self.worst_ms.max(frame_ms);

            if !self.announced {
                self.announced = true;
                println!(
                    "[m0] first frame at {:.0} ms from process start",
                    self.t_start.elapsed().as_secs_f32() * 1000.0
                );
            }
        }

        if moving {
            self.arm_anim();
            return;
        }

        self.on_settled();
        if let Some(ms) = tick_ms(
            false,
            self.presenting(),
            false,
            false,
            false,
            self.expand.value,
        ) {
            trace(&format!(
                "repaint at {} ms",
                self.t_start.elapsed().as_millis()
            ));
            unsafe { SetTimer(self.hwnd_island, TIMER_ANIM, ms, None) };
        }
    }

    /// Whether frames must keep arriving although nothing is animating.
    ///
    /// The card's content is derived from a clock, so it goes stale unless it is
    /// repainted. A hidden island paints nothing at all, which is what keeps
    /// parked CPU at zero; a paused one is static, so it needs nothing either.
    fn presenting(&self) -> bool {
        self.want_visible && self.clock.is_running()
    }

    fn on_settled(&mut self) {
        // Fully hidden: take the window off the compositor entirely.
        if self.shown.value <= 0.01 && !self.selftest {
            unsafe { ShowWindow(self.hwnd_island, SW_HIDE) };
        }
        if !self.selftest {
            return;
        }

        match self.phase {
            Phase::Expand => {
                if self.shown.value >= 0.99 && self.expand.value >= 0.99 {
                    self.phase = Phase::Hold;
                    let ms = (self.hold.as_millis() as u32).max(1);
                    unsafe { SetTimer(self.hwnd_island, TIMER_HOLD, ms, None) };
                }
            }
            Phase::Collapse => {
                if self.expand.value <= 0.01 {
                    self.phase = Phase::Hide;
                    self.want_visible = false;
                    self.arm_anim();
                }
            }
            Phase::Hide if self.shown.value <= 0.01 => match self.idle_ms {
                Some(ms) => {
                    self.phase = Phase::IdleProbe;
                    self.idle_baseline = Some(process_cpu_100ns());
                    unsafe { SetTimer(self.hwnd_island, TIMER_IDLE, ms.max(1), None) };
                }
                None => self.finish(),
            },
            _ => {}
        }
    }

    fn on_timer(&mut self, timer_id: usize) {
        trace(&format!("timer {timer_id}"));
        unsafe { KillTimer(self.hwnd_island, timer_id) };
        match timer_id {
            TIMER_ANIM => self.frame(),
            TIMER_HOLD => {
                self.open = false;
                self.phase = Phase::Collapse;
                self.last_tick = Instant::now();
                self.arm_anim();
            }
            TIMER_WATCH => self.on_watch(),
            TIMER_POLL => {
                // Only follow playback while the island is on screen: a hidden
                // island with no timers is what makes idle CPU exactly zero.
                if self.want_visible {
                    self.refresh();
                    self.arm_anim();
                    // Playing, or a session/track/state that just changed, is
                    // followed faster than a paused one; a pending cover retry
                    // can ask for an even earlier tick. Parked: no timer at all.
                    let base = if self.poll_soon {
                        SETTLE_POLL_MS
                    } else if self.snap.is_playing() {
                        PLAYING_POLL_MS
                    } else {
                        POLL_MS
                    };
                    self.poll_soon = false;
                    let poll_ms = self
                        .source
                        .artwork_retry_in()
                        .map_or(base, |wait| (wait.as_millis() as u32).clamp(50, base));
                    unsafe { SetTimer(self.hwnd_island, TIMER_POLL, poll_ms, None) };
                }
            }
            TIMER_IDLE => {
                self.report_idle();
                self.finish();
            }
            _ => {}
        }
    }

    /// Re-read playback. Called on reveal and twice a second while visible.
    fn refresh(&mut self) {
        // What a frame shows, before the reading lands. Repainting on every poll
        // is a needless frame: while playing, the presentation timer is already
        // drawing, and while paused nothing moves at all.
        let before = (
            self.snap.state,
            self.snap
                .track
                .as_ref()
                .map(|t| (t.title.clone(), t.artist.clone())),
            self.snap.position_ms,
            self.clock.is_running(),
            self.snap.session.clone(),
        );

        // Anchor on the instant the reading was *requested*, not on when it
        // landed. A snapshot is several cross-process round trips, so anchoring
        // at the end made the island's clock permanently that much behind the
        // audio, which is exactly how a lyric line ends up a little late.
        let read_at = Instant::now();
        let (snap, observation) = self.source.read(self.playback_log.enabled());
        self.snap = snap;
        // A reading with no track says nothing about playback: there is no
        // session to describe, so it must not freeze the clock the way a real
        // pause would.
        self.playback_log
            .poll(observation, &mut self.clock, &self.snap, read_at, false);
        // Ask for lyrics before touching the cover. The WinRT thumbnail decode
        // is a cross-process round trip; starting the lyric request first keeps
        // the words from waiting behind it.
        self.sync_lyrics();
        // Decode a due thumbnail first: a no-op when none is due, which is why
        // it can run on every poll. The generation is read only after it, so a
        // fresh cover is never missed; the pixels are cloned only when the
        // generation actually moved.
        self.source.artwork();
        let generation = self.source.artwork_generation();
        if self.cover_gen != Some(generation) {
            let cover = self.source.artwork().cloned();
            let real = self.source.artwork_is_real();
            self.adopt_cover(generation, cover, real);
        }

        trace(&format!(
            "poll state={:?} pos={:.0} dur={:.0} running={} presenting={} frames={}",
            self.snap.state,
            self.snap.position_ms,
            self.snap.track.as_ref().map_or(0.0, |t| t.duration_ms),
            self.clock.is_running(),
            self.presenting(),
            self.frames
        ));
        let changed = before.0 != self.snap.state
            || before.1
                != self
                    .snap
                    .track
                    .as_ref()
                    .map(|t| (t.title.clone(), t.artist.clone()))
            || before.3 != self.clock.is_running()
            || (before.2 - self.snap.position_ms).abs() >= 1.0;
        // A session, track or play/pause change is worth one settle poll; a
        // mere position advance is not, or the fast cadence would never end.
        if before.0 != self.snap.state
            || before.1
                != self
                    .snap
                    .track
                    .as_ref()
                    .map(|t| (t.title.clone(), t.artist.clone()))
            || before.4 != self.snap.session
        {
            self.poll_soon = true;
        }
        self.dirty |= changed;
        // The render thread may have become ready or died since the last poll;
        // either way the surface stays painted. Then tell it where playback is.
        self.poll_d3d();
        self.publish_snapshot(Instant::now());
    }

    /// Take one cover handoff from the source.
    ///
    /// `generation` is the source's serial, so an unchanged thumbnail costs
    /// one comparison. `real` says the payload is a decoded SMTC thumbnail
    /// rather than an explicit app-icon fallback: every decoded thumbnail is
    /// pushed to [`d3d::ArtCell`] whatever its size (SMTC serves real covers at
    /// 150x83 as readily as at 640x640), and a cover being withdrawn clears it.
    /// The generation moves on every track change even when two songs share
    /// pixels, so A -> B -> A always re-uploads A.
    ///
    /// The compact island is invalidated here, once per actual cover change:
    /// a poll that changes nothing never repaints.
    fn adopt_cover(&mut self, generation: u64, cover: Option<island_core::Artwork>, real: bool) {
        if self.cover_gen == Some(generation) {
            return;
        }
        self.cover_gen = Some(generation);
        self.cover = cover;
        self.cover_palette = self.cover.as_ref().map(palette::cover_palette);

        // Follow the source's generation, not a remembered hash: a decoded
        // thumbnail is always handed over, and a `None`/icon read is only
        // worth a store when it withdraws one already handed over.
        if real || self.cover_real {
            self.d3d_art
                .store(if real { self.cover.clone() } else { None });
        }
        self.cover_real = real;

        // The artwork slot is drawn whatever the theme, and under the
        // album-art theme its palette is part of the body: repaint once per
        // actual cover change. A retry that returns the same pixels never
        // reaches here, because the source's generation did not move.
        self.island_theme_key = None;
        self.painted = false;
        self.dirty = true;
        if !self.hwnd_island.is_null() {
            unsafe { InvalidateRect(self.hwnd_island, ptr::null(), 0) };
        }
    }

    /// The compact island's theme: the named look, except that the album-art
    /// look follows the current cover when there is one. Without a cover it
    /// keeps the named theme's static stops, so the island never goes blank.
    fn island_theme(&self, reduced: bool) -> island_core::theme::Theme {
        if self.theme == themes::ALBUM_ART {
            if let Some(palette) = self.cover_palette {
                return palette.island_theme(reduced);
            }
        }
        themes::theme(self.theme).island_theme(reduced)
    }

    /// Position in ms, from the island's own clock. It is corrected by every
    /// reading, but it does not depend on the player publishing anything, which
    /// is what makes the bar and the lyrics move at all in a browser.
    fn position_ms(&self, now: Instant) -> f64 {
        let duration_ms = self.snap.track.as_ref().map_or(0.0, |t| t.duration_ms);
        self.clock.clamped_position_ms(now, duration_ms)
    }

    /// Ask for lyrics when the track changes, and take a result when it lands.
    /// Both are non-blocking; the fetch itself runs on the lyrics thread. A
    /// miss is remembered as firmly as a hit, so a track LRCLIB does not know
    /// is not re-requested on every poll.
    fn sync_lyrics(&mut self) {
        // The demo loop is the lyric line in demo mode; nothing to look up.
        if self.lyric.is_some() {
            // The per-track offset still follows the (demo) track.
            self.ensure_offset_key();
            return;
        }
        if let Some(sidecar) = self.sidecar.as_ref() {
            if self.lyrics.is_none() {
                self.lyrics = Some(sidecar.clone());
                self.d3d_doc_dirty = true;
                self.dirty = true;
            }
            return;
        }
        // The recording's own offset follows the track, before any lyrics
        // arrive, so an adjustment made while lyrics are loading still lands.
        if let Some(t) = self.snap.track.as_ref() {
            let key = lyrics::offset_key(&t.artist, &t.title, t.duration_ms);
            if key != self.track_offset_key {
                self.track_offset_key = key.clone();
                self.track_offset = lyrics::load_offset(&key);
            }
        }
        let query = self.snap.track.as_ref().and_then(|t| {
            let tag = lyrics_tag(t);
            // A zero duration is not a reason to skip the lookup: browsers
            // often publish none, and artist/title/album still identify the
            // recording. The exact request simply omits the duration.
            (!tag.is_empty()).then(|| lyrics::Query {
                tag,
                artist: t.artist.clone(),
                title: t.title.clone(),
                album: t.album.clone(),
                duration_ms: t.duration_ms,
                script: self.script,
                refresh: self.lyrics_refresh,
                generation: self.lyrics_generation,
            })
        });
        // A cooldown belongs to the recording that failed. Another track must
        // not inherit it: a miss on a YouTube video cannot delay the lookup
        // after the listener returns to Spotify.
        let current_tag = query.as_ref().map(|q| q.tag.as_str());
        if self.retry_at.is_some() && current_tag != Some(self.lyrics_key.as_str()) {
            self.retry_at = None;
        }
        if self
            .retry_at
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.lyrics_key.clear();
            self.retry_at = None;
        }
        // Returning to a track heard moments ago: the words are already in
        // memory. This is the A -> B -> A skip, answered with no disk read and
        // no network; an in-flight request for the old track is retired so its
        // reply cannot land later.
        let mut served_from_memory = false;
        if let Some(q) = query.as_ref().filter(|q| !q.refresh) {
            let key = lyrics::memory_key(&q.artist, &q.title, q.duration_ms, &q.album, q.script);
            if let Some(cached) = self.lyric_memory.get(&key) {
                self.lyrics_generation += 1;
                self.latest_request
                    .store(self.lyrics_generation, Ordering::Release);
                self.lyrics_key = q.tag.clone();
                self.lyrics_pending.clear();
                self.pending_memory_key.clear();
                self.retry_at = None;
                self.lyrics = Some(cached);
                self.d3d_doc_dirty = true;
                self.dirty = true;
                self.lyrics_refresh = false;
                served_from_memory = true;
                trace("lyrics memory hit");
            }
        }
        match query {
            Some(q)
                if !served_from_memory
                    && q.tag != self.lyrics_key
                    && q.tag != self.lyrics_pending =>
            {
                self.lyrics_generation += 1;
                let mut q = q;
                q.generation = self.lyrics_generation;
                self.lyrics_key.clear();
                self.retry_at = None;
                self.lyrics_pending = q.tag.clone();
                self.pending_since = Instant::now();
                self.pending_memory_key =
                    lyrics::memory_key(&q.artist, &q.title, q.duration_ms, &q.album, q.script);
                self.lyrics = None;
                self.d3d_doc_dirty = true;
                self.dirty = true;
                self.latest_request
                    .store(self.lyrics_generation, Ordering::Release);
                if self.lyrics_tx.send(q).is_err() {
                    self.restart_lyrics();
                }
                self.lyrics_refresh = false;
            }
            None if !self.lyrics_key.is_empty() || !self.lyrics_pending.is_empty() => {
                self.latest_request.store(0, Ordering::Release);
                self.retry_at = None;
                self.lyrics_key.clear();
                self.lyrics_pending.clear();
                self.pending_memory_key.clear();
                self.lyrics = None;
                self.d3d_doc_dirty = true;
                self.dirty = true;
            }
            _ => {}
        }
        // Collect what the worker finished. Tag and generation together drop a
        // reply that arrived after the track changed or after a refresh.
        while !self.lyrics_pending.is_empty() {
            let fetched = match self.lyrics_rx.try_recv() {
                Ok(f) => f,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    // Drain completed replies before enforcing the deadline,
                    // including when waking up after a long sleep.
                    if self.pending_since.elapsed() >= Duration::from_secs(35)
                        && self.retired_worker.upgrade().is_none()
                    {
                        self.retired_worker = Arc::downgrade(&self.latest_request);
                        self.restart_lyrics();
                    }
                    break;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.restart_lyrics();
                    break;
                }
            };
            if !lyrics::is_current(&fetched, &self.lyrics_pending, self.lyrics_generation) {
                continue;
            }
            // Delay retries for this recording only. A skip bypasses the delay.
            self.lyrics_key = fetched.tag;
            if fetched.outcome == lyrics::Outcome::Failed {
                self.retry_at = Some(Instant::now() + Duration::from_secs(10));
            }
            let memory_key = std::mem::take(&mut self.pending_memory_key);
            if let Some(found) = fetched.lyrics.as_ref() {
                if !memory_key.is_empty() {
                    self.lyric_memory.put(memory_key, found.clone());
                }
            }
            self.lyrics = fetched.lyrics;
            self.lyrics_pending.clear();
            self.d3d_doc_dirty = true;
            self.dirty = true;
            if fetched.outcome == lyrics::Outcome::Failed {
                trace("lyrics lookup failed; the track was not marked as having none");
            }
        }
    }

    /// A lyric reply is waiting: drain it at once instead of at the next poll.
    /// Only the visible island arms a frame; a hidden one stays idle.
    fn on_lyrics_wake(&mut self) {
        self.sync_lyrics();
        if self.want_visible {
            self.arm_anim();
        }
    }

    fn restart_lyrics(&mut self) {
        trace("lyrics worker disconnected or overdue, restarting");
        self.latest_request.store(0, Ordering::Release);
        self.latest_request = Arc::new(AtomicU64::new(0));
        (self.lyrics_tx, self.lyrics_rx) =
            lyrics::spawn_with_trace(trace, self.latest_request.clone(), self.wake_hwnd.clone());
        self.pending_memory_key.clear();
        self.lyrics_key = std::mem::take(&mut self.lyrics_pending);
        self.retry_at = Some(Instant::now() + Duration::from_secs(1));
    }
    // --- reveal / hide ----------------------------------------------------

    fn reveal(&mut self) {
        trace(&format!(
            "reveal want={} shown={:.2}",
            self.want_visible, self.shown.value
        ));
        if self.want_visible {
            return;
        }
        self.want_visible = true;
        // Fresh data before the first painted frame, then poll while visible.
        self.refresh();
        unsafe { SetTimer(self.hwnd_island, TIMER_POLL, POLL_MS, None) };
        unsafe {
            ShowWindow(self.hwnd_island, SW_SHOWNOACTIVATE);
            SetWindowPos(
                self.hwnd_island,
                HWND_TOPMOST,
                self.origin.0,
                self.origin.1,
                self.canvas.0,
                self.canvas.1,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        self.last_tick = Instant::now();
        self.arm_anim();
    }

    fn hide(&mut self) {
        trace(&format!(
            "hide want={} open={}",
            self.want_visible, self.open
        ));
        if !self.want_visible {
            return;
        }
        self.open = false;
        self.want_visible = false;
        self.last_tick = Instant::now();
        self.arm_anim();
    }

    fn arm_watch(&self) {
        unsafe { SetTimer(self.hwnd_island, TIMER_WATCH, WATCH_MS, None) };
    }

    fn grace(&self) -> Duration {
        Duration::from_millis(if self.open {
            GRACE_EXPANDED_MS as u64
        } else {
            GRACE_COLLAPSED_MS as u64
        })
    }

    /// The pointer is over one of our windows.
    ///
    /// Movement messages keep arriving at the frame rate even when the pointer
    /// is standing still, so this only re-arms the hover watch at a sensible
    /// rate. Re-arming on every message starved the frame timer: the animation
    /// and presentation timers were repeatedly superseded and the card decayed
    /// into redraws of the same instant.
    fn on_pointer(&mut self) {
        self.reveal();
        let now = Instant::now();
        self.hide_not_before = now + self.grace();
        if now < self.watch_due {
            return;
        }
        self.watch_due = now + Duration::from_millis(WATCH_TOUCH_MS as u64);
        self.arm_watch();
    }

    /// Single hover watcher. Replaces `WM_MOUSELEAVE`/`TrackMouseEvent`, which is
    /// easy to miss when a window resizes underneath a stationary cursor — and
    /// the island resizes on every animation frame. It only ever runs while the
    /// pointer is near; when the island is hidden or parked, zero timers exist.
    fn on_watch(&mut self) {
        unsafe { KillTimer(self.hwnd_island, TIMER_WATCH) };
        let now = Instant::now();

        // The fullscreen surface is deliberately outside the hover model: while
        // it is open the island must stay "visible" so the poll timer keeps
        // feeding the motion. Closing it restores the normal watch.
        if self.fullscreen {
            self.hide_not_before = now + self.grace();
            self.arm_watch();
            return;
        }

        if self.cursor_on_sensor() || self.cursor_on_island() {
            self.hide_not_before = now + self.grace();
            self.arm_watch();
            return;
        }
        if now < self.hide_not_before {
            self.arm_watch();
            return;
        }
        self.hide();
    }

    fn cursor_on_sensor(&self) -> bool {
        let mut p = POINT { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut p) } == 0 {
            return false;
        }
        let (sx, sy, sw, sh) = self.sensor_rect;
        p.x >= sx && p.x < sx + sw && p.y >= sy && p.y < sy + sh
    }

    fn cursor_on_island(&self) -> bool {
        if !self.want_visible {
            return false;
        }
        let mut p = POINT { x: 0, y: 0 };
        if unsafe { GetCursorPos(&mut p) } == 0 {
            return false;
        }
        let (lx, ly) = self.screen_to_shape(p.x, p.y);
        layout::hit_local(self.expand.value, lx, ly)
    }

    /// Screen coordinates → shape-local logical coordinates. The layout is
    /// logical; the window is physical, so the DPI scale has to be undone here
    /// or a click lands somewhere other than where the pointer is.
    fn screen_to_shape(&self, sx: i32, sy: i32) -> (f32, f32) {
        let s = self.scale.max(0.01);
        let m = (MARGIN as f32 * s).round();
        (
            ((sx - self.origin.0) as f32 - m) / s,
            ((sy - self.origin.1) as f32 - m) / s,
        )
    }

    /// Client coordinates → shape-local, undoing the halo margin and the lift
    /// the reveal animation applies.
    fn shape_point(&self, cx: i32, cy: i32) -> (f32, f32) {
        let s = self.scale.max(0.01);
        let m = (MARGIN as f32 * s).round();
        let lift = (1.0 - self.shown.value.clamp(0.0, 1.0)) * 7.0 * s;
        ((cx as f32 - m) / s, (cy as f32 - m + lift) / s)
    }

    /// A click on the island. Transport buttons win while the bar is open;
    /// anywhere else toggles the expansion.
    fn on_click(&mut self, cx: i32, cy: i32) {
        self.reveal();
        let (sx, sy) = self.shape_point(cx, cy);

        if let Some(icon) = transport_hit(self.expand.value, self.snap.is_playing(), sx, sy) {
            let command = match icon {
                layout::Icon::Play | layout::Icon::Pause => Command::Toggle,
                layout::Icon::Next => Command::Next,
                layout::Icon::Prev => Command::Prev,
            };
            self.playback_log.transport(&mut self.source, command);
            self.after_transport();
            return;
        }

        // The expanded lyric band is the way into the fullscreen motion view.
        // The widget never takes keyboard focus by design, so there is no
        // Enter to bind here: the click is the equivalent gesture.
        if fullscreen_hit(self.open, self.expand.value, self.lyrics.is_some(), sx, sy) {
            self.open_fullscreen();
            return;
        }

        self.toggle_expand();
    }

    /// Re-read straight after a transport call: the source call blocks until
    /// Windows has applied it. Browsers finalise the change slightly later, so
    /// also schedule a quick follow-up poll rather than waiting the full 500 ms.
    fn after_transport(&mut self) {
        self.refresh();
        self.last_tick = Instant::now();
        self.arm_anim();
        unsafe { SetTimer(self.hwnd_island, TIMER_POLL, 150, None) };
    }

    // --- tray -------------------------------------------------------------

    /// Left click shows and expands; right click opens the menu.
    fn on_tray(&mut self, lparam: LPARAM) {
        match tray::event(lparam) {
            tray::Event::LeftClick => {
                // Fullscreen covers the island; a tray click means "give me
                // the island back", not "stack another window on top".
                if self.fullscreen {
                    self.close_fullscreen();
                    return;
                }
                self.reveal();
                if !self.open {
                    self.toggle_expand();
                }
                self.hide_not_before =
                    Instant::now() + Duration::from_millis(HOTKEY_REVEAL_MS as u64);
                self.arm_watch();
            }
            tray::Event::RightClick => {
                let playing = self.snap.is_playing();
                let cmd = tray::popup(
                    self.hwnd_island,
                    self.open,
                    playing,
                    self.autostart,
                    self.track_offset.round() as i64,
                );
                if let Some(cmd) = cmd {
                    self.tray_command(cmd);
                }
            }
            tray::Event::None => {}
        }
    }

    fn tray_command(&mut self, cmd: usize) {
        match cmd {
            tray::CMD_TOGGLE => {
                if self.fullscreen {
                    self.close_fullscreen();
                    return;
                }
                self.reveal();
                self.toggle_expand();
            }
            tray::CMD_PLAY => {
                self.playback_log
                    .transport(&mut self.source, Command::Toggle);
                self.after_transport();
            }
            tray::CMD_AUTOSTART => {
                let want = !self.autostart;
                if autostart::set(&exe_path(), want) {
                    self.autostart = want;
                    println!(
                        "[m0] start with Windows: {}",
                        if want { "on" } else { "off" }
                    );
                } else {
                    eprintln!("[m0] warn: could not update the login entry");
                }
            }
            // The menu's "earlier" is +100: the offset is added to the lyric
            // clock, so a positive value shows the line sooner (the 3.5 HUD
            // spells the same convention out). The mapping lives in `hud` so
            // it is pinned by a test.
            tray::CMD_LYRIC_EARLIER | tray::CMD_LYRIC_LATER => {
                if let Some(delta) = hud::tray_delta(cmd) {
                    self.adjust_offset(delta);
                }
            }
            tray::CMD_LYRIC_RESET => self.adjust_offset(-self.track_offset),
            tray::CMD_LYRIC_REFRESH => {
                // Forget what was loaded and what was asked for; the next sync
                // requests the same track again with the cache bypassed.
                self.lyrics_key.clear();
                self.lyrics_pending.clear();
                self.lyrics = None;
                self.d3d_doc_dirty = true;
                self.latest_request.store(0, Ordering::Release);
                self.retry_at = None;
                self.lyrics_refresh = true;
                self.lyrics_generation += 1;
                self.dirty = true;
            }
            tray::CMD_QUIT => self.quit(),
            _ => {}
        }
    }

    /// Nudge this recording's lyric offset and persist it. The identity comes
    /// from the track metadata, so the correction follows the recording across
    /// restarts and is not shared with a different cut of the same song.
    fn adjust_offset(&mut self, delta: f64) {
        self.ensure_offset_key();
        if self.track_offset_key.is_empty() {
            return;
        }
        let next = (self.track_offset + delta).clamp(-30_000.0, 30_000.0);
        self.set_offset(next);
    }

    /// `[` / `]` in fullscreen: a 25 ms step. The sign is the stored one: `]`
    /// adds, which advances the lyric clock and shows the line earlier.
    fn nudge_offset(&mut self, delta: f64) {
        self.ensure_offset_key();
        if self.track_offset_key.is_empty() {
            return;
        }
        let next = hud::nudged(self.track_offset, delta);
        self.set_offset(next);
    }

    /// Load the current recording's offset if the poll has not done it yet.
    /// `sync_lyrics` returns early in demo mode, so a nudge there would
    /// otherwise have no recording to belong to.
    fn ensure_offset_key(&mut self) {
        if !self.track_offset_key.is_empty() {
            return;
        }
        if let Some(t) = self.snap.track.as_ref() {
            let key = lyrics::offset_key(&t.artist, &t.title, t.duration_ms);
            self.track_offset_key = key.clone();
            self.track_offset = lyrics::load_offset(&key);
        }
    }

    /// Store, persist and announce one offset, and raise the pill. The value
    /// is already clamped by the caller's range.
    fn set_offset(&mut self, ms: f64) {
        self.track_offset = ms.clamp(-30_000.0, 30_000.0);
        lyrics::save_offset(&self.track_offset_key, self.track_offset);
        println!(
            "[lyrics] offset {:+}ms for {}",
            self.track_offset, self.track_offset_key
        );
        self.hud_offset = self.track_offset;
        self.hud_until = Some(Instant::now() + Duration::from_millis(hud::TOTAL_MS));
        // The render thread only reads published snapshots: without this the
        // new offset and the pill would wait for the next unrelated publish.
        self.publish_snapshot(Instant::now());
        self.dirty = true;
    }

    /// Quit from the tray. The icon goes first, so no ghost is left behind.
    fn quit(&mut self) {
        tray::remove(self.hwnd_island, tray::TRAY_ID, self.tray_icon.take());
        unsafe { PostQuitMessage(0) };
    }

    // --- controls, themes and timing ---------------------------------------

    /// Milliseconds since process start: the clock the control bar's deadline
    /// and the render thread's `t` share.
    fn now_ms(&self) -> u64 {
        self.t_start.elapsed().as_millis() as u64
    }

    fn save_settings(&self) {
        settings::save(&settings::Settings {
            timing_mode: self.timing_mode,
            theme: self.theme,
        });
    }

    // Reuse the presentation copy until the song or its duration changes.
    fn prepare_reading(&mut self) {
        let Some(source) = self.lyrics.as_ref().filter(|l| !l.is_synced()) else {
            self.reading = None;
            return;
        };
        let duration = self
            .snap
            .track
            .as_ref()
            .map_or(0, |t| t.duration_ms.round() as u64);
        let generation = self.lyrics_generation;
        if self
            .reading
            .as_ref()
            .is_some_and(|(g, d, _)| (*g, *d) == (generation, duration))
        {
            return;
        }
        self.reading = Some((generation, duration, timing::reading_copy(source, duration)));
        self.d3d_doc_dirty = true;
    }

    /// The timing plane the current document resolves to.
    fn render_mode(&self) -> Option<timing::RenderMode> {
        let lyrics = self.lyrics.as_ref()?;
        Some(
            self.timing_mode
                .resolve(lyrics.timing, fullscreen::word_synth_enabled()),
        )
    }

    /// The timing button's label, or none for word-timed lyrics.
    fn timing_label(&self) -> Option<&'static str> {
        self.render_mode().and_then(|mode| mode.timing_label())
    }

    /// Whether the timing button can switch planes for the current document.
    fn can_toggle_timing(&self) -> bool {
        timing_toggle_available(
            self.lyrics.as_ref().map(|l| l.timing),
            fullscreen::word_synth_enabled(),
        )
    }

    fn theme_name(&self) -> &'static str {
        themes::theme(self.theme).name
    }

    /// Make `index` the active named theme everywhere at once: the compact
    /// island, the GDI fullscreen painter and the D3D snapshot all read
    /// `self.theme` and `self.d3d_palette`, so they cannot disagree.
    ///
    /// Clears `painted` and invalidates the island window, so a settled card
    /// repaints even though none of its springs will move. While the D3D
    /// presenter owns fullscreen, `arm_anim` stays quiet (the render thread's
    /// Present is the cadence); the island repaints the moment fullscreen
    /// closes because the stale paint was already invalidated here.
    fn apply_theme(&mut self, index: usize) {
        let index = index % themes::THEMES.len();
        self.theme = index;
        // Trace the switch once: the next paint re-logs the theme.
        self.island_theme_key = None;
        // The render thread reads the palette and index from the snapshot;
        // publishing it is the fullscreen half of the same switch.
        self.d3d_palette = themes::theme(index).gradient.map(palette::pack);
        self.painted = false;
        self.dirty = true;
        if !self.hwnd_island.is_null() {
            unsafe { InvalidateRect(self.hwnd_island, ptr::null(), 0) };
        }
    }

    /// Apply and persist a theme, and hand it to the D3D renderer. The one
    /// path every theme change goes through (control-bar click, T key).
    fn set_theme(&mut self, index: usize) {
        trace(&format!(
            "theme set index={} name={}",
            index % themes::THEMES.len(),
            themes::theme(index).name
        ));
        self.apply_theme(index);
        self.save_settings();
        self.publish_snapshot(Instant::now());
        self.arm_anim();
    }

    /// A control-bar button was pressed, by mouse or keyboard.
    fn controls_action(&mut self, action: controls::Action) {
        if !action.enabled(self.can_toggle_timing()) {
            // A disabled timing button is inert: no state change, no trace,
            // no publish. This is the one gate both the click and the M key
            // go through.
            return;
        }
        let now = self.now_ms();
        trace(&format!("controls action={action:?}"));
        match action {
            controls::Action::CycleTheme => {
                // Applies, persists, publishes and invalidates both surfaces.
                self.set_theme(themes::next(self.theme));
                return;
            }
            controls::Action::ToggleTiming => {
                if let Some(quality) = self.lyrics.as_ref().map(|l| l.timing) {
                    self.timing_mode = self
                        .timing_mode
                        .toggled(quality, fullscreen::word_synth_enabled());
                    self.save_settings();
                    // The plane is rebuilt from the new mode.
                    self.d3d_doc_dirty = true;
                    self.dirty = true;
                }
            }
            controls::Action::ToggleHidden => {
                self.bar.toggle_hidden(now);
                self.bar_shown = self.bar.visible(now);
                self.dirty = true;
            }
        }
        self.publish_snapshot(Instant::now());
        self.arm_anim();
    }

    /// Mouse movement over the fullscreen surface: show the bar again, unless
    /// it was explicitly hidden.
    fn on_fullscreen_pointer(&mut self) {
        let now = self.now_ms();
        self.bar.touch(now);
        self.bar_shown = self.bar.visible(now);
        self.dirty = true;
        self.arm_anim();
        self.publish_snapshot(Instant::now());
    }

    /// A click on the fullscreen surface: only the control bar reacts, and
    /// only while it is actually on screen.
    fn on_fullscreen_click(&mut self, x: i32, y: i32) {
        if !self.bar.visible(self.now_ms()) {
            return;
        }
        let (sw, sh) = screen_size();
        let timing = self.timing_label();
        let theme = self.theme_name();
        if let Some(action) = self
            .full
            .control_hit(sw, sh, x as f32, y as f32, theme, timing)
        {
            self.controls_action(action);
        }
    }

    /// Pressing on the scrub bar starts a drag. Anywhere else the press is left
    /// to the button-up handler, so a click stays a click.
    fn on_lbutton_down(&mut self, cx: i32, cy: i32) {
        if self.expand.value < 0.6 {
            return;
        }
        let (sx, sy) = self.shape_point(cx, cy);
        let (w, h) = layout::window_size(self.expand.value);
        // The bar is 3 px tall; a forgiving band is the difference between
        // "seekable" and "I have to aim".
        if !layout::scrub_track(w, h).inset(-7.0).contains(sx, sy) {
            return;
        }
        self.scrubbing = true;
        self.reveal();
        // Capture so the drag keeps working when the pointer leaves the bar.
        unsafe { SetCapture(self.hwnd_island) };
        self.seek_to(sx, true);
    }

    fn on_drag(&mut self, cx: i32) {
        if !self.scrubbing {
            return;
        }
        self.on_pointer();
        let (sx, _) = self.shape_point(cx, 0);
        self.seek_to(sx, false);
    }

    /// Ends a drag. Returns whether one was in progress, so the button-up
    /// handler does not also toggle the island.
    fn end_scrub(&mut self, cx: i32) -> bool {
        if !self.scrubbing {
            return false;
        }
        self.scrubbing = false;
        unsafe { ReleaseCapture() };
        let (sx, _) = self.shape_point(cx, 0);
        // The last position of a drag always wins, even inside the throttle.
        self.seek_to(sx, true);
        true
    }

    /// Seek to a shape-local x on the scrub track.
    fn seek_to(&mut self, sx: f32, force: bool) {
        let Some(duration) = self.snap.track.as_ref().map(|t| t.duration_ms) else {
            return;
        };
        if duration <= 0.0 {
            return;
        }
        // A seek is a round trip into another process; a drag would otherwise
        // queue dozens of them and the position would lag the pointer.
        if !force && self.last_seek.elapsed() < Duration::from_millis(60) {
            return;
        }
        let (w, h) = layout::window_size(self.expand.value);
        let track = layout::scrub_track(w, h);
        if track.w <= 0.0 {
            return;
        }
        let Some(ms) = scrub_target_ms(track, sx, duration) else {
            return;
        };

        self.last_seek = Instant::now();
        // Registered *before* the command: the player can publish its old
        // position the moment it accepts the seek, and a poll that runs while
        // the command is in flight would otherwise be judged against a guard
        // that does not exist yet. The anchor stays on the completed instant
        // below, because the player only began moving then.
        let running = self.clock.is_running();
        self.clock.expect_seek(ms, Instant::now());
        let completed_at = self
            .playback_log
            .transport(&mut self.source, Command::Seek(ms));
        // Move the knob at once: seeking is how a player starts playing, and the
        // lyric line must land on the new position without waiting a poll. The
        // clock keeps whatever running state it had — a seek on a paused player
        // must not start the bar drifting away from the point that was clicked.
        self.clock.jump(ms, completed_at, running);
        self.snap.position_ms = ms;
        // The render thread extrapolates from the published position: a seek
        // moves the clock by seconds, so it must be republished at once.
        self.publish_snapshot(Instant::now());
        // Painting follows the springs. Nothing is moving when the card is open
        // and settled, so a seek has to arm the frame loop itself or the bar
        // moves in the clock and nowhere on screen.
        self.dirty = true;
        self.arm_anim();
    }

    /// Expand or collapse, independent of how the gesture arrived.
    fn toggle_expand(&mut self) {
        self.open = !self.open;
        trace(&format!(
            "toggle open={} expand={:.2}",
            self.open, self.expand.value
        ));
        self.last_tick = Instant::now();
        self.arm_anim();
    }

    // --- fullscreen motion --------------------------------------------------

    /// Open the fullscreen motion surface from the expanded card.
    ///
    /// Playback is deliberately untouched: no source command, no clock jump,
    /// and the poll timer keeps running because `want_visible` stays true. The
    /// band is only taken off the compositor; the fullscreen window covers the
    /// screen anyway.
    fn open_fullscreen(&mut self) {
        if self.fullscreen || self.hwnd_full.is_null() {
            return;
        }
        self.fullscreen = true;
        self.full_opened_at = Some(Instant::now());
        self.full_reduced = fullscreen::reduced_motion();
        self.full.start_beat(self.full_reduced);
        self.bar.open(self.now_ms());
        self.bar_shown = true;
        trace("fullscreen open");
        unsafe {
            ShowWindow(self.hwnd_island, SW_HIDE);
            ShowWindow(self.hwnd_full, SW_SHOW);
            SetForegroundWindow(self.hwnd_full);
            SetFocus(self.hwnd_full);
            // Esc must work even if the focus bid above loses: the island is a
            // no-activate widget, so our process may not own the foreground.
            if RegisterHotKey(self.hwnd_full, FULLSCREEN_HOTKEY_ID, 0, VK_ESCAPE as u32) == 0 {
                trace("fullscreen: Esc hotkey unavailable; relying on focus");
            }
        }
        trace("fullscreen window shown");
        // The present thread replaces the 15 ms timer for this session; when
        // it cannot start, the GDI painter is the fallback.
        self.start_d3d();
        self.publish_snapshot(Instant::now());
        self.painted = false;
        self.last_tick = Instant::now();
        self.arm_anim();
        trace("fullscreen gdi timer armed");
    }

    /// Esc: back to the collapsed island. Playback keeps running.
    fn close_fullscreen(&mut self) {
        if !self.fullscreen {
            return;
        }
        self.fullscreen = false;
        trace("fullscreen close");
        // Esc promises the collapsed state, not whatever the card was before.
        self.open = false;
        // The bar and the pill belong to the surface that showed them.
        self.bar.close();
        self.bar_shown = false;
        self.hud_until = None;
        // Stop presenting before the window is hidden: the join is what
        // releases the swapchain, views, device and context, and Present on a
        // hidden window is the one path that could spin.
        self.d3d = None;
        self.d3d_beat_seq = 0;
        // A failure belongs to this session: the next open gets one fresh
        // attempt, so a transient device loss cannot disable D3D for the rest
        // of the process.
        self.d3d_failed = false;
        unsafe {
            UnregisterHotKey(self.hwnd_full, FULLSCREEN_HOTKEY_ID);
            ShowWindow(self.hwnd_full, SW_HIDE);
            if self.want_visible {
                ShowWindow(self.hwnd_island, SW_SHOWNOACTIVATE);
            }
        }
        self.hide_not_before = Instant::now() + Duration::from_millis(GRACE_COLLAPSED_MS as u64);
        // The full-screen back buffer is transient: giving it back keeps the
        // idle footprint what it was before fullscreen existed.
        self.full.release();
        self.full_opened_at = None;
        self.painted = false;
        self.dirty = true;
        self.last_tick = Instant::now();
        self.arm_anim();
    }

    /// Start the D3D11 present thread for this session, or leave `d3d` empty
    /// so the GDI painter renders. A failure is traced once and is permanent
    /// for the process.
    fn start_d3d(&mut self) {
        let force = force_gdi();
        if !want_d3d(self.full_reduced, self.d3d_failed, force) {
            if force {
                trace("d3d11 disabled by ISLAND_FORCE_GDI; using GDI");
            }
            return;
        }
        match d3d::Session::start(
            self.hwnd_full,
            std::sync::Arc::clone(&self.d3d_snap),
            std::sync::Arc::clone(&self.d3d_doc),
            std::sync::Arc::clone(&self.d3d_art),
            self.full.beat_atoms().cloned(),
            self.t_start,
        ) {
            Ok(session) => {
                trace("d3d11 present thread started");
                self.d3d = Some(session);
            }
            Err(err) => {
                self.d3d_failed = true;
                trace(&format!("d3d11 init failed: {err}; using GDI"));
            }
        }
    }

    /// Poll the render thread without blocking: report a failed init, a dead
    /// thread (Present or resize failure), or the moment it starts presenting.
    /// Until it is presenting, GDI keeps painting the surface.
    fn poll_d3d(&mut self) {
        let was_active = self.d3d.as_ref().is_some_and(|s| s.is_active());
        let Some(event) = self.d3d.as_mut().map(|session| session.poll()) else {
            return;
        };
        match event {
            d3d::Event::Starting => {}
            d3d::Event::Started => {
                if !was_active {
                    match self.full_opened_at.take() {
                        Some(opened) => trace(&format!(
                            "d3d11 presenter ready after {:.1} ms",
                            opened.elapsed().as_secs_f32() * 1000.0
                        )),
                        None => trace("d3d11 presenter ready"),
                    }
                }
            }
            d3d::Event::Failed(err) => {
                trace(&format!("d3d11 renderer unavailable: {err}; using GDI"));
                self.d3d = None;
                self.d3d_failed = true;
                self.painted = false;
                self.dirty = true;
                self.arm_anim();
            }
            d3d::Event::Died => {
                trace("d3d11 render thread exited; using GDI");
                self.d3d = None;
                self.painted = false;
                self.dirty = true;
                self.arm_anim();
            }
        }
    }

    /// Publish what the render thread needs. Called when fullscreen opens,
    /// after a seek, and on every playback poll; between polls the render
    /// thread advances the published position by wall time, so the lyric
    /// stays on the clock's own linear estimate instead of lagging half a
    /// second behind it.
    fn publish_snapshot(&mut self, now: Instant) {
        if self.d3d.is_none() {
            return;
        }
        self.prepare_reading();
        // The document is the non-Copy half: store it first, only on change,
        // then the scalar snapshot that names it by serial. A reader that sees
        // a new serial always finds the matching document already there.
        let title = self
            .snap
            .track
            .as_ref()
            .map_or("", |t| t.title.as_str())
            .to_string();
        let timing = self.render_mode().unwrap_or(timing::RenderMode::Forced);
        let key = (
            self.lyrics_generation,
            self.lyrics.is_some(),
            title.clone(),
            timing.key(),
        );
        if self.d3d_doc_dirty || self.d3d_doc_key.as_ref() != Some(&key) {
            self.d3d_doc_dirty = false;
            self.d3d_doc_key = Some(key);
            self.d3d_doc_gen += 1;
            self.d3d_doc.store(d3d::Document {
                doc_gen: self.d3d_doc_gen,
                track_gen: self.lyrics_generation,
                lyrics: self
                    .reading
                    .as_ref()
                    .map(|r| &r.2)
                    .or(self.lyrics.as_ref())
                    .cloned()
                    .map(std::sync::Arc::new),
                timing,
                title,
            });
        }
        let position_ms = self.position_ms(now);
        let at_ms = hud::effective_ms(position_ms, self.lyric_offset, self.track_offset);
        let mut beat_seq = self.d3d_beat_seq;
        let mut onset_peak = 0.0;
        let mut bass_energy = 0.0;
        if let Some(atoms) = self.full.beat_atoms() {
            if let Some((seq, peak)) = atoms.take_onset(beat_seq) {
                beat_seq = seq;
                onset_peak = peak;
            }
            bass_energy = atoms.bass_energy();
        }
        self.d3d_beat_seq = beat_seq;
        // The named theme owns the backdrop: its four stops are the liquid/orb
        // palette, exact and unclamped. A named theme is always active (the
        // default is the first), so it overrides the album-art-derived palette.
        self.d3d_palette = themes::theme(self.theme).gradient.map(palette::pack);
        self.d3d_snap.store(d3d::Snapshot {
            // `store` writes the payload; a published snapshot is by
            // definition valid and the reader derives that from the sequence.
            valid: true,
            at_ms,
            // The trace prints `raw` with no decimals: round, as the f64
            // format does, instead of truncating.
            raw_ms: position_ms.max(0.0).round() as u64,
            published_ms: self.t_start.elapsed().as_millis() as u64,
            lyric_offset: self.lyric_offset as f32,
            track_offset: self.track_offset as f32,
            // The pill's deadline on the same clock the renderer reads `t`
            // from, so it can fade at its own 144 Hz without republishing.
            hud_until_ms: self
                .hud_until
                .map(|until| until.saturating_duration_since(self.t_start).as_millis() as u64)
                .unwrap_or(0),
            hud_offset_ms: self.hud_offset as f32,
            is_playing: self.clock.is_running(),
            held_at_end: self.playback_log.held_at_end(),
            track_gen: self.lyrics_generation,
            doc_gen: self.d3d_doc_gen,
            beat_seq,
            onset_peak,
            bass_energy,
            palette: self.d3d_palette,
            theme: self.theme as u32,
            controls_until_ms: self.bar.until_ms,
            controls_flags: if self.bar.hidden {
                d3d::CONTROLS_HIDDEN
            } else {
                0
            },
        });
    }
    /// Returns whether any motion is still in flight.
    fn paint_full(&mut self, now: Instant) -> bool {
        self.prepare_reading();
        let position_ms = self.position_ms(now);
        let at_ms = hud::effective_ms(position_ms, self.lyric_offset, self.track_offset);
        let title = self.snap.track.as_ref().map_or("", |t| t.title.as_str());
        // The clock's own state, not the player's claim: `at_ms` comes from it,
        // and `paint` already uses the same predicate for the band. The end
        // hold is the one case where "not running" is not "paused".
        let is_playing = self.clock.is_running();
        let held_at_end = self.playback_log.held_at_end();
        let hud = self.hud_now(now);
        let hud_arg = hud.as_ref().map(|(text, alpha)| (text.as_str(), *alpha));
        let mode = self.render_mode().unwrap_or(timing::RenderMode::Forced);
        let bar_visible = self.bar.visible(self.now_ms());

        let painted = self.full.paint(
            self.hwnd_full,
            self.reading.as_ref().map(|r| &r.2).or(self.lyrics.as_ref()),
            self.lyrics_generation,
            mode,
            self.theme,
            themes::theme(self.theme),
            at_ms,
            is_playing,
            held_at_end,
            self.full_reduced,
            title,
            hud_arg,
            bar_visible,
            self.cover.as_ref(),
        );
        if let Some(opened) = self.full_opened_at.take() {
            trace(&format!(
                "fullscreen first gdi paint after {:.1} ms",
                opened.elapsed().as_secs_f32() * 1000.0
            ));
        }
        // The M3 lyric trace used to die at the band: frame() returns before
        // the band's paint. Same gate and same format here, so fullscreen
        // motion is observable under ISLAND_TRACE=1 too.
        self.trace_fullscreen_lyric(
            position_ms,
            at_ms,
            painted.phase,
            painted.line,
            painted.scroll,
        );
        painted.in_flight
    }

    /// Whether the offset pill is still up.
    fn hud_active(&self, now: Instant) -> bool {
        self.hud_until.is_some_and(|until| until > now)
    }

    /// The pill's text and opacity right now, for the GDI painter. The D3D
    /// presenter gets the deadline through the snapshot and fades itself.
    fn hud_now(&self, now: Instant) -> Option<(String, f32)> {
        let until = self.hud_until?;
        let remaining = until.saturating_duration_since(now).as_millis() as u64;
        if remaining == 0 {
            return None;
        }
        // Reduced motion keeps the pill but drops the fade: it is a reading,
        // not an animation.
        let alpha = if self.full_reduced {
            1.0
        } else {
            hud::alpha(remaining)
        };
        Some((hud::label(self.hud_offset), alpha))
    }

    /// Trace what the fullscreen surface actually drew.
    ///
    /// `sel` is the state machine's selected unit and `drawn` the unit whose
    /// text was laid out. They agree while a unit is active or fading; during
    /// pre-roll the upcoming unit is drawn while the selection is still the
    /// previous one, and while idle nothing is drawn (`drawn = 0`).
    #[allow(clippy::too_many_arguments)]
    fn trace_fullscreen_lyric(
        &mut self,
        position_ms: f64,
        at_ms: u64,
        phase: island_core::motion::MotionPhase,
        line: Option<usize>,
        scroll: Option<f32>,
    ) {
        use island_core::motion::MotionPhase;
        if std::env::var_os("ISLAND_TRACE").is_none() {
            return;
        }
        let t = self.t_start.elapsed().as_millis() as u64;
        let (sel, drawn, fill) = lyric_trace_fields(phase, line, self.lyrics.as_ref(), at_ms);
        if !self.lyric_trace.due(sel, drawn, t) {
            return;
        }
        let text: String = match (phase, self.lyrics.as_ref()) {
            (MotionPhase::Idle, _) | (_, None) => String::new(),
            (_, Some(l)) => self.full.track_text(drawn, l).chars().take(40).collect(),
        };
        let next = self
            .lyrics
            .as_ref()
            .zip(line)
            .and_then(|(l, i)| l.next_index(i));
        let mode = self.render_mode().map_or("line", |m| m.label());
        self.trace_lyric(
            t,
            position_ms,
            at_ms,
            sel,
            drawn,
            fill,
            next,
            &text,
            mode,
            scroll,
        );
    }

    /// One `[trace] lyric` line, the M3 format byte for byte plus the additive
    /// `mode` field, and `scroll=` only when line mode has a teleprompter
    /// progress to report. The gate lives in `LyricTrace`, so the band and the
    /// fullscreen surface behave the same.
    #[allow(clippy::too_many_arguments)]
    fn trace_lyric(
        &self,
        t: u64,
        position_ms: f64,
        at_ms: u64,
        sel: usize,
        drawn: usize,
        fill: f32,
        next: Option<usize>,
        text: &str,
        mode: &str,
        scroll: Option<f32>,
    ) {
        trace(&lyric_trace_line(
            t,
            position_ms,
            at_ms,
            sel,
            drawn,
            fill,
            next,
            text,
            self.lyric_offset,
            self.track_offset,
            mode,
            scroll,
        ));
    }

    /// The window's DPI changed — it moved to a display with a different scale,
    /// or the user changed it. Rebuild the canvas at the new size.
    fn set_dpi(&mut self, dpi: u32) {
        let scale = if dpi == 0 {
            1.0
        } else {
            (dpi as f32 / 96.0).clamp(0.5, 4.0)
        };
        if (scale - self.scale).abs() < 0.01 {
            return;
        }
        trace(&format!("dpi scale {:.2} -> {:.2}", self.scale, scale));
        self.scale = scale;
        // Force `ensure_canvas` to allocate at the new size.
        self.canvas = (0, 0);
        self.painted = false;
        self.dirty = true;
        self.last_tick = Instant::now();
        self.arm_anim();
    }

    /// Re-anchor after a display change. `paint` recomputes the origin from the
    /// screen size every frame, so asking for a repaint is enough.
    fn recenter(&mut self) {
        // The fullscreen window is sized to the screen, so a resolution change
        // has to resize it as well as re-anchor the card.
        if self.fullscreen && !self.hwnd_full.is_null() {
            let (sw, sh) = screen_size();
            unsafe { SetWindowPos(self.hwnd_full, HWND_TOPMOST, 0, 0, sw, sh, SWP_NOACTIVATE) };
        }
        self.painted = false;
        self.dirty = true;
        self.last_tick = Instant::now();
        self.arm_anim();
    }

    /// Ctrl+Alt+Space. Works whether or not the sensor is hit: hidden → reveal,
    /// visible → expand or collapse. So the keyboard alone reaches every state.
    fn on_hotkey(&mut self) {
        if !self.want_visible {
            self.reveal();
            self.hide_not_before = Instant::now() + Duration::from_millis(HOTKEY_REVEAL_MS as u64);
            self.arm_watch();
        } else {
            self.toggle_expand();
        }
    }

    // --- probe ------------------------------------------------------------

    /// Where the scrub fill visibly ends, in canvas pixels: the design row for
    /// the bar, scanned for the accent blue. `None` when the bar is not drawn.
    fn measured_fill_x(&self) -> Option<usize> {
        let (shape_w, shape_h) = layout::window_size(self.expand.value);
        let track = layout::scrub_track(shape_w, shape_h);
        let (cw, ch) = self.canvas;
        let margin = (MARGIN as f32 * self.scale).round() as i32;
        let row = margin + (track.y * self.scale).round() as i32 + 1;
        if row >= ch || track.w <= 0.0 {
            return None;
        }
        let pixels = self.painted_pixels();
        let mut last = None;
        for x in 0..cw.max(0) {
            let i = ((row * cw + x) * 4) as usize;
            let (b, g, r) = (pixels[i], pixels[i + 1], pixels[i + 2]);
            if b > 180 && r < 120 && g < 190 {
                last = Some(x as usize);
            }
        }
        last
    }

    /// One reporting line, so the caller can diff two moments by eye.
    fn probe_line(&self, tag: &str) -> String {
        let now = Instant::now();
        format!(
            "[probe] {tag} pos={:.0}ms running={} progress={:.4} fill_x={:?}",
            self.position_ms(now),
            self.clock.is_running(),
            self.clock
                .progress(now, self.snap.track.as_ref().map_or(0.0, |t| t.duration_ms)),
            self.measured_fill_x(),
        )
    }

    /// Drive real frames and report what the pixels do. Seeking happens
    /// halfway through, so a single run answers both halves of the question:
    /// does the bar advance, and does it keep advancing after a jump.
    fn run_probe(&mut self, ms: u32) {
        let start = Instant::now();
        let seek_at = Duration::from_millis(ms as u64 / 2);
        let mut seeked = false;
        let mut next_report = Duration::ZERO;
        self.open = true;
        self.last_tick = start;

        loop {
            let elapsed = start.elapsed();
            if elapsed >= Duration::from_millis(ms as u64) {
                break;
            }
            if !seeked && elapsed >= seek_at {
                seeked = true;
                let (sw, sh) = layout::window_size(1.0);
                let track = layout::scrub_track(sw, sh);
                let sx = track.x + track.w * 0.6;
                println!("{} -> seeking to 60%", self.probe_line("before-seek"));
                self.seek_to(sx, true);
            }
            // Same cadence as the shipped frame loop: animate while moving, then
            // present at PRESENT_MS. Sleeping models the timer instead of
            // blocking on the message queue.
            self.frame();
            if elapsed >= next_report {
                next_report = elapsed + Duration::from_millis(1_000);
                println!(
                    "{}",
                    self.probe_line(&format!("t={}ms", elapsed.as_millis()))
                );
            }
            std::thread::sleep(Duration::from_millis(16));
        }
        println!("{}", self.probe_line("end"));
    }
    // --- reporting --------------------------------------------------------

    fn report_idle(&self) {
        let (Some(base), Some(window_ms)) = (self.idle_baseline, self.idle_ms) else {
            return;
        };
        let used_ms = process_cpu_100ns().saturating_sub(base) as f64 / 10_000.0;
        let pct = used_ms / window_ms as f64 * 100.0;
        println!(
            "[m0] hidden and parked for {} ms with no timers armed: cpu={:.3} ms ({:.3}% of one core)",
            window_ms, used_ms, pct
        );
    }

    fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        self.report();
        unsafe { PostQuitMessage(0) };
    }

    fn report(&self) {
        let (ws, private) = process_memory();
        let avg = if self.frames > 0 {
            self.frame_ms_sum / self.frames as f32
        } else {
            0.0
        };
        let (w, h) = layout::window_size(1.0);
        let elapsed_s = self.t_start.elapsed().as_secs_f64().max(0.001);
        println!("[m0] build {}", build_info::BUILD_ID);
        println!("[m0] ---- results ----");
        println!(
            "[m0] frames={} ({:.1} fps over {:.1} s) avg_paint={:.2}ms worst_paint={:.2}ms",
            self.frames,
            self.frames as f64 / elapsed_s,
            elapsed_s,
            avg,
            self.worst_ms
        );
        println!(
            "[m0] presentation: {} frames repainted the settled card, avg {:.2}ms each",
            self.presented,
            if self.presented > 0 {
                self.presented_ms_sum / self.presented as f32
            } else {
                0.0
            }
        );
        println!(
            "[m0] compositing: {} frames updated, {} failures (last err {})",
            self.frames.saturating_sub(self.ulp_failures),
            self.ulp_failures,
            self.ulp_last_error
        );
        println!(
            "[m0] rss workingset={:.2} MB  private={:.2} MB",
            ws as f64 / 1_048_576.0,
            private as f64 / 1_048_576.0
        );
        println!(
            "[m0] expanded surface={}x{} px (+{} px margin each side)",
            w as i32, h as i32, MARGIN
        );
        println!(
            "[m0] elapsed {:.0} ms",
            self.t_start.elapsed().as_secs_f32() * 1000.0
        );
    }
}

/// The header of a 32-bpp top-down BGRA DIB. Shared by the back buffer and by
/// the Mist surface, which also needs it for StretchDIBits.
fn dib_info(w: i32, h: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            // Negative height = top-down rows, which is what we write.
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [RGBQUAD {
            rgbBlue: 0,
            rgbGreen: 0,
            rgbRed: 0,
            rgbReserved: 0,
        }],
    }
}

unsafe fn create_dib(dc: HDC, w: i32, h: i32) -> (HBITMAP, *mut u32) {
    let bi = dib_info(w, h);
    let mut bits: *mut c_void = ptr::null_mut();
    let bitmap = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
    (bitmap, bits as *mut u32)
}

fn screen_size() -> (i32, i32) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
    unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
}

fn process_memory() -> (usize, usize) {
    unsafe {
        let mut pmc: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) != 0 {
            (pmc.WorkingSetSize, pmc.PagefileUsage)
        } else {
            (0, 0)
        }
    }
}

/// The running executable as a path. The login entry has to name exactly what
/// Windows will launch, so it is read from the process, not guessed.
fn exe_path() -> String {
    let mut buf = [0u16; 1024];
    let n =
        unsafe { GetModuleFileNameW(ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

fn process_cpu_100ns() -> u64 {
    unsafe {
        let mut create = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        if GetProcessTimes(
            GetCurrentProcess(),
            &mut create,
            &mut exit,
            &mut kernel,
            &mut user,
        ) == 0
        {
            return 0;
        }
        let k = ((kernel.dwHighDateTime as u64) << 32) | kernel.dwLowDateTime as u64;
        let u = ((user.dwHighDateTime as u64) << 32) | user.dwLowDateTime as u64;
        k + u
    }
}

/// Wall-clock anchor for `[trace]` lines: milliseconds since tracing began.
/// `main` sets it at process start; a test that traces gets its first-call
/// anchor instead, which is all a test needs.
static TRACE_START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// State transitions are invisible from outside, so `ISLAND_TRACE=1` narrates
/// them on stderr, each line stamped with milliseconds since process start so
/// a stall can be read off the log directly. Off by default and free when
/// unset.
fn trace(line: &str) {
    if std::env::var_os("ISLAND_TRACE").is_some() {
        let start = *TRACE_START.get_or_init(Instant::now);
        eprintln!("[trace] t={}ms {line}", start.elapsed().as_millis());
    }
}

/// Mouse coordinates from an `lparam`: low word then high word, both signed.
fn client_point(lparam: LPARAM) -> (i32, i32) {
    (
        (lparam & 0xFFFF) as u16 as i16 as i32,
        ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32,
    )
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let cs = &*(lparam as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            1
        }
        WM_TIMER => {
            let app = app_ptr(hwnd);
            if !app.is_null() {
                (*app).on_timer(wparam);
            }
            0
        }
        WM_APP_LYRICS => {
            let app = app_ptr(hwnd);
            if !app.is_null() {
                (*app).on_lyrics_wake();
            }
            0
        }
        WM_LBUTTONDOWN => {
            let app = app_ptr(hwnd);
            if !app.is_null() {
                let (cx, cy) = client_point(lparam);
                if hwnd == (*app).hwnd_full {
                    if (*app).fullscreen {
                        (*app).on_fullscreen_click(cx, cy);
                    }
                } else {
                    (*app).on_lbutton_down(cx, cy);
                }
            }
            0
        }
        WM_MOUSEMOVE => {
            let app = app_ptr(hwnd);
            if !app.is_null() {
                if hwnd == (*app).hwnd_full {
                    // Movement is what brings the control bar back; while it
                    // is explicitly hidden this is a no-op.
                    if (*app).fullscreen {
                        (*app).on_fullscreen_pointer();
                    }
                } else if (*app).scrubbing {
                    let (cx, _) = client_point(lparam);
                    (*app).on_drag(cx);
                } else {
                    (*app).on_pointer();
                }
            }
            0
        }
        WM_SETCURSOR => {
            // In fullscreen the pointer is the bar's: an arrow while the
            // controls are up, nothing while they are hidden.
            let app = app_ptr(hwnd);
            if !app.is_null() && hwnd == (*app).hwnd_full && (*app).fullscreen {
                let visible = (*app).bar.visible((*app).now_ms());
                let cursor = if visible {
                    LoadCursorW(ptr::null_mut(), IDC_ARROW)
                } else {
                    ptr::null_mut()
                };
                SetCursor(cursor);
                1
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        WM_HOTKEY => {
            let app = app_ptr(hwnd);
            trace(&format!("hotkey id={wparam}"));
            if !app.is_null() {
                if wparam as i32 == FULLSCREEN_HOTKEY_ID {
                    (*app).close_fullscreen();
                } else {
                    (*app).on_hotkey();
                }
            }
            0
        }
        WM_LBUTTONUP => {
            let app = app_ptr(hwnd);
            if !app.is_null() && hwnd != (*app).hwnd_full {
                let (cx, cy) = client_point(lparam);
                trace(&format!("lbuttonup {cx},{cy}"));
                // A finished drag consumes the gesture: releasing over the bar
                // must not also collapse the island.
                if !(*app).end_scrub(cx) {
                    (*app).on_click(cx, cy);
                }
            }
            0
        }
        WM_KEYDOWN => {
            let app = app_ptr(hwnd);
            if !app.is_null() && hwnd == (*app).hwnd_full && (*app).fullscreen {
                // Any key brings the bar back (unless H just hid it, below).
                (*app).on_fullscreen_pointer();
                // Only the fullscreen surface takes these: the band is a
                // no-activate widget and never has the keyboard.
                match wparam as u16 {
                    VK_ESCAPE => (*app).close_fullscreen(),
                    // `[` = VK_OEM_4, `]` = VK_OEM_6 on this layout (en-IN,
                    // US-style). `]` adds, showing the lyric earlier.
                    VK_OEM_4 => (*app).nudge_offset(-hud::NUDGE_MS),
                    VK_OEM_6 => (*app).nudge_offset(hud::NUDGE_MS),
                    // The control bar's keys, none of them already bound.
                    VK_T => (*app).controls_action(controls::Action::CycleTheme),
                    VK_M => (*app).controls_action(controls::Action::ToggleTiming),
                    VK_H => (*app).controls_action(controls::Action::ToggleHidden),
                    _ => {}
                }
            }
            0
        }
        WM_ERASEBKGND => {
            let app = app_ptr(hwnd);
            if !app.is_null() && hwnd == (*app).hwnd_full {
                // The fullscreen surface paints every pixel itself.
                1
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        WM_NCHITTEST => {
            let app = app_ptr(hwnd);
            if app.is_null() {
                return HTTRANSPARENT as LRESULT;
            }
            // The sensor strip is invisible and must swallow its clicks by
            // design; the island only claims the shape itself, so clicks in its
            // transparent corners fall through to whatever is underneath.
            if (*app).hwnd_sensor == hwnd {
                return HTCLIENT as LRESULT;
            }
            // The fullscreen surface is a plain rectangle: everything on it is
            // ours, unlike the island's rounded shape.
            if (*app).hwnd_full == hwnd {
                return HTCLIENT as LRESULT;
            }
            let sx = (((lparam as u32) & 0xFFFF) as u16 as i16) as i32;
            let sy = ((((lparam as u32) >> 16) & 0xFFFF) as u16 as i16) as i32;
            let (lx, ly) = (*app).screen_to_shape(sx, sy);
            if layout::hit_local((*app).expand.value, lx, ly) {
                HTCLIENT as LRESULT
            } else {
                HTTRANSPARENT as LRESULT
            }
        }
        WM_DPICHANGED => {
            // The window has moved to a display with a different scale, so the
            // card has to be rebuilt at the new one. Without this the island
            // keeps the size it was born with, which is the bug that made it
            // look small on a 150 % laptop.
            let app = app_ptr(hwnd);
            if !app.is_null() {
                let dpi = (wparam & 0xFFFF) as u32;
                (*app).set_dpi(dpi);
            }
            0
        }
        WM_DISPLAYCHANGE => {
            // Resolution or monitor layout changed: the stored origin is stale,
            // and the island would stay centred on where the screen used to be.
            let app = app_ptr(hwnd);
            if !app.is_null() {
                (*app).recenter();
            }
            0
        }
        tray::WM_TRAY => {
            let app = app_ptr(hwnd);
            if !app.is_null() {
                (*app).on_tray(lparam);
            }
            0
        }
        WM_DESTROY => {
            let app = app_ptr(hwnd);
            if !app.is_null() {
                tray::remove(hwnd, tray::TRAY_ID, (*app).tray_icon.take());
                // Join the render thread while its window still exists (even
                // if the quit did not come through Esc).
                (*app).d3d = None;
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn app_ptr(hwnd: HWND) -> *mut App {
    use windows_sys::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW;
    GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

/// Milliseconds added to the playback position before it picks a lyric line.
///
/// The player reports the position of its decoder, not of the speaker: audio
/// reaches the ear after the output buffer, and Bluetooth adds 150-300 ms on
/// top. No source exposes that, so it is a calibration the listener sets once.
/// Positive means "show the line earlier".
fn lyric_offset_from_env() -> f64 {
    std::env::var("ISLAND_LYRIC_OFFSET_MS")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && v.abs() <= 30_000.0)
        .unwrap_or(0.0)
}

/// Latin script is the default because the island's own UI is English: the
/// romanised lyric is the one a reader of an English card can follow. The
/// preference only breaks ties between comparable candidates — see
/// `lyrics::score`.
fn script_from_env() -> lyrics::Script {
    match std::env::var("ISLAND_LYRIC_SCRIPT") {
        Ok(v) => lyrics::Script::parse(&v),
        Err(_) => lyrics::Script::default(),
    }
}

/// The window's DPI, as device pixels per logical pixel.
fn window_scale(hwnd: HWND) -> f32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 {
        1.0
    } else {
        (dpi as f32 / 96.0).clamp(0.5, 4.0)
    }
}

enum AppSource {
    // Boxed: the SMTC source owns a WinRT session plus the cover tracker, and
    // the demo source is much smaller. One allocation at startup keeps the
    // enum (and every `AppSource` move) small.
    Live(Box<smtc::SmtcSource>),
    Demo(DemoSource),
}

/// Test-only fixture for the fullscreen renderer: with `ISLAND_DEMO_ADVANCE=1`
/// the demo source's pinned position advances at 1x wall clock, reproducing
/// the live-playback regime (position moving every vsync) without a browser.
/// It changes only what the demo source reports, never `PositionClock`'s
/// decision rules: the clock sees an ordinary source whose position streams.
fn demo_advance_position(position_ms: f64) -> f64 {
    use std::sync::OnceLock;
    static START: OnceLock<Option<Instant>> = OnceLock::new();
    match START.get_or_init(|| std::env::var_os("ISLAND_DEMO_ADVANCE").map(|_| Instant::now())) {
        Some(start) => position_ms + start.elapsed().as_secs_f64() * 1000.0,
        None => position_ms,
    }
}

impl AppSource {
    fn new(demo: bool) -> Self {
        if demo {
            Self::Demo(DemoSource::new())
        } else {
            Self::Live(Box::default())
        }
    }

    fn read(&mut self, capture: bool) -> (Snapshot, Option<Observation>) {
        match self {
            Self::Live(source) if capture => {
                let (snapshot, observation) = source.observe();
                (snapshot, Some(observation))
            }
            Self::Live(source) => (source.snapshot(), None),
            Self::Demo(source) => {
                let mut snapshot = source.snapshot();
                snapshot.position_ms = demo_advance_position(snapshot.position_ms);
                let observation = capture.then(|| Observation::from_snapshot(&snapshot));
                (snapshot, observation)
            }
        }
    }

    fn artwork(&mut self) -> Option<&island_core::playback::Artwork> {
        match self {
            Self::Live(source) => source.artwork(),
            Self::Demo(source) => source.artwork(),
        }
    }

    fn artwork_generation(&self) -> u64 {
        match self {
            Self::Live(source) => source.artwork_generation(),
            // The demo's cover is fixed: one generation is all it ever needs.
            Self::Demo(_) => 0,
        }
    }

    fn artwork_is_real(&self) -> bool {
        match self {
            Self::Live(source) => source.artwork_is_real(),
            Self::Demo(_) => true,
        }
    }

    fn artwork_retry_in(&self) -> Option<Duration> {
        match self {
            Self::Live(source) => source.artwork_retry_in(),
            Self::Demo(_) => None,
        }
    }

    fn command(&mut self, command: Command) -> bool {
        match self {
            Self::Live(source) => source.command(command),
            Self::Demo(source) => {
                match command {
                    Command::Toggle => source.toggle_play_pause(),
                    Command::Next => source.next(),
                    Command::Prev => source.previous(),
                    Command::Seek(ms) => source.seek(ms),
                }
                true
            }
        }
    }
}

struct PlaybackLog {
    clock: RealClock,
    recorder: Option<Recorder>,
    tracing: bool,
    seq: u32,
    /// The clock's verdict on the latest reading. Kept because the app needs
    /// to know about the end hold, and the clock's decision is otherwise only
    /// traced or recorded.
    last_decision: Option<Decision>,
}

impl PlaybackLog {
    fn new(base: Instant, recorder: Option<Recorder>) -> Self {
        Self {
            clock: RealClock::new(base),
            recorder,
            tracing: std::env::var_os("ISLAND_TRACE").is_some(),
            seq: 0,
            last_decision: None,
        }
    }

    /// Whether the clock is holding the bar at the end of the track. A held
    /// end is not a pause: the lyric still finishes its fade.
    fn held_at_end(&self) -> bool {
        self.last_decision == Some(Decision::HeldAtEnd)
    }

    fn enabled(&self) -> bool {
        self.tracing || self.recorder.is_some()
    }

    fn poll(
        &mut self,
        observation: Option<Observation>,
        clock: &mut PositionClock,
        snap: &Snapshot,
        at: Instant,
        initial: bool,
    ) {
        let Some(mut obs) = observation else {
            if initial || snap.has_track() {
                clock.anchor(snap, at);
            }
            return;
        };
        self.seq += 1;
        obs.seq = self.seq;
        obs.t_mono_ms = self.clock.at_ms(at);
        let before_ms = clock.position_ms(at);
        let reading = Reading::take(clock, snap, self.clock.base(), at, initial);
        self.last_decision = reading.decision;
        if self.tracing {
            trace_observation(&obs, reading);
            // A resync is the interesting event in a long log: the clock
            // abandoned its estimate for the player's figure. One line per
            // such poll, not per frame, and only when the move was large
            // enough to be seen on the bar.
            if let Some(decision) = reading.decision {
                let moved = (snap.position_ms - before_ms).abs();
                if moved > 2_500.0
                    && matches!(
                        decision,
                        Decision::BehindAccepted
                            | Decision::BehindAdopted
                            | Decision::Restarted
                            | Decision::SessionChanged
                            | Decision::TrackChanged
                    )
                {
                    trace(&format!(
                        "clock resync decision={decision:?} from={before_ms:.0} to={:.0}",
                        snap.position_ms
                    ));
                }
            }
        }
        if let Some(recorder) = &mut self.recorder {
            if let Err(err) = recorder.poll(&obs, reading) {
                eprintln!("[playback] recording failed: {err}");
                self.recorder = None;
            }
        }
    }

    fn transport(&mut self, source: &mut AppSource, command: Command) -> Instant {
        let start = Instant::now();
        let ok = source.command(command);
        let completed = Instant::now();
        let elapsed_ms = completed.duration_since(start).as_secs_f64() * 1000.0;
        if self.tracing {
            let result = if ok { "ok" } else { "err" };
            trace(&format!(
                "transport command={} result={result} elapsed_ms={elapsed_ms:.3}",
                command.name()
            ));
        }
        if let Some(recorder) = &mut self.recorder {
            self.seq += 1;
            let t_ms = self.clock.at_ms(completed);
            if let Err(err) = recorder.command(self.seq, t_ms, command, ok, elapsed_ms) {
                eprintln!("[playback] recording failed: {err}");
                self.recorder = None;
            }
        }
        completed
    }
}

fn trace_observation(obs: &Observation, reading: Reading) {
    trace(&format!(
        "observation source={:?} session_id={:?} status={:?} position_ms={:?} last_updated_ms={:?} playback_rate={:?} t_mono_ms={:.3} anchor_ms={:.3} est_ms={:.3} running={} decision={}",
        obs.source, obs.session_id, obs.status,
        obs.position_ms.is_finite().then_some(obs.position_ms),
        obs.last_updated_ms, obs.playback_rate, obs.t_mono_ms, reading.anchor_ms,
        reading.est_ms, reading.running, reading.name().as_deref().unwrap_or("absent")
    ));
}

enum PlaybackCli {
    Gui(Option<String>),
    Done,
}

fn playback_cli(args: &[String]) -> Result<PlaybackCli, String> {
    let replay = args.iter().any(|arg| arg == "--replay-playback");
    let record = args.iter().any(|arg| arg == "--record-playback");
    if replay && record {
        return Err("choose one playback mode".into());
    }
    let value = |flag: &str| {
        arg_value(args, flag)
            .filter(|value| !value.starts_with("--"))
            .ok_or_else(|| format!("missing value for {flag}"))
    };
    if replay {
        use std::io::Write;
        let input =
            std::fs::read_to_string(value("--replay-playback")?).map_err(|err| err.to_string())?;
        let first = record::replay(&input)?;
        let second = record::replay(&input)?;
        if first.output != second.output {
            return Err("DIVERGENT: repeat replay produced different bytes".into());
        }
        if args.iter().any(|arg| arg == "--out") {
            std::fs::write(value("--out")?, &first.output).map_err(|err| err.to_string())?;
        } else {
            std::io::stdout()
                .lock()
                .write_all(first.output.as_bytes())
                .map_err(|err| err.to_string())?;
        }
        match first.comparison {
            Some(Ok(())) => eprintln!("MATCH"),
            Some(Err(seq)) => return Err(format!("DIVERGED at seq {seq}")),
            None => {}
        }
        Ok(PlaybackCli::Done)
    } else if record {
        let path = value("--record-playback")?;
        if !args.iter().any(|arg| arg == "--duration") {
            return Ok(PlaybackCli::Gui(Some(path)));
        }
        let secs = value("--duration")?
            .parse::<f64>()
            .map_err(|_| "invalid --duration")?;
        let duration = Duration::try_from_secs_f64(secs).map_err(|_| "invalid --duration")?;
        record_headless(&path, duration)?;
        Ok(PlaybackCli::Done)
    } else {
        Ok(PlaybackCli::Gui(None))
    }
}

fn open_recorder(path: &str) -> Result<Recorder, String> {
    Recorder::open(path, build_info::BUILD_ID, POLL_MS).map_err(|err| format!("{path}: {err}"))
}

fn record_headless(path: &str, duration: Duration) -> Result<(), String> {
    let mut recorder = open_recorder(path)?;
    let mut source = smtc::SmtcSource::new();
    let start = Instant::now();
    let clock = RealClock::new(start);
    let mut position_clock = PositionClock::new(start);
    let tracing = std::env::var_os("ISLAND_TRACE").is_some();
    let period = Duration::from_millis(POLL_MS.into());
    let mut seq = 0;
    let mut next = Duration::ZERO;
    while clock.now_ms() < duration.as_secs_f64() * 1000.0 {
        let at = Instant::now();
        let (snap, mut obs) = source.observe();
        seq += 1;
        obs.seq = seq;
        obs.t_mono_ms = clock.at_ms(at);
        let reading = Reading::take(&mut position_clock, &snap, clock.base(), at, seq == 1);
        if tracing {
            trace_observation(&obs, reading);
        }
        recorder
            .poll(&obs, reading)
            .map_err(|err| format!("{path}: {err}"))?;
        next = (next + period).max(start.elapsed());
        std::thread::sleep(next.min(duration).saturating_sub(start.elapsed()));
    }
    Ok(())
}

fn main() {
    let _ = TRACE_START.set(Instant::now());
    let args: Vec<String> = std::env::args().skip(1).collect();
    let record_path = match playback_cli(&args) {
        Ok(PlaybackCli::Gui(path)) => path,
        Ok(PlaybackCli::Done) => return,
        Err(err) => {
            eprintln!("[playback] {err}");
            std::process::exit(1);
        }
    };
    let selftest = args.iter().any(|a| a == "--selftest");
    // Selftest uses the fixed source so measurements are reproducible, unless
    // --live asks for the real player: same phases, real data, which is the only
    // way to see the bar and the lyric line move against actual playback.
    let live = args.iter().any(|a| a == "--live");
    let demo = !live && (selftest || args.iter().any(|a| a == "--demo"));
    let hold_ms: u64 = arg_value(&args, "--hold")
        .and_then(|v| v.parse().ok())
        .unwrap_or(if selftest { 700 } else { 0 });
    let idle_ms: Option<u32> = arg_value(&args, "--idle").and_then(|v| v.parse().ok());
    let probe_ms: Option<u32> = arg_value(&args, "--probe").and_then(|v| v.parse().ok());
    let lyric_offset = arg_value(&args, "--lyric-offset")
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or_else(lyric_offset_from_env);
    let script = match arg_value(&args, "--lyric-script") {
        Some(v) => lyrics::Script::parse(&v),
        None => script_from_env(),
    };
    let sidecar = arg_value(&args, "--lyrics-file").and_then(|p| {
        let parsed = lyrics::parse_file(std::path::Path::new(&p));
        if parsed.is_none() {
            eprintln!("[island] no lyrics in {p}");
        }
        parsed
    });

    // Answers and exits for --version, --build-id and --diagnostics: no window,
    // no mutex, nothing to clean up.
    if build_info::cli(&args) {
        return;
    }

    trace(&format!(
        "build {} in {}",
        build_info::BUILD_ID,
        build_info::PROFILE
    ));

    let t_start = Instant::now();
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    // Every session Windows knows about, with its state and timeline: the only
    // way to tell a live session from one that was reaped while its audio kept
    // playing. A browser that goes stale here is the bug the island's own clock
    // exists to survive.
    if args.iter().any(|a| a == "--sessions") {
        for line in smtc::SmtcSource::new().dump_sessions() {
            println!("[sessions] {line}");
        }
        return;
    }

    // One-shot diagnostic: report what the source sees and exit. Useful for
    // checking the SMTC handshake without a window on screen.
    if args.iter().any(|a| a == "--print-track") {
        let mut source = make_source(demo);
        // Sampling playback over a few seconds is the only way to see whether
        // the clock actually moves in this player: the island advancing is not
        // the same claim as Windows reporting an advance.
        if let Some(secs) = arg_value(&args, "--follow").and_then(|v| v.parse::<u64>().ok()) {
            let t0 = Instant::now();
            let mut previous: Option<f64> = None;
            while t0.elapsed() < Duration::from_secs(secs) {
                let s = source.snapshot();
                let delta = previous.map(|p| s.position_ms - p);
                previous = Some(s.position_ms);
                println!(
                    "[follow] t={:.0}ms state={:?} pos={:.0}ms dpos={:.0}ms",
                    t0.elapsed().as_secs_f64() * 1000.0,
                    s.state,
                    s.position_ms,
                    delta.unwrap_or(0.0),
                );
                std::thread::sleep(Duration::from_millis(500));
            }
            return;
        }
        let snap = source.snapshot();
        println!(
            "[track] source={} state={:?} pos={:.0}ms",
            source.name(),
            snap.state,
            snap.position_ms
        );
        match snap.track.as_ref() {
            Some(t) => println!(
                "[track] title={:?} artist={:?} album={:?} dur={:.0}ms origin={:?}",
                t.title, t.artist, t.album, t.duration_ms, snap.source
            ),
            None => println!("[track] no track (nothing playing, or no session)"),
        }
        match source.artwork() {
            Some(a) => println!(
                "[track] art=ok {}x{} bytes={}",
                a.width,
                a.height,
                a.pixels.len() * 4
            ),
            None => println!("[track] art=none (no thumbnail, or it failed to decode)"),
        }
        let detail = source.diagnose();
        if !detail.is_empty() {
            println!("[track] {detail}");
        }
        return;
    }

    // The login entry is a single per-user registry value, so it can be set or
    // cleared from a script without ever showing a window.
    if let Some(mode) = arg_value(&args, "--autostart") {
        let on = !matches!(mode.as_str(), "off" | "no" | "0");
        let exe = exe_path();
        if autostart::set(&exe, on) {
            println!(
                "[island] start with Windows: {} ({exe})",
                if on { "on" } else { "off" }
            );
        } else {
            eprintln!("[island] could not update the login entry");
            std::process::exit(1);
        }
        return;
    }

    // One-shot diagnostic for the lyrics pipeline: fetch, parse and print the
    // first line without opening a window.
    //
    // `--lyrics-for "artist|title|seconds|album"` asks about a track that is not
    // playing. It exists because the interesting failures here are *matching*
    // failures — the wrong recording, the right one in the wrong script, or the
    // right song in the wrong language — and they cannot be reproduced by
    // waiting for a particular song to come on.
    if let Some(spec) = arg_value(&args, "--lyrics-for") {
        let parts: Vec<&str> = spec.split('|').map(str::trim).collect();
        let query = lyrics::Query {
            tag: String::new(),
            artist: parts.first().copied().unwrap_or_default().to_string(),
            title: parts.get(1).copied().unwrap_or_default().to_string(),
            album: parts.get(3).copied().unwrap_or_default().to_string(),
            duration_ms: parts
                .get(2)
                .and_then(|d| d.parse::<f64>().ok())
                .unwrap_or(0.0)
                * 1000.0,
            script,
            refresh: args.iter().any(|a| a == "--lyrics-refresh"),
            generation: 0,
        };
        // Import a hand-corrected document for exactly this track, then exit.
        if let Some(from) = arg_value(&args, "--lyrics-import") {
            match lyrics::import_correction(&query, std::path::Path::new(&from)) {
                Some(path) => println!("[lyrics] imported into {}", path.display()),
                None => {
                    eprintln!("[lyrics] could not import {from}");
                    std::process::exit(1);
                }
            }
            return;
        }
        match lyrics::probe(&query) {
            Some(l) => println!(
                "[lyrics] ok lines={} timing={} first={:?}",
                l.lines.len(),
                l.timing.label(),
                l.lines.first().map(|x| x.text.as_str()).unwrap_or("")
            ),
            None => println!("[lyrics] none"),
        }
        return;
    }

    // The same diagnostic against whatever is actually playing.
    if args.iter().any(|a| a == "--lyrics") {
        let mut source = make_source(demo);
        let snap = source.snapshot();
        let Some(t) = snap.track.as_ref() else {
            println!("[lyrics] no track");
            return;
        };
        let query = lyrics::Query {
            tag: String::new(),
            artist: t.artist.clone(),
            title: t.title.clone(),
            album: t.album.clone(),
            duration_ms: t.duration_ms,
            script,
            refresh: args.iter().any(|a| a == "--lyrics-refresh"),
            generation: 0,
        };
        // Import a hand-corrected document for the playing track, then exit.
        if let Some(from) = arg_value(&args, "--lyrics-import") {
            match lyrics::import_correction(&query, std::path::Path::new(&from)) {
                Some(path) => println!("[lyrics] imported into {}", path.display()),
                None => {
                    eprintln!("[lyrics] could not import {from}");
                    std::process::exit(1);
                }
            }
            return;
        }
        match lyrics::probe(&query) {
            Some(l) => println!(
                "[lyrics] ok lines={} timing={} first={:?}",
                l.lines.len(),
                l.timing.label(),
                l.lines.first().map(|x| x.text.as_str()).unwrap_or("")
            ),
            None => println!("[lyrics] none"),
        }
        return;
    }

    // `Local\` scopes the mutex to this login session, which is what a
    // per-user desktop widget wants.
    let Some(_instance) = SingleInstance::acquire(r"Local\island.single_instance") else {
        eprintln!("[island] already running - close the existing instance first");
        return;
    };

    let class_island = wide("island_window");
    let class_sensor = wide("island_sensor");
    let title = wide("island");

    unsafe {
        let hinstance: HINSTANCE = GetModuleHandleW(ptr::null());
        for name in [&class_island, &class_sensor] {
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(wndproc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: ptr::null_mut(),
                hCursor: LoadCursorW(ptr::null_mut(), IDC_ARROW),
                hbrBackground: ptr::null_mut(),
                lpszMenuName: ptr::null(),
                lpszClassName: name.as_ptr(),
            };
            if RegisterClassW(&wc) == 0 {
                eprintln!("RegisterClassW failed");
                std::process::exit(1);
            }
        }

        let (sw, sh) = screen_size();
        let sensor_w = SENSOR_W.min(sw / 2);
        let sensor_x = (sw - sensor_w) / 2;

        let ex_style = WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
        let (w, h) = layout::window_size(0.0);
        let win_w = w.ceil() as i32 + MARGIN * 2;
        let win_h = h.ceil() as i32 + MARGIN * 2;

        // Both windows get the same App pointer during creation; the island is
        // patched into the struct once its HWND exists.
        let recorder = record_path.map(|path| {
            open_recorder(&path).unwrap_or_else(|err| {
                eprintln!("[playback] {err}");
                std::process::exit(1);
            })
        });
        let app = Box::into_raw(Box::new(App::new(
            ptr::null_mut(),
            ptr::null_mut(),
            (sensor_x, 0, sensor_w, SENSOR_H),
            Options {
                selftest,
                demo,
                hold: Duration::from_millis(hold_ms),
                idle_ms,
                probe_ms,
                sidecar,
                lyric_offset,
                script,
            },
            t_start,
            recorder,
        )));

        let hwnd_sensor = CreateWindowExW(
            ex_style,
            class_sensor.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            sensor_x,
            0,
            sensor_w,
            SENSOR_H,
            ptr::null_mut(),
            ptr::null_mut(),
            hinstance,
            app as *const c_void,
        );
        let hwnd_island = CreateWindowExW(
            ex_style,
            class_island.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            (sw - win_w) / 2,
            -MARGIN,
            win_w,
            win_h,
            ptr::null_mut(),
            ptr::null_mut(),
            hinstance,
            app as *const c_void,
        );
        // Fullscreen motion surface: same class and wndproc, but activatable
        // (it needs Esc) and hidden until the expanded lyric band is clicked.
        // No layered style: it is opaque and paints through GDI.
        let hwnd_full = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            class_island.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            sw,
            sh,
            ptr::null_mut(),
            ptr::null_mut(),
            hinstance,
            app as *const c_void,
        );
        if hwnd_island.is_null() || hwnd_sensor.is_null() || hwnd_full.is_null() {
            eprintln!("CreateWindowExW failed");
            std::process::exit(1);
        }
        (*app).hwnd_island = hwnd_island;
        (*app).hwnd_sensor = hwnd_sensor;
        (*app).hwnd_full = hwnd_full;
        // From now on a finished lyric lookup can wake the UI thread.
        (*app)
            .wake_hwnd
            .store(hwnd_island as isize, Ordering::Release);
        // The DPI is only knowable once there is a window, and the first paint
        // has to happen at the right scale or the card resizes on its first
        // frame. `App::new` cannot do this: it runs before `CreateWindowExW`.
        (*app).scale = window_scale(hwnd_island);

        // Sensor: alpha 1/255 — invisible to the eye, still hit-testable, so it
        // generates real mouse events without polling for the cursor.
        SetLayeredWindowAttributes(hwnd_sensor, 0, 1, LWA_ALPHA);
        SetWindowPos(
            hwnd_sensor,
            HWND_TOPMOST,
            sensor_x,
            0,
            sensor_w,
            SENSOR_H,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );

        // Island starts revealed so the app is discoverable, then fades away.
        ShowWindow(hwnd_island, SW_SHOWNOACTIVATE);
        SetWindowPos(
            hwnd_island,
            HWND_TOPMOST,
            (sw - win_w) / 2,
            -MARGIN,
            win_w,
            win_h,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        SetTimer(hwnd_island, TIMER_ANIM, FRAME_MS, None);
        // The island starts visible and only hides itself if the pointer is
        // away, so following playback starts here as well as on a later hover.
        // Without this a card that begins open shows its first reading forever.
        SetTimer(hwnd_island, TIMER_POLL, POLL_MS, None);
        if !selftest {
            SetTimer(hwnd_island, TIMER_WATCH, WATCH_MS, None);
        }

        // Hotkey fallback. Failure is not fatal — another app may already own
        // Ctrl+Alt+Space — but it must be visible, not silent.
        let hotkey_ok = RegisterHotKey(
            hwnd_island,
            HOTKEY_ID,
            MOD_CONTROL | MOD_ALT,
            VK_SPACE as u32,
        );
        if hotkey_ok == 0 {
            eprintln!(
                "[m0] warn: Ctrl+Alt+Space is already registered by another app; use the sensor"
            );
        } else {
            println!("[m0] hotkey Ctrl+Alt+Space registered");
        }

        if !selftest {
            match tray::add(hwnd_island, tray::TRAY_ID, "island - music, kept small") {
                Some(icon) => {
                    (*app).tray_icon = Some(icon);
                    println!("[m0] tray icon ready (right click for the menu)");
                }
                None => eprintln!("[m0] warn: no tray icon; the hotkey still works"),
            }
        }

        // Warm the shader cache on a background thread while the island is on
        // screen: D3DCompile takes seconds on the liquid shader, and doing it
        // here is what keeps the first fullscreen open from paying for it.
        // Skipped when this process would never start the D3D presenter.
        if want_d3d(fullscreen::reduced_motion(), false, force_gdi()) {
            // The active theme compiles first: the first fullscreen open shows
            // it, and the other eleven warm behind it.
            let active = (*app).theme;
            if let Err(err) = std::thread::Builder::new()
                .name("shader-warm".into())
                .spawn(move || d3d::prewarm_shaders(active))
            {
                eprintln!("[m0] warn: shader prewarm thread: {err}");
            }
        }

        if let Some(ms) = (*app).probe_ms {
            // One measured run of the shipped paint path, then exit like the
            // other reporting modes. No timers fire while it sleeps, so it
            // reports exactly what `frame()` produced.
            (*app).run_probe(ms);
            std::process::exit(0);
        }

        // Design aid: open the motion surface immediately instead of clicking
        // the band. Same path as the real gesture, so it exercises the window,
        // the paint and the Esc registration without a player.
        if args.iter().any(|a| a == "--fullscreen-preview") {
            (*app).open_fullscreen();
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_player() -> App {
        let mut app = App::new(
            ptr::null_mut(),
            ptr::null_mut(),
            (0, 0, 0, 0),
            Options {
                selftest: false,
                demo: true,
                hold: Duration::ZERO,
                idle_ms: None,
                probe_ms: None,
                sidecar: None,
                lyric_offset: 0.,
                script: Default::default(),
            },
            Instant::now(),
            None,
        );
        app.lyric = None;
        app
    }

    #[test]
    fn plain_lyrics_get_a_readable_band_without_changing_the_source() {
        let mut app = test_player();
        app.snap.track.as_mut().unwrap().duration_ms = 8000.;
        app.lyrics = Some(island_core::lrc::Lyrics::plain("one\ntwo"));
        app.prepare_reading();
        let copy = &app.reading.as_ref().unwrap().2;
        assert_eq!(lyric_at(copy, 4000).unwrap().index, 1);
        assert!(!app.lyrics.as_ref().unwrap().is_synced());
        app.lyrics = None;
        app.prepare_reading();
        assert!(app.reading.is_none());
    }
    #[test]
    fn repeated_skips_returns_disconnects_and_retries_keep_current_lyrics() {
        let mut app = test_player();
        let mut track = app.snap.track.clone().unwrap();
        let (tx, requests) = std::sync::mpsc::channel();
        let (replies, rx) = std::sync::mpsc::channel();
        app.lyrics_tx = tx;
        app.lyrics_rx = rx;
        let send = |q: lyrics::Query, outcome| {
            replies
                .send(lyrics::Fetched {
                    tag: q.tag,
                    generation: q.generation,
                    lyrics: (outcome == lyrics::Outcome::Found).then(demo_lyrics),
                    outcome,
                })
                .unwrap()
        };
        for i in 0..40 {
            track.title = format!("song {i}");
            app.snap.track = Some(track.clone());
            app.sync_lyrics();
            let q = requests.try_recv().unwrap();
            if i % 5 == 0 {
                send(q, lyrics::Outcome::Failed);
                app.sync_lyrics();
                app.sync_lyrics();
                assert!(requests.try_recv().is_err());
                app.retry_at = Some(Instant::now());
                app.sync_lyrics();
                send(requests.try_recv().unwrap(), lyrics::Outcome::Found);
            } else {
                send(q, lyrics::Outcome::Found);
            }
            app.sync_lyrics();
            assert!(app.lyrics.is_some());
            app.snap.track.as_mut().unwrap().title.push('B');
            app.sync_lyrics();
            let skipped = requests.try_recv().unwrap();
            if i % 3 == 0 {
                app.snap.track = None;
                app.sync_lyrics();
            }
            app.snap.track = Some(track.clone());
            app.sync_lyrics();
            // The earlier document for this track is still in memory, so it is
            // restored at once and the skipped request is retired instead of a
            // new one being queued.
            let returned = requests.try_recv().ok();
            assert_ne!(
                app.latest_request.load(Ordering::Acquire),
                skipped.generation
            );
            send(skipped, lyrics::Outcome::Found);
            app.sync_lyrics();
            match returned {
                Some(returned) => {
                    // A queued request clears the band until it answers.
                    assert!(app.lyrics.is_none());
                    send(returned, lyrics::Outcome::Found);
                    app.sync_lyrics();
                }
                None => {
                    // Memory-served: the stale reply could not replace it.
                    assert!(app.lyrics.is_some());
                }
            }
            assert!(app.lyrics.is_some());
        }
        app.snap.track.as_mut().unwrap().title.push('D');
        app.sync_lyrics();
        let old_worker = app.latest_request.clone();
        app.pending_since = Instant::now() - Duration::from_secs(36);
        app.sync_lyrics();
        assert_eq!(old_worker.load(Ordering::Acquire), 0);
        assert!(app.lyrics_pending.is_empty() && app.retry_at.is_some());
        drop(requests);
        app.lyrics_tx = std::sync::mpsc::channel().0;
        app.snap.track.as_mut().unwrap().title.push('C');
        app.sync_lyrics();
        assert!(app.lyrics_pending.is_empty() && app.retry_at.is_some());
    }

    fn scene<'a>(expand: f32, lyric: Option<layout::LyricView<'a>>) -> Scene<'a> {
        Scene {
            expand,
            shown: 1.0,
            title: "Basement Sessions",
            artist: "Karriem Riggins",
            progress: 0.38,
            position_ms: 71_000.0,
            duration_ms: 189_000.0,
            meter: [0.4, 0.85, 0.25],
            playing: true,
            lyric,
        }
    }

    /// The canvas the shell must allocate for a given morph progress.
    fn canvas(expand: f32) -> (u32, u32) {
        let (sw, sh) = layout::window_size(expand);
        (
            sw.ceil() as u32 + MARGIN as u32 * 2,
            sh.ceil() as u32 + MARGIN as u32 * 2,
        )
    }

    /// `compose_frame` at 100 % scale with a one-shot renderer: what these tests
    /// have always exercised. The app path is the same function with a cached
    /// renderer and the window's real DPI.
    fn draw_frame(
        buf: &mut [u32],
        w: u32,
        h: u32,
        scene: &Scene<'_>,
        raster: &mut text::TextRaster,
        cover: Option<&island_core::Artwork>,
    ) {
        let mut renderer = render::Renderer::new();
        compose_frame(
            buf,
            render::Surface::new(w, h, MARGIN as f32, 1.0),
            scene,
            raster,
            &mut renderer,
            cover,
            &island_core::theme::light(),
        );
    }

    /// Pixels dark enough to be text rather than the near-white body.
    fn dark_pixels(buf: &[u32], y0: u32, y1: u32, w: u32) -> usize {
        let mut n = 0;
        for y in y0..y1 {
            for x in 0..w {
                let p = buf[(y * w + x) as usize];
                let a = p >> 24;
                let r = (p >> 16) & 0xFF;
                if a == 255 && r < 128 {
                    n += 1;
                }
            }
        }
        n
    }

    /// Width of the painted scrub fill, measured on the composed frame.
    fn bar_fill_width(buf: &[u32], w: u32, expand: f32) -> u32 {
        let (sw, sh) = layout::window_size(expand);
        let track = layout::scrub_track(sw, sh);
        let y = MARGIN as u32 + track.y.round() as u32 + 1;
        (0..w)
            .filter(|x| {
                let p = buf[(y * w + x) as usize];
                let a = p >> 24;
                let r = (p >> 16) & 0xFF;
                let b = p & 0xFF;
                a == 255 && b > 180 && r < 120
            })
            .max()
            .map_or(0, |x| x + 1)
    }

    /// Compose two frames a few seconds of playback apart and require the
    /// visible fill to have grown. `from_ms` is where the track stands at the
    /// first frame, so a caller can model ordinary playback or a fresh seek.
    fn assert_bar_advances_from(from_ms: f64) {
        let duration_ms = 200_000.0;
        let after_ms = 20_000.0;
        let mut raster = text::TextRaster::new();
        let (w, h) = canvas(1.0);
        let scene_at = |at_ms: f64| Scene {
            expand: 1.0,
            shown: 1.0,
            title: "Basement Sessions",
            artist: "Karriem Riggins",
            progress: (at_ms / duration_ms) as f32,
            position_ms: at_ms,
            duration_ms,
            meter: [0.5; 3],
            playing: true,
            lyric: None,
        };
        let mut buf = vec![0u32; (w * h) as usize];
        draw_frame(&mut buf, w, h, &scene_at(from_ms), &mut raster, None);
        let first = bar_fill_width(&buf, w, 1.0);
        draw_frame(
            &mut buf,
            w,
            h,
            &scene_at(from_ms + after_ms),
            &mut raster,
            None,
        );
        let second = bar_fill_width(&buf, w, 1.0);
        assert!(first > 0, "the bar must be drawn at {from_ms} ms");
        assert!(
            second > first,
            "the fill must advance: {first} px at {from_ms} ms, {second} px at {} ms",
            from_ms + after_ms
        );
    }

    /// The bar must be painted further along as playback continues. It was
    /// frozen in both directions before: the clock trusted a timeline a browser
    /// never republishes, and nothing repainted once the card had settled.
    #[test]
    fn the_bar_advances_across_frames() {
        assert_bar_advances_from(0.0);
    }

    /// A seek lands the bar where it was clicked and keeps it moving from
    /// there. The clock is driven directly here, because `seek_to` needs a
    /// live window to jump: what matters is that the jump is adopted and then
    /// keeps advancing, which is what the reported bug was missing.
    #[test]
    fn a_seek_lands_and_keeps_moving() {
        let t0 = Instant::now();
        let mut clock = PositionClock::new(t0);
        let mut snap = DemoSource::new().snapshot();
        assert!(
            matches!(snap.state, island_core::playback::PlaybackState::Playing),
            "the demo source plays, so the clock must advance"
        );
        clock.anchor(&snap, t0);
        let duration = snap.track.as_ref().expect("a demo track").duration_ms;

        // A second in, the bar has moved on its own.
        let natural = clock.progress(t0 + Duration::from_secs(1), duration);
        assert!(natural > 0.0, "the bar must advance while playing");

        // Then a click at 60 % of the track.
        let target = duration * 0.6;
        clock.jump(target, t0, true);
        snap.position_ms = target;
        let landed = clock.progress(t0, duration);
        assert!(
            (landed - 0.6).abs() < 0.005,
            "the bar must land on the seek, got {landed}"
        );

        // And it must keep moving from the new position, not freeze there.
        let later = clock.progress(t0 + Duration::from_secs(2), duration);
        assert!(
            later > landed,
            "the bar must move on after a seek: {landed} then {later}"
        );
    }

    /// The guard itself: the same name cannot be acquired twice, and releasing
    /// it makes the name available again.
    #[test]
    fn a_second_instance_is_refused() {
        let name = r"Local\island.test_instance";
        let first = SingleInstance::acquire(name).expect("first acquire should succeed");
        assert!(
            SingleInstance::acquire(name).is_none(),
            "a second acquire on the same name must be refused"
        );
        drop(first);
        assert!(
            SingleInstance::acquire(name).is_some(),
            "the name should be free again once released"
        );
    }

    /// A composed frame owns the whole surface: pixels the new frame does not
    /// draw must go transparent, not keep whatever the last frame left there.
    #[test]
    fn composing_clears_stale_pixels() {
        let mut raster = text::TextRaster::new();
        let mut buf = vec![0xFF12_3456; 792 * 200]; // stale magenta everywhere
        let s = Scene {
            expand: 0.0,
            shown: 1.0,
            title: "t",
            artist: "a",
            progress: 0.0,
            position_ms: 0.0,
            duration_ms: 0.0,
            meter: [0.0; 3],
            playing: false,
            lyric: None,
        };
        draw_frame(&mut buf, 792, 200, &s, &mut raster, None);
        // Top-left is outside the pill: it must be cleared, not left stale.
        assert_eq!(buf[0], 0, "stale pixels must be cleared each frame");
        assert!(buf.iter().all(|p| p >> 24 <= 0xFF));
    }

    /// The card shows the line being sung, the one coming up, and how far
    /// through the current line playback is.
    #[test]
    fn the_card_picks_the_line_being_sung() {
        let lyrics =
            island_core::lrc::Lyrics::parse_lrc("[00:01.00]one\n[00:10.00]two\n[00:20.00]three")
                .expect("timed lyrics");
        let at = lyric_at(&lyrics, 11_500).expect("a line is playing");
        assert_eq!(lyrics.lines[at.index].text, "two");
        assert_eq!(
            at.next.map(|i| lyrics.lines[i].text.as_str()),
            Some("three")
        );
        // "two" runs 10s → 20s, so 11.5s is 1.5s into a 10s line.
        assert!(
            (at.fill - 1_500.0 / 10_000.0).abs() < 1e-3,
            "line-only lyrics sweep the line, got {}",
            at.fill
        );

        // Genuine word timings do sweep, and only up to the word being sung.
        let mut worded = island_core::lrc::Lyrics::parse_lrc("[00:01.00]one two\n[00:05.00]next")
            .expect("timed lyrics");
        worded.timing = island_core::lrc::TimingQuality::WordSync;
        worded.words = vec![
            vec![
                island_core::lrc::Word {
                    at_ms: 1_000,
                    text: "one ".into(),
                },
                island_core::lrc::Word {
                    at_ms: 3_000,
                    text: "two".into(),
                },
            ],
            Vec::new(),
        ];
        let mid = lyric_at(&worded, 2_000).expect("a line is playing");
        assert!(
            mid.fill > 0.0 && mid.fill < 1.0,
            "halfway through the first word should be a partial fill, got {}",
            mid.fill
        );

        // Before the first timestamp, and for untimed lyrics, nothing shows.
        assert!(lyric_at(&lyrics, 0).is_none());
        let plain = island_core::lrc::Lyrics::plain("a\nb");
        assert!(
            lyric_at(&plain, 5_000).is_none(),
            "untimed lyrics have no position"
        );
    }

    /// The timing button is only live where it can actually switch planes:
    /// line/estimated timing with synthesis, never words, plain or no document.
    #[test]
    fn the_timing_toggle_is_offered_only_when_it_can_switch() {
        use island_core::lrc::TimingQuality;
        assert!(timing_toggle_available(Some(TimingQuality::LineSync), true));
        assert!(timing_toggle_available(
            Some(TimingQuality::Estimated),
            true
        ));
        assert!(!timing_toggle_available(
            Some(TimingQuality::LineSync),
            false
        ));
        assert!(!timing_toggle_available(
            Some(TimingQuality::WordSync),
            true
        ));
        assert!(!timing_toggle_available(Some(TimingQuality::Plain), true));
        assert!(!timing_toggle_available(None, true));
    }

    /// The same title and artist at two lengths are two different lyric
    /// questions; a reply for one must not be shown for the other.
    #[test]
    fn the_same_song_at_two_lengths_is_two_lyric_questions() {
        let track = |duration_ms| island_core::playback::Track {
            title: "I Think They Call This Love".into(),
            artist: "Elliot James Reay".into(),
            album: "I Think They Call This Love".into(),
            duration_ms,
            has_art: false,
        };
        assert_ne!(lyrics_tag(&track(193_000.0)), lyrics_tag(&track(220_000.0)));
        assert_eq!(
            lyrics_tag(&track(193_000.0)),
            lyrics_tag(&track(193_400.0)),
            "sub-second jitter is the same recording"
        );
    }

    /// Ink inside a card-local rect, in buffer coordinates.
    fn ink_in(buf: &[u32], w: u32, rect: island_core::geometry::Rect) -> usize {
        let m = MARGIN as f32;
        let h = (buf.len() as u32) / w;
        let x0 = (rect.x + m).max(0.0) as u32;
        let x1 = (rect.x + rect.w + m).min(w as f32) as u32;
        let y0 = (rect.y + m).max(0.0) as u32;
        let y1 = (rect.y + rect.h + m).min(h as f32) as u32;
        let mut n = 0;
        for y in y0..y1 {
            for x in x0..x1 {
                let p = buf[(y * w + x) as usize];
                if (p >> 24) == 255 && ((p >> 16) & 0xFF) < 170 {
                    n += 1;
                }
            }
        }
        n
    }

    /// The clock is what makes the scrub bar read as progress: both ends of
    /// the row must carry real glyphs, and neither when the length is unknown.
    #[test]
    fn the_open_card_shows_the_track_clock() {
        let (w, h) = canvas(1.0);
        let mut raster = text::TextRaster::new();
        let lyric = layout::LyricView {
            text: "a line of lyric",
            next: None,
            fill: 0.3,
        };
        let mut buf = vec![0u32; (w * h) as usize];
        draw_frame(&mut buf, w, h, &scene(1.0, Some(lyric)), &mut raster, None);

        let (elapsed, total) = layout::scrub_labels(layout::BAR_W, layout::BAR_H);
        let left = ink_in(&buf, w, elapsed);
        let right = ink_in(&buf, w, total);
        assert!(left > 15, "elapsed time is not legible: {left} ink px");
        assert!(right > 15, "total time is not legible: {right} ink px");

        // An unknown length shows no clock at all rather than a false 0:00.
        let mut unknown = scene(1.0, Some(lyric));
        unknown.duration_ms = 0.0;
        let mut blank = vec![0u32; (w * h) as usize];
        draw_frame(&mut blank, w, h, &unknown, &mut raster, None);
        assert_eq!(ink_in(&blank, w, elapsed), 0);
        assert_eq!(ink_in(&blank, w, total), 0);
    }

    /// Dragging the scrub bar must map pixels to the right moment, and must
    /// clamp instead of seeking outside the track.
    #[test]
    fn scrub_clicks_map_to_the_right_moment() {
        let track = layout::scrub_track(760.0, layout::BAR_H);
        let dur = 200_000.0;

        assert_eq!(scrub_target_ms(track, track.x, dur), Some(0.0));
        assert_eq!(scrub_target_ms(track, track.right(), dur), Some(dur));
        let mid = scrub_target_ms(track, track.mid_x(), dur).unwrap();
        assert!(
            (mid - dur / 2.0).abs() < 1.0,
            "midpoint should be half, got {mid}"
        );

        // Dragging past either end clamps rather than seeking out of range.
        assert_eq!(scrub_target_ms(track, track.x - 500.0, dur), Some(0.0));
        assert_eq!(
            scrub_target_ms(track, track.right() + 500.0, dur),
            Some(dur)
        );
        // A track of unknown length cannot be seeked, and neither can a void.
        assert_eq!(scrub_target_ms(track, track.mid_x(), 0.0), None);
        assert_eq!(
            scrub_target_ms(island_core::Rect::default(), 10.0, dur),
            None
        );
    }

    /// The fullscreen gesture is the lyric band, and only when the card is
    /// actually open with something to animate.
    #[test]
    fn the_lyric_band_is_the_way_into_fullscreen() {
        let region = layout::lyric_region(layout::BAR_W, layout::BAR_H);
        let (x, y) = (region.mid_x(), region.mid_y());
        assert!(fullscreen_hit(true, 1.0, true, x, y));
        assert!(
            !fullscreen_hit(false, 1.0, true, x, y),
            "a collapsed card has no band"
        );
        assert!(
            !fullscreen_hit(true, 0.5, true, x, y),
            "the band only exists once the card is open"
        );
        assert!(
            !fullscreen_hit(true, 1.0, false, x, y),
            "nothing to animate without lyrics"
        );
        assert!(
            !fullscreen_hit(true, 1.0, true, 4.0, 4.0),
            "clicks outside the band still toggle the card"
        );
    }

    /// The click map must agree with the drawn buttons, and must not react at
    /// all while the bar is closed.
    #[test]
    fn transport_clicks_land_on_the_drawn_buttons() {
        let playing = true;
        let buttons = layout::transport_buttons(1.0, playing);
        assert_eq!(buttons.len(), 3);

        for b in &buttons {
            let hit = transport_hit(1.0, playing, b.rect.mid_x(), b.rect.mid_y());
            assert_eq!(hit, Some(b.icon), "centre of {:?} should hit it", b.icon);
        }
        // The central glyph reflects playback state.
        assert_eq!(
            transport_hit(1.0, true, buttons[1].rect.mid_x(), buttons[1].rect.mid_y()),
            Some(layout::Icon::Pause)
        );
        assert_eq!(
            transport_hit(1.0, false, buttons[1].rect.mid_x(), buttons[1].rect.mid_y()),
            Some(layout::Icon::Play)
        );

        // Well away from the row, and in the collapsed pill, nothing is hit.
        assert_eq!(transport_hit(1.0, playing, 5.0, 5.0), None);
        assert_eq!(
            transport_hit(
                0.0,
                playing,
                buttons[0].rect.mid_x(),
                buttons[0].rect.mid_y()
            ),
            None
        );
    }

    #[test]
    fn meter_is_flat_when_paused_and_bounded_when_playing() {
        assert_eq!(meter_levels(false, 1.23), [0.12; 3]);
        for i in 0..200 {
            let t = i as f32 * 0.037;
            for v in meter_levels(true, t) {
                assert!((0.08..=1.0).contains(&v), "meter level out of range: {v}");
            }
        }
    }

    /// A lyric line changes on a timestamp, so the presentation tick is the
    /// quantisation error on it. Open, it must be the fast one.
    #[test]
    fn the_lyric_band_presents_twice_as_often_as_the_pill() {
        assert_eq!(present_interval(0.0), PRESENT_MS);
        assert_eq!(present_interval(1.0), PRESENT_LYRICS_MS);
        assert!(
            present_interval(1.0) * 2 <= present_interval(0.0),
            "the open card must present at least twice as often"
        );
    }

    /// Fullscreen is a motion surface: it keeps the frame tick while it
    /// presents, whatever the camera has settled to. Reduced motion is the one
    /// exception, and only once its word cross-fade is over.
    #[test]
    fn fullscreen_presents_at_the_frame_tick_until_reduced_motion_settles() {
        // The tick is one system tick: 16 ms would round up to two.
        assert_eq!(FRAME_MS, 15);
        // Playing with the camera settled: still the frame tick.
        assert_eq!(
            tick_ms(true, true, false, false, false, 1.0),
            Some(FRAME_MS)
        );
        // Travelling: the frame tick.
        assert_eq!(tick_ms(true, true, true, false, false, 1.0), Some(FRAME_MS));
        // Reduced motion, cross-fade in flight: the frame tick.
        assert_eq!(tick_ms(true, true, true, false, true, 1.0), Some(FRAME_MS));
        // Reduced motion, settled: the band's tick.
        assert_eq!(
            tick_ms(true, true, false, false, true, 1.0),
            Some(PRESENT_LYRICS_MS)
        );
        // The band is untouched.
        assert_eq!(
            tick_ms(false, true, false, false, false, 1.0),
            Some(PRESENT_LYRICS_MS)
        );
        assert_eq!(
            tick_ms(false, true, false, false, false, 0.0),
            Some(PRESENT_MS)
        );
        // Nothing presenting and nothing morphing: no timer at all.
        assert_eq!(tick_ms(true, false, false, false, false, 1.0), None);
        // A window morph always wins.
        assert_eq!(tick_ms(true, false, false, true, true, 1.0), Some(FRAME_MS));
    }

    /// The D3D presenter is only tried when it can mean something: reduced
    /// motion keeps the solid GDI backdrop, a past failure is permanent, and
    /// `ISLAND_FORCE_GDI` is the runtime escape hatch.
    #[test]
    fn the_d3d_presenter_is_skipped_under_reduced_motion_failure_or_force() {
        assert!(want_d3d(false, false, false));
        assert!(!want_d3d(true, false, false), "reduced motion is GDI-only");
        assert!(!want_d3d(false, true, false), "a failure is not retried");
        assert!(!want_d3d(false, false, true), "forced GDI");
    }

    /// The M3 trace gate: a change is logged at once, a steady reading every
    /// 250 ms, and a change is never held back by the heartbeat.
    #[test]
    fn the_lyric_trace_fires_on_change_then_heartbeats() {
        let mut gate = LyricTrace::default();
        assert!(gate.due(3, 3, 1_000));
        assert!(!gate.due(3, 3, 1_100));
        assert!(gate.due(3, 3, 1_250));
        assert!(gate.due(4, 4, 1_300), "a line change is never held back");
        gate.reset();
        assert!(gate.due(4, 4, 1_310), "a reset forgets the last reading");
    }

    /// The render thread and the UI thread trace the same reading for the same
    /// position: the fields come from one shared pure function, and the line
    /// is the M3 format byte for byte.
    #[test]
    fn the_render_thread_traces_the_same_fields_as_the_ui_path() {
        use island_core::motion::{MotionPhase, Track};
        let lyrics =
            island_core::lrc::Lyrics::parse_lrc("[00:01.00]one two three\n[00:05.00]next line\n")
                .unwrap();
        let track = Track::from_lyrics(&lyrics);
        let at = 1_500;
        let phase = track.state(at, true, false);
        let line = phase.index().and_then(|i| track.line(i));
        let (sel, drawn, fill) = lyric_trace_fields(phase, line, Some(&lyrics), at);
        match phase {
            MotionPhase::Active { index, .. } => {
                assert_eq!((sel, drawn), (index, index));
                assert!((fill - lyrics.fill(line.unwrap(), at)).abs() < 1e-6);
                assert_eq!(track.text(drawn, &lyrics), "one");
            }
            other => panic!("expected an active unit, got {other:?}"),
        }
        let text = track.text(drawn, &lyrics);
        let out = lyric_trace_line(
            1_000,
            1_500.0,
            at,
            sel,
            drawn,
            fill,
            lyrics.next_index(line.unwrap()),
            text,
            0.0,
            0.0,
            "word",
            None,
        );
        assert!(
            out.starts_with("lyric t=1000 raw=1500 g=0 r=0 eff=1500 sel=0 drawn=0 fill="),
            "{out}"
        );
        assert!(out.ends_with(" text=\"one\" mode=word"), "{out}");
    }

    /// The language invariant reaches the trace too: the text field carries
    /// the source string unchanged, in whatever script it was written.
    #[test]
    fn the_lyric_trace_keeps_the_text_verbatim() {
        let text = "മോഹം പൂത്തേൻ നെഞ്ചിന്നുള്ളിൽ മഴ പോലെ";
        let out = lyric_trace_line(1, 2.0, 3, 0, 0, 0.5, None, text, 0.0, 0.0, "line", None);
        assert!(out.contains(text), "{out}");
        assert!(out.ends_with(" mode=line"), "{out}");
        // Latin is untouched too, never transliterated into or out of.
        let latin = "Moham Poothen Nenchinnullil Mazha Pole";
        let out = lyric_trace_line(1, 2.0, 3, 0, 0, 0.5, None, latin, 0.0, 0.0, "word", None);
        assert!(out.contains(latin), "{out}");
        assert!(out.ends_with(" mode=word"), "{out}");
        // The teleprompter progress is additive: every existing field and the
        // format string stay exactly as they were.
        let out = lyric_trace_line(
            1,
            2.0,
            3,
            0,
            0,
            0.5,
            None,
            text,
            0.0,
            0.0,
            "line",
            Some(0.42),
        );
        assert!(out.ends_with(" mode=line scroll=0.42"), "{out}");
    }

    #[test]
    fn canvas_matches_the_designed_sizes() {
        // The pill is 200x34 and the bar 760x180, plus the shadow margin.
        assert_eq!(canvas(0.0), (200 + 32, 34 + 32));
        assert_eq!(canvas(1.0), (760 + 32, 180 + 32));
    }

    /// Regression: the first version of the text pass replaced the mask DIB with
    /// a stock 1x1 bitmap on the first font switch, so nothing was drawn at all.
    #[test]
    fn collapsed_pill_draws_title_and_artist() {
        let mut raster = text::TextRaster::new();
        let (w, h) = canvas(0.0);
        let mut buf = vec![0u32; (w * h) as usize];
        draw_frame(&mut buf, w, h, &scene(0.0, None), &mut raster, None);

        let ink = dark_pixels(&buf, 0, h, w);
        assert!(
            ink > 40,
            "expected title and artist ink, found {ink} dark pixels"
        );
    }

    /// The compact island takes the active named theme: Riso (the default) is
    /// dark ink on light paper, Night is the opposite, and a switch repaints.
    #[test]
    fn the_compact_island_uses_the_named_theme() {
        let mut raster = text::TextRaster::new();
        let (w, h) = canvas(0.0);
        let mut compose = |buf: &mut [u32], index: usize| {
            compose_frame(
                buf,
                render::Surface::new(w, h, MARGIN as f32, 1.0),
                &scene(0.0, None),
                &mut raster,
                &mut render::Renderer::new(),
                None,
                &themes::theme(index).island_theme(false),
            );
        };
        // Left of the text column, above the meter lane: pure body.
        let sample = |buf: &[u32]| buf[((h / 2) * w + 50) as usize];
        let mut buf = vec![0u32; (w * h) as usize];
        compose(&mut buf, 0);
        let p = sample(&buf);
        assert!(p >> 24 > 0, "the pill must be painted");
        assert!(
            ((p >> 16) & 0xFF) > 0x80,
            "Riso is a light island at its base, got {:#x}",
            p
        );
        let mut other = vec![0u32; (w * h) as usize];
        compose(&mut other, 1);
        let n = sample(&other);
        assert!(
            ((n >> 16) & 0xFF) < 0x80,
            "Night is a dark island, got {:#x}",
            n
        );
        assert_ne!(buf, other, "a theme switch must change the surface");
    }

    /// A theme switch must reach every surface at once: the compact island's
    /// own state, the published D3D palette and the pixels. Every theme paints
    /// a distinct island, so no index silently reuses another look.
    #[test]
    fn a_theme_switch_reaches_the_compact_island() {
        let mut app = test_player();
        let (w, h) = canvas(0.0);
        let mut raster = text::TextRaster::new();
        let mut frames = Vec::new();
        for index in 0..themes::THEMES.len() {
            app.apply_theme(index);
            assert_eq!(app.theme, index);
            assert_eq!(
                app.d3d_palette,
                themes::THEMES[index].gradient.map(palette::pack),
                "the published palette must follow the theme"
            );
            assert!(
                app.island_theme_key.is_none(),
                "the switch must re-log the island theme"
            );
            assert!(!app.painted && app.dirty, "the switch must force a repaint");

            let mut buf = vec![0u32; (w * h) as usize];
            compose_frame(
                &mut buf,
                render::Surface::new(w, h, MARGIN as f32, 1.0),
                &scene(0.0, None),
                &mut raster,
                &mut render::Renderer::new(),
                None,
                &themes::theme(index).island_theme(false),
            );
            assert!(buf.iter().any(|p| *p != 0), "theme {index} painted nothing");
            frames.push(buf);
        }
        for i in 0..frames.len() {
            for j in (i + 1)..frames.len() {
                assert_ne!(
                    frames[i], frames[j],
                    "themes {i} and {j} paint the same island"
                );
            }
        }
        // The cycle wraps: an out-of-range index is the first theme, never a
        // panic or a stale look.
        app.apply_theme(themes::THEMES.len());
        assert_eq!(app.theme, 0);
    }

    fn solid_art(px: u32) -> island_core::Artwork {
        island_core::Artwork {
            width: 8,
            height: 8,
            pixels: vec![px; 64],
        }
    }

    /// The album-art theme follows the playing song's pixels: a red cover and
    /// a blue one resolve to different themes, and with no cover at all the
    /// named theme's static stops are the fallback.
    #[test]
    fn the_album_art_theme_follows_the_cover() {
        let mut app = test_player();
        app.theme = themes::ALBUM_ART;

        app.adopt_cover(1, Some(solid_art(0xFFFF_0000)), true);
        let red = app.island_theme(false);
        let red_palette = app.cover_palette.expect("a red cover palette");
        assert!(
            red_palette.accent[0] > red_palette.accent[2],
            "a red cover keeps a red accent: {:?}",
            red_palette.accent
        );

        app.adopt_cover(2, Some(solid_art(0xFF00_00FF)), true);
        let blue = app.island_theme(false);
        let blue_palette = app.cover_palette.expect("a blue cover palette");
        assert!(
            blue_palette.accent[2] > blue_palette.accent[0],
            "a blue cover keeps a blue accent: {:?}",
            blue_palette.accent
        );
        assert_ne!(red.surface, blue.surface, "the body follows the cover");
        assert_ne!(red.accent, blue.accent, "the accent follows the cover");
        assert_ne!(
            red.backdrop, blue.backdrop,
            "the gradient follows the cover"
        );

        // Rendered pixels, not just tokens: the pill really changes.
        let (w, h) = canvas(0.0);
        let mut raster = text::TextRaster::new();
        let mut draw = |theme: island_core::theme::Theme| {
            let mut buf = vec![0u32; (w * h) as usize];
            compose_frame(
                &mut buf,
                render::Surface::new(w, h, MARGIN as f32, 1.0),
                &scene(0.0, None),
                &mut raster,
                &mut render::Renderer::new(),
                None,
                &theme,
            );
            buf
        };
        let red_px = draw(red);
        let blue_px = draw(blue);
        assert_ne!(red_px, blue_px, "a cover change must repaint the island");

        // No cover: the named album-art theme is the fallback, unchanged.
        app.adopt_cover(3, None, false);
        assert_eq!(
            app.island_theme(false).backdrop,
            themes::theme(themes::ALBUM_ART)
                .island_theme(false)
                .backdrop
        );
    }

    /// A 150x83 Chrome/YouTube thumbnail is a real cover: it must reach the
    /// shader, unlike an icon fallback with no decoded thumbnail, and a cover
    /// withdrawn afterwards clears the handoff.
    #[test]
    fn a_small_thumbnail_reaches_the_shader_but_an_icon_fallback_does_not() {
        let mut app = test_player();
        app.theme = themes::ALBUM_ART;

        // No decoded thumbnail: the island keeps its placeholder, and the
        // shader is not handed an app icon.
        app.adopt_cover(1, None, false);
        assert!(app.d3d_art.load_if_newer(0).is_none());

        let small = island_core::Artwork {
            width: 150,
            height: 83,
            pixels: vec![0xFF11_2233; 150 * 83],
        };
        app.adopt_cover(2, Some(small.clone()), true);
        assert!(app.cover.is_some());
        assert!(app.cover_real);
        let (generation, art) = app
            .d3d_art
            .load_if_newer(0)
            .expect("the 150x83 cover is handed over");
        assert!(generation > 0);
        assert_eq!(art.as_deref(), Some(&small));

        app.adopt_cover(3, None, false);
        let (_, art) = app
            .d3d_art
            .load_if_newer(generation)
            .expect("withdrawing the cover is a generation too");
        assert!(art.is_none());
    }

    /// Switching A -> B -> A must re-upload A even though its pixels are the
    /// same as the first time: the handoff is keyed on the source generation,
    /// not on a remembered hash, and is never left empty on the way.
    #[test]
    fn switching_tracks_away_and_back_keeps_the_shader_cover() {
        let mut app = test_player();
        let a = island_core::Artwork {
            width: 150,
            height: 83,
            pixels: vec![0xFFFF_0000; 150 * 83],
        };
        let b = island_core::Artwork {
            width: 150,
            height: 83,
            pixels: vec![0xFF00_00FF; 150 * 83],
        };

        app.adopt_cover(1, Some(a.clone()), true);
        let (g1, art) = app.d3d_art.load_if_newer(0).expect("A is handed over");
        assert_eq!(art.as_deref(), Some(&a));

        app.adopt_cover(2, Some(b.clone()), true);
        let (g2, art) = app.d3d_art.load_if_newer(g1).expect("B is handed over");
        assert_eq!(art.as_deref(), Some(&b));

        app.adopt_cover(3, Some(a.clone()), true);
        let (g3, art) = app
            .d3d_art
            .load_if_newer(g2)
            .expect("A is handed over again");
        assert_eq!(art.as_deref(), Some(&a));
        assert!(g3 > g2, "the second A is a new generation");
        assert!(app.d3d_art.load_if_newer(0).is_some(), "never left empty");
    }

    #[test]
    fn expanded_bar_draws_title_artist_and_lyrics() {
        let mut raster = text::TextRaster::new();
        let (w, h) = canvas(1.0);
        let mut buf = vec![0u32; (w * h) as usize];
        let lyric = layout::LyricView {
            text: "and the needle drops on a quiet room",
            next: Some("we let the evening say the rest"),
            fill: 0.5,
        };
        draw_frame(&mut buf, w, h, &scene(1.0, Some(lyric)), &mut raster, None);

        let ink = dark_pixels(&buf, 0, h, w);
        assert!(
            ink > 150,
            "expected title, artist and lyric ink, found {ink}"
        );

        // The karaoke fill must actually recolour part of the line blue.
        let blue = buf
            .iter()
            .filter(|p| {
                let a = **p >> 24;
                let r = (**p >> 16) & 0xFF;
                let b = **p & 0xFF;
                a == 255 && b > 140 && r < 120
            })
            .count();
        assert!(
            blue > 30,
            "karaoke fill should tint the sung half, found {blue}"
        );
    }

    /// Text has to stay inside the surface. A rect outside the canvas used to
    /// pass silently because the composite loop just skipped the pixels.
    #[test]
    fn every_text_run_stays_on_the_canvas() {
        let mut raster = text::TextRaster::new();
        for expand in [0.0, 0.25, 0.5, 0.75, 1.0] {
            let (w, h) = canvas(expand);
            let lyric = layout::LyricView {
                text: "a line of lyric",
                next: None,
                fill: 0.3,
            };
            let mut buf = vec![0u32; (w * h) as usize];
            draw_frame(
                &mut buf,
                w,
                h,
                &scene(expand, Some(lyric)),
                &mut raster,
                None,
            );

            let theme = island_core::theme::light();
            let state = layout::State {
                expand,
                title: "Basement Sessions",
                artist: "Karriem Riggins",
                has_art: true,
                playing: true,
                progress: 0.38,
                position_ms: 71_000.0,
                duration_ms: 189_000.0,
                meter: [0.4, 0.85, 0.25],
                lyric: Some(lyric),
            };
            for d in layout::build(&state, &theme) {
                if let layout::Draw::Text { rect, .. } = d {
                    assert!(
                        rect.x + MARGIN as f32 >= 0.0
                            && rect.y + MARGIN as f32 >= 0.0
                            && rect.x + rect.w + MARGIN as f32 <= w as f32
                            && rect.y + rect.h + MARGIN as f32 <= h as f32,
                        "text rect {rect:?} escapes {w}x{h} at expand={expand}"
                    );
                }
            }
        }
    }

    #[test]
    fn hidden_frame_has_no_ink() {
        let mut raster = text::TextRaster::new();
        let (w, h) = canvas(0.0);
        let mut buf = vec![0u32; (w * h) as usize];
        let mut s = scene(0.0, None);
        s.shown = 0.0;
        draw_frame(&mut buf, w, h, &s, &mut raster, None);
        assert!(
            buf.iter().all(|p| *p == 0),
            "a hidden island must be fully transparent"
        );
    }
}
