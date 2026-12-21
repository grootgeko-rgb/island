//! D3D11 presenter and D2D/DWrite lyric surface for the fullscreen window (3.3).
//!
//! The GDI painter in `fullscreen.rs` stays the fallback: it runs under reduced
//! motion, when `ISLAND_FORCE_GDI` is set, and whenever the D3D11 device or
//! swapchain cannot be created. When this module runs, it owns fullscreen
//! presentation: a flip-discard swapchain bound to `hwnd_full`, cleared to the
//! Mist dark and presented at vsync from its own thread, with the lyric window
//! and the light trail drawn through Direct2D on the same back buffer.
//!
//! The render thread never touches the GDI surface, the motion model or the
//! player clock. What it needs from the UI thread crosses through
//! [`SnapshotCell`] (Copy scalars, a seqlock) and [`DocumentCell`] (the lyric
//! document and title, a mutex only taken when they change). Neither handoff
//! blocks the UI thread: the seqlock never waits, and the document lock is
//! uncontended except on the frame that reloads it.
//!
//! The background is the liquid displacement shader of 3.4, compiled at
//! runtime and drawn as a fullscreen triangle every frame. Since 3.4b the
//! D2D lyric pass is its own offscreen layer, cached on the text state and
//! composited over the backdrop by a second fullscreen triangle: the backdrop
//! animates every vsync, the text does not, so only the backdrop is redrawn
//! per frame.

use std::ffi::{c_void, CStr};
use std::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use island_core::lrc::{Lyrics, TimingQuality};
use island_core::motion::{self, MotionPhase};

use windows::core::{Interface, BOOL, PCSTR, PCWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_HOLLOW,
    D2D1_FIGURE_END_OPEN, D2D1_PIXEL_FORMAT, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap1, ID2D1Device, ID2D1DeviceContext, ID2D1Factory1, ID2D1Image,
    ID2D1SolidColorBrush, ID2D1StrokeStyle, D2D1_ANTIALIAS_MODE_ALIASED,
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_DRAW_TEXT_OPTIONS_NONE,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::Direct3D::Fxc::{D3DCompile, D3DCOMPILE_OPTIMIZATION_LEVEL3};
use windows::Win32::Graphics::Direct3D::{
    ID3DBlob, ID3DInclude, D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_0,
    D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11BlendState, ID3D11Buffer, ID3D11ClassLinkage, ID3D11DepthStencilView,
    ID3D11Device, ID3D11DeviceContext, ID3D11InputLayout, ID3D11PixelShader, ID3D11RasterizerState,
    ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE,
    D3D11_BLEND_OP_ADD, D3D11_BLEND_ZERO, D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL,
    D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CULL_NONE, D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_WRITE_DISCARD, D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC,
    D3D11_SAMPLER_DESC, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteFontCollection, IDWriteTextFormat,
    IDWriteTextLayout, DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_TEXT_METRICS,
    DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, IDXGIAdapter, IDXGIDevice, IDXGIFactory2, IDXGIOutput, IDXGISurface,
    IDXGISwapChain1, DXGI_CREATE_FACTORY_FLAGS, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows_numerics::Vector2;
use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;

use crate::fullscreen::{
    draw_order, drawn_width, fit_font_size, font_floor, trail_pen, trail_pen_alpha, trail_points,
    wrap_two_lines, FrameRing, MAX_WIDTH_FRACTION, TRAIL_PENS, TRAIL_STEPS, TRAIL_WIDTH,
};
use crate::themes::NamedTheme;

/// How long the UI thread waits for a new render thread to report init. The
/// normal case is tens of milliseconds; this only bounds a stuck driver.
const INIT_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a close waits for the render thread. Present blocks at most one
/// vsync, so a healthy thread exits well inside this.
const JOIN_TIMEOUT: Duration = Duration::from_millis(500);

/// `DXGI_STATUS_OCCLUDED`: Present succeeded, but the window is not visible,
/// so it returns at once instead of at vsync. Sleeping keeps the loop from
/// spinning while the compositor has nothing to show.
const DXGI_STATUS_OCCLUDED: u32 = 0x087A_0001;

/// The text family ladder: the Windows 11 display face, then the one every
/// supported Windows has. Same order as the GDI painter's `make_font`.
const FONT_FAMILY: &str = "Segoe UI Variable Display";
const FONT_FAMILY_FALLBACK: &str = "Segoe UI";

/// Layouts are measured unconstrained: wrapping is decided by the 2.3 helpers,
/// never by DWrite.
const MEASURE_MAX: f32 = 1.0e6;

// --- snapshot handoff ------------------------------------------------------

/// Everything the render thread needs from the UI thread as plain scalars.
///
/// `Copy` on purpose: a seqlock can only copy a fixed payload, and a snapshot
/// with references or a `String` would need a lock. The lyric document itself
/// crosses through [`DocumentCell`], keyed by `doc_gen`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Snapshot {
    /// False until the first publish: the renderer then presents the clear
    /// colour only, so it never traces a fabricated t=0 frame.
    pub valid: bool,
    /// Playback position in ms after the global and per-track offsets.
    pub at_ms: u64,
    /// The clock's position in ms before the offsets, for the trace's `raw=`.
    pub raw_ms: u64,
    /// `at_ms` was sampled this many ms into the process; the reader advances
    /// it by wall time while the clock runs.
    pub published_ms: u64,
    pub lyric_offset: f32,
    pub track_offset: f32,
    /// When the offset pill disappears, on the process clock (`t_start`
    /// timeline); 0 means it was never raised.
    pub hud_until_ms: u64,
    /// The offset the pill shows, pinned at press time: a track change under
    /// the pill cannot relabel it.
    pub hud_offset_ms: f32,
    pub is_playing: bool,
    pub held_at_end: bool,
    /// Lyrics generation: moves when the lyric document is replaced.
    pub track_gen: u64,
    /// Document serial: moves whenever [`DocumentCell`] is replaced.
    pub doc_gen: u64,
    /// Latest onset sequence and bass energy from the beat detector.
    pub beat_seq: u32,
    /// Peak of the onset that advanced `beat_seq`, for the onset trace.
    pub onset_peak: f32,
    pub bass_energy: f32,
    /// Four gradient stops for the liquid backdrop as `0xRRGGBB`, derived by
    /// the UI thread from the album art (or the Mist fallback). All zeros is
    /// "not published yet" and the renderer uses Mist.
    pub palette: [u32; 4],
    /// Named fullscreen theme index (`themes::THEMES`).
    pub theme: u32,
    /// Control bar deadline on the process clock; 0 when it was never shown.
    /// The render thread compares it with its own `t`, so the bar expires
    /// without a timer or a republish.
    pub controls_until_ms: u64,
    /// Control bar flags: bit 0 = explicitly hidden with H.
    pub controls_flags: u32,
}

/// A single-writer, multi-reader seqlock over [`Snapshot`].
///
/// The writer is the UI thread; the reader is the render thread. The odd
/// sequence number marks a write in progress, so a reader retries instead of
/// observing half of two snapshots. The payload is stored in atomics rather
/// than an `UnsafeCell`: the seqlock then guards *consistency*, not memory
/// safety, and there is no data race to reason about.
pub struct SnapshotCell {
    seq: AtomicU64,
    at_ms: AtomicU64,
    raw_ms: AtomicU64,
    published_ms: AtomicU64,
    lyric_offset: AtomicU32,
    track_offset: AtomicU32,
    hud_until: AtomicU64,
    hud_offset: AtomicU32,
    flags: AtomicU32,
    track_gen: AtomicU64,
    doc_gen: AtomicU64,
    beat_seq: AtomicU32,
    onset_peak: AtomicU32,
    bass_energy: AtomicU32,
    palette: [AtomicU32; 4],
    theme: AtomicU32,
    controls_until: AtomicU64,
    controls_flags: AtomicU32,
}

const FLAG_PLAYING: u32 = 1;
const FLAG_HELD_AT_END: u32 = 2;
/// The control bar was explicitly hidden with H.
pub const CONTROLS_HIDDEN: u32 = 1;

impl SnapshotCell {
    pub const fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            at_ms: AtomicU64::new(0),
            raw_ms: AtomicU64::new(0),
            published_ms: AtomicU64::new(0),
            lyric_offset: AtomicU32::new(0),
            track_offset: AtomicU32::new(0),
            hud_until: AtomicU64::new(0),
            hud_offset: AtomicU32::new(0),
            flags: AtomicU32::new(0),
            track_gen: AtomicU64::new(0),
            doc_gen: AtomicU64::new(0),
            beat_seq: AtomicU32::new(0),
            onset_peak: AtomicU32::new(0),
            bass_energy: AtomicU32::new(0),
            palette: [
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
            ],
            theme: AtomicU32::new(0),
            controls_until: AtomicU64::new(0),
            controls_flags: AtomicU32::new(0),
        }
    }

    /// Publish a snapshot. Must only be called from one thread at a time (the
    /// UI thread); readers may call [`load`](Self::load) concurrently.
    pub fn store(&self, snap: Snapshot) {
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
        // Release: the payload stores below must not become visible after the
        // odd sequence number that announces them.
        fence(Ordering::Release);
        self.at_ms.store(snap.at_ms, Ordering::Relaxed);
        self.raw_ms.store(snap.raw_ms, Ordering::Relaxed);
        self.published_ms
            .store(snap.published_ms, Ordering::Relaxed);
        self.lyric_offset
            .store(snap.lyric_offset.to_bits(), Ordering::Relaxed);
        self.track_offset
            .store(snap.track_offset.to_bits(), Ordering::Relaxed);
        self.hud_until.store(snap.hud_until_ms, Ordering::Relaxed);
        self.hud_offset
            .store(snap.hud_offset_ms.to_bits(), Ordering::Relaxed);
        let mut flags = 0;
        if snap.is_playing {
            flags |= FLAG_PLAYING;
        }
        if snap.held_at_end {
            flags |= FLAG_HELD_AT_END;
        }
        self.flags.store(flags, Ordering::Relaxed);
        self.track_gen.store(snap.track_gen, Ordering::Relaxed);
        self.doc_gen.store(snap.doc_gen, Ordering::Relaxed);
        self.beat_seq.store(snap.beat_seq, Ordering::Relaxed);
        self.onset_peak
            .store(snap.onset_peak.to_bits(), Ordering::Relaxed);
        self.bass_energy
            .store(snap.bass_energy.to_bits(), Ordering::Relaxed);
        for (slot, stop) in self.palette.iter().zip(snap.palette) {
            slot.store(stop, Ordering::Relaxed);
        }
        self.theme.store(snap.theme, Ordering::Relaxed);
        self.controls_until
            .store(snap.controls_until_ms, Ordering::Relaxed);
        self.controls_flags
            .store(snap.controls_flags, Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
    }

    /// Read a consistent snapshot, retrying while a write is in progress.
    /// Never takes a lock, so it cannot block the writer.
    pub fn load(&self) -> Snapshot {
        loop {
            let before = self.seq.load(Ordering::Acquire);
            if before & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            // Keep the payload reads between the two sequence reads.
            fence(Ordering::Acquire);
            let at_ms = self.at_ms.load(Ordering::Relaxed);
            let raw_ms = self.raw_ms.load(Ordering::Relaxed);
            let published_ms = self.published_ms.load(Ordering::Relaxed);
            let lyric_offset = f32::from_bits(self.lyric_offset.load(Ordering::Relaxed));
            let track_offset = f32::from_bits(self.track_offset.load(Ordering::Relaxed));
            let hud_until_ms = self.hud_until.load(Ordering::Relaxed);
            let hud_offset_ms = f32::from_bits(self.hud_offset.load(Ordering::Relaxed));
            let flags = self.flags.load(Ordering::Relaxed);
            let track_gen = self.track_gen.load(Ordering::Relaxed);
            let doc_gen = self.doc_gen.load(Ordering::Relaxed);
            let beat_seq = self.beat_seq.load(Ordering::Relaxed);
            let onset_peak = f32::from_bits(self.onset_peak.load(Ordering::Relaxed));
            let bass_energy = f32::from_bits(self.bass_energy.load(Ordering::Relaxed));
            let palette = [
                self.palette[0].load(Ordering::Relaxed),
                self.palette[1].load(Ordering::Relaxed),
                self.palette[2].load(Ordering::Relaxed),
                self.palette[3].load(Ordering::Relaxed),
            ];
            let theme = self.theme.load(Ordering::Relaxed);
            let controls_until_ms = self.controls_until.load(Ordering::Relaxed);
            let controls_flags = self.controls_flags.load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            if self.seq.load(Ordering::Relaxed) == before {
                return Snapshot {
                    // The zero sequence is the never-written state.
                    valid: before != 0,
                    at_ms,
                    raw_ms,
                    published_ms,
                    lyric_offset,
                    track_offset,
                    hud_until_ms,
                    hud_offset_ms,
                    is_playing: flags & FLAG_PLAYING != 0,
                    held_at_end: flags & FLAG_HELD_AT_END != 0,
                    track_gen,
                    doc_gen,
                    beat_seq,
                    onset_peak,
                    bass_energy,
                    palette,
                    theme,
                    controls_until_ms,
                    controls_flags,
                };
            }
            std::hint::spin_loop();
        }
    }
}

impl Default for SnapshotCell {
    fn default() -> Self {
        Self::new()
    }
}

// --- document handoff ------------------------------------------------------

/// The non-Copy half of the handoff: the lyric document and the track title.
///
/// Replaced only when the document or the title changes (a few times per
/// track), and read only when the snapshot's `doc_gen` moved. The render
/// thread builds its own `motion::Track` from `lyrics`, exactly as the GDI
/// painter's `TrackCache` does, so both paths animate the same plane.
pub struct Document {
    /// Serial matching the snapshot's `doc_gen`.
    pub doc_gen: u64,
    /// Lyrics generation at the time of the store, the track trace's `key=`.
    pub track_gen: u64,
    pub lyrics: Option<Arc<Lyrics>>,
    /// The timing plane resolved for this document (word / forced / line).
    pub timing: crate::timing::RenderMode,
    pub title: String,
}

/// The latest [`Document`], behind a mutex that is only contended on change.
#[derive(Default)]
pub struct DocumentCell {
    slot: Mutex<Option<Arc<Document>>>,
}

impl DocumentCell {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the document. Called from the UI thread.
    pub fn store(&self, doc: Document) {
        let mut slot = self
            .slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *slot = Some(Arc::new(doc));
    }

    /// Clone the current document, if any. Called from the render thread; the
    /// lock is held for one `Arc` clone.
    pub fn load(&self) -> Option<Arc<Document>> {
        self.slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// Advance a published position by the wall time since it was published.
///
/// The UI thread samples the position clock at the poll cadence (500 ms);
/// between samples the clock's own estimate is linear at 1x, so the renderer
/// reconstructs the same estimate instead of showing a half-second-stale
/// frame. A paused or end-held clock does not advance, and a snapshot from
/// the future (another thread's later sample) never moves backwards.
fn advance_ms(
    at_ms: u64,
    published_ms: u64,
    now_ms: u64,
    is_playing: bool,
    held_at_end: bool,
) -> u64 {
    if !is_playing || held_at_end {
        return at_ms;
    }
    at_ms.saturating_add(now_ms.saturating_sub(published_ms))
}

// --- session ---------------------------------------------------------------

/// The running render thread. Dropping it stops and joins the thread (bounded),
/// which is also when the swapchain, device and D2D objects are released: they
/// are locals of the thread.
pub struct Session {
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl Session {
    /// Spawn the render thread and wait, bounded, until it has created the
    /// device, swapchain and text stack. `Err` means "use the GDI painter":
    /// the thread has already exited, or will exit without presenting.
    pub fn start(
        hwnd: *mut c_void,
        snap: Arc<SnapshotCell>,
        doc: Arc<DocumentCell>,
        t_start: Instant,
    ) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread_stop = Arc::clone(&stop);
        let thread_alive = Arc::clone(&alive);
        // The windows crate's HWND wrapper is not Send, but a window handle is
        // just a process-wide value: crossing as a usize is deliberate and
        // narrow, and the render thread never touches the GDI state.
        let hwnd = hwnd as usize;
        let join = std::thread::Builder::new()
            .name("d3d11-present".into())
            .spawn(move || {
                render_thread(
                    hwnd,
                    snap,
                    doc,
                    t_start,
                    thread_stop,
                    thread_alive,
                    ready_tx,
                )
            })
            .map_err(|err| format!("spawn: {err}"))?;
        match ready_rx.recv_timeout(INIT_TIMEOUT) {
            Ok(Ok(())) => Ok(Self {
                stop,
                alive,
                join: Some(join),
            }),
            Ok(Err(err)) => {
                stop.store(true, Ordering::Relaxed);
                let _ = join.join();
                Err(err)
            }
            Err(err) => {
                // The driver is stuck in init: never join it from the message
                // loop. The thread checks `stop` before presenting, so it exits
                // as soon as the call returns.
                stop.store(true, Ordering::Relaxed);
                Err(format!(
                    "init did not answer within {INIT_TIMEOUT:?}: {err}"
                ))
            }
        }
    }

    /// Whether the render thread is still presenting. False lets the caller
    /// fall back to GDI after a Present or resize failure.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let Some(join) = self.join.take() else {
            return;
        };
        let deadline = Instant::now() + JOIN_TIMEOUT;
        while !join.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        if join.is_finished() {
            let _ = join.join();
            crate::trace("d3d11 render thread stopped");
        } else {
            crate::trace("d3d11 render thread join timed out; thread detached");
        }
    }
}

// --- render thread ---------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_thread(
    hwnd: usize,
    snap: Arc<SnapshotCell>,
    doc: Arc<DocumentCell>,
    t_start: Instant,
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    ready: mpsc::Sender<Result<(), String>>,
) {
    // D2D and DWrite are COM; this thread is fresh, so MTA is uncontended.
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if com.is_err() {
        let _ = ready.send(Err(format!("CoInitializeEx 0x{:08X}", com.0 as u32)));
        alive.store(false, Ordering::Relaxed);
        return;
    }
    let hwnd = HWND(hwnd as *mut c_void);
    let mut presenter = match Presenter::new(hwnd) {
        Ok(presenter) => presenter,
        Err(err) => {
            let _ = ready.send(Err(err));
            alive.store(false, Ordering::Relaxed);
            unsafe { CoUninitialize() };
            return;
        }
    };
    if ready.send(Ok(())).is_err() || stop.load(Ordering::Relaxed) {
        alive.store(false, Ordering::Relaxed);
        unsafe { CoUninitialize() };
        return;
    }
    presenter.run(&snap, &doc, t_start, &stop);
    alive.store(false, Ordering::Relaxed);
    unsafe { CoUninitialize() };
}

/// Everything drawn on the render thread: the D3D11 device's swapchain, the
/// D2D context bound to its current back buffer, and the DWrite text stack.
struct Presenter {
    hwnd: HWND,
    swap: IDXGISwapChain1,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    d2d: ID2D1DeviceContext,
    /// Kept for the trail's per-draw path geometries.
    factory: ID2D1Factory1,
    text: TextEngine,
    /// One brush for every draw: colour and opacity are set per item, so there
    /// is no per-draw allocation.
    brush: ID2D1SolidColorBrush,
    ink: D2D1_COLOR_F,
    /// The named theme's accent, for the line-timing karaoke fill.
    accent: D2D1_COLOR_F,
    /// The theme index the frame was drawn with, for overlay colours.
    theme_index: usize,
    /// The offset pill's translucent backing, drawn straight onto the back
    /// buffer only while the pill fades.
    hud_bg: ID2D1SolidColorBrush,
    /// The control bar's pill and hairline, recoloured per theme per draw.
    bar_bg: ID2D1SolidColorBrush,
    bar_border: ID2D1SolidColorBrush,
    bitmap_props: D2D1_BITMAP_PROPERTIES1,
    /// Target properties of the text layer: premultiplied alpha, drawable.
    layer_props: D2D1_BITMAP_PROPERTIES1,
    size: (u32, u32),
    /// One render-target view per swapchain back buffer, keyed by the buffer's
    /// raw pointer. A flip-discard chain alternates two buffers, so a view is
    /// created once per buffer instead of once per pass per frame. Emptied
    /// before `ResizeBuffers`, which refuses to run while buffers are
    /// referenced.
    rtvs: Vec<(usize, ID3D11RenderTargetView)>,
    /// The size `rtvs` was built for; a resize invalidates them.
    rtv_size: (u32, u32),
    bg: D2D1_COLOR_F,
    /// Ladder rung and wrap per track unit, valid for `fit_gen`/`fit_size`.
    fits: Vec<Option<UnitFit>>,
    fit_gen: u64,
    fit_size: (u32, u32),
    /// The offscreen text/trail layer. D2D paints it only when the text state
    /// changes; the composite pass lays it over the backdrop every frame.
    layer: Option<TextLayer>,
    /// Inputs of the layer's content; equal means it can be reused.
    scene: Option<TextKey>,
    /// When the layer was last painted, for the redraw cap.
    last_draw: Option<Instant>,
    /// The liquid background pipeline, compiled when the session starts.
    liquid: Liquid,
    /// The text-layer composite pipeline, compiled when the session starts.
    composite: Composite,
    /// Wall-clock ms of the last onset the render thread saw, and its peak.
    /// The onset arrives in a snapshot (polled at 500 ms); the phase advances
    /// from here by wall time, exactly as the position does.
    ripple_start_ms: Option<u64>,
    ripple_amp: f32,
}

/// The offscreen text/trail layer: a premultiplied BGRA render target that D2D
/// paints and the composite pass samples.
struct TextLayer {
    srv: ID3D11ShaderResourceView,
    bitmap: ID2D1Bitmap1,
    size: (u32, u32),
}

/// Everything that changes the drawn text picture. The clock and the karaoke
/// fill are deliberately absent: neither reaches the pixels here.
///
/// The backdrop's inputs (drift, ripple phase, bass) are deliberately absent
/// too: the liquid pass draws them every frame, and only this key decides
/// whether the text layer is repainted. Re-adding one would put the per-frame
/// D2D redraw back (3.4's CPU regression).
///
/// The continuous inputs are quantized before they enter the key (see
/// [`q_phase`] and [`q_cam`]): the cache only has to distinguish pictures the
/// eye can tell apart, and live playback moves the camera a few pixels per
/// vsync.
#[derive(PartialEq, Debug)]
struct TextKey {
    doc_gen: u64,
    size: (u32, u32),
    phase: MotionPhase,
    cam: motion::Camera,
    items: [(usize, f32); motion::VisibleWindow::MAX],
    len: usize,
    message: Option<&'static str>,
    /// Whether the light trail is drawn. It is gated on the exact camera
    /// settle, not the quantized one, so it must be part of the key: otherwise
    /// a layer painted with the trail could be reused after it should be gone.
    trail: bool,
    /// Named theme: it decides the ink, so a theme change is a new picture.
    theme: u32,
    /// Line-timing karaoke fill of the active unit, quantized to 1/256. Only
    /// set in line mode; the word and forced planes never fill a whole unit.
    fill: Option<u32>,
}

/// Opacity steps for the scene-cache key: 1/32 is far below the ~1 % an eye
/// resolves on a fading glyph, and collapses a whole cross-fade into a few
/// dozen drawings.
const SCENE_ALPHA_STEPS: f32 = 32.0;
/// The phase's own alpha (the word reveal) moves fastest, so it gets a coarser
/// 1/16 step; the half-step error is still below 4 % opacity.
const SCENE_PHASE_ALPHA_STEPS: f32 = 16.0;
/// While something is animating continuously (camera travel, a reveal or a
/// fade), redraw at most this often. Those are the only frames whose picture
/// changes every vsync, and capping the redraw rate at ~72 Hz halves the D2D
/// flush cost without touching the trajectory: a skipped frame restores the
/// previous drawing, it does not move the camera. On a 60 Hz display the cap is
/// below one vsync, so it changes nothing there.
const ANIM_REDRAW_GAP: Duration = Duration::from_millis(13);

fn q_alpha(alpha: f32, steps: f32) -> f32 {
    (alpha.clamp(0.0, 1.0) * steps).round() / steps
}

/// The phase with its alpha rounded; indices stay exact, so a unit change is
/// always a new picture.
fn q_phase(phase: MotionPhase) -> MotionPhase {
    let alpha = |a: f32| q_alpha(a, SCENE_PHASE_ALPHA_STEPS);
    match phase {
        MotionPhase::Idle => MotionPhase::Idle,
        MotionPhase::PreRoll { index, alpha: a } => MotionPhase::PreRoll {
            index,
            alpha: alpha(a),
        },
        MotionPhase::Active { index, alpha: a } => MotionPhase::Active {
            index,
            alpha: alpha(a),
        },
        MotionPhase::FadingOut { index, alpha: a } => MotionPhase::FadingOut {
            index,
            alpha: alpha(a),
        },
    }
}

/// The camera rounded to whole device pixels (a sub-pixel shift of huge text
/// is the only thing it could change) with its settle progress in 1/32 steps.
fn q_cam(cam: motion::Camera) -> motion::Camera {
    motion::Camera {
        x: cam.x.round(),
        y: cam.y.round(),
        settled: q_alpha(cam.settled, SCENE_ALPHA_STEPS),
    }
}

/// What the 2.3 ladder decided for one unit: the rung and, at the floor, the
/// two-line split.
struct UnitFit {
    size: u32,
    wrap: Option<(String, String)>,
}

impl Presenter {
    fn new(hwnd: HWND) -> Result<Self, String> {
        let size = client_size(hwnd).unwrap_or((0, 0));
        if size.0 == 0 || size.1 == 0 {
            return Err(format!("fullscreen window is {}x{}", size.0, size.1));
        }
        let (device, context) = create_device()?;
        let swap = create_swapchain(hwnd, size, &device)?;
        let dxgi_device: IDXGIDevice =
            device.cast().map_err(|err| format!("IDXGIDevice: {err}"))?;
        let factory: ID2D1Factory1 =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                .map_err(|err| format!("D2D1CreateFactory: {err}"))?;
        let d2d_device: ID2D1Device = unsafe { factory.CreateDevice(&dxgi_device) }
            .map_err(|err| format!("ID2D1Factory1::CreateDevice: {err}"))?;
        let d2d: ID2D1DeviceContext =
            unsafe { d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE) }
                .map_err(|err| format!("CreateDeviceContext: {err}"))?;
        // D2D draws in DIPs; 96 dpi makes one DIP one pixel, the unit the GDI
        // painter and the 2.3 ladder already use.
        unsafe { d2d.SetDpi(96.0, 96.0) };
        // Grayscale, not ClearType: the GDI painter rasterises with
        // ANTIALIASED_QUALITY, so this is the same text look (and a third of
        // the per-glyph blending work).
        unsafe {
            d2d.SetTextAntialiasMode(
                windows::Win32::Graphics::Direct2D::D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
            );
        };
        let dwrite: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }
            .map_err(|err| format!("DWriteCreateFactory: {err}"))?;
        let text = TextEngine::new(dwrite)?;
        // A shader that does not compile is a hard init error: the caller
        // falls back to the GDI painter, never to a blank background.
        let liquid = Liquid::new(&device)?;
        let composite = Composite::new(&device)?;
        let base = crate::mist::BASE;
        let bg = D2D1_COLOR_F {
            r: base[0] as f32 / 255.0,
            g: base[1] as f32 / 255.0,
            b: base[2] as f32 / 255.0,
            a: 1.0,
        };
        let ink = D2D1_COLOR_F {
            r: 0xfa as f32 / 255.0,
            g: 0xfa as f32 / 255.0,
            b: 0xff as f32 / 255.0,
            a: 1.0,
        };
        let brush = unsafe { d2d.CreateSolidColorBrush(&ink, None) }
            .map_err(|err| format!("CreateSolidColorBrush: {err}"))?;
        // The pill sits over the lyrics; a dark translucent backing keeps the
        // text legible without hiding the line behind it.
        let hud_bg = unsafe {
            d2d.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0.02,
                    g: 0.02,
                    b: 0.03,
                    a: 0.72,
                },
                None,
            )
        }
        .map_err(|err| format!("CreateSolidColorBrush(hud): {err}"))?;
        let bar_bg = unsafe {
            d2d.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0x1b as f32 / 255.0,
                    g: 0x1b as f32 / 255.0,
                    b: 0x20 as f32 / 255.0,
                    a: 1.0,
                },
                None,
            )
        }
        .map_err(|err| format!("CreateSolidColorBrush(bar bg): {err}"))?;
        let bar_border = unsafe {
            d2d.CreateSolidColorBrush(
                &D2D1_COLOR_F {
                    r: 0x36 as f32 / 255.0,
                    g: 0x36 as f32 / 255.0,
                    b: 0x3d as f32 / 255.0,
                    a: 1.0,
                },
                None,
            )
        }
        .map_err(|err| format!("CreateSolidColorBrush(bar border): {err}"))?;
        let bitmap_props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_IGNORE,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
            ..Default::default()
        };
        // The text layer keeps its alpha: the backdrop shows through it.
        let layer_props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
            ..Default::default()
        };
        Ok(Self {
            hwnd,
            swap,
            device,
            context,
            d2d,
            factory,
            text,
            brush,
            ink,
            accent: D2D1_COLOR_F {
                r: 0xa7 as f32 / 255.0,
                g: 0x8a as f32 / 255.0,
                b: 0xcb as f32 / 255.0,
                a: 1.0,
            },
            theme_index: 0,
            hud_bg,
            bar_bg,
            bar_border,
            bitmap_props,
            layer_props,
            size,
            rtvs: Vec::new(),
            rtv_size: (0, 0),
            bg,
            fits: Vec::new(),
            fit_gen: u64::MAX,
            fit_size: (0, 0),
            layer: None,
            scene: None,
            last_draw: None,
            liquid,
            composite,
            ripple_start_ms: None,
            ripple_amp: 0.0,
        })
    }

    /// Present until `stop`. Present(1, 0) is the whole cadence: it blocks at
    /// vsync, so this loop is the clock the UI thread no longer provides.
    fn run(
        &mut self,
        snap: &SnapshotCell,
        doc_cell: &DocumentCell,
        t_start: Instant,
        stop: &AtomicBool,
    ) {
        // The 2.0 frame ring, fed by the render thread: frame time is draw +
        // Present, interval is present-to-present. The GDI fallback keeps its
        // own ring on the UI thread; only one path runs at a time.
        let mut frames = FrameRing::new();
        let mut lyric_trace = crate::LyricTrace::default();
        let mut last_beat = 0u32;
        let mut doc = DocCache::default();
        while !stop.load(Ordering::Relaxed) {
            let start = Instant::now();
            self.resize_if_needed();
            let snap = snap.load();
            if snap.valid {
                let now_ms = t_start.elapsed().as_millis() as u64;
                let at = advance_ms(
                    snap.at_ms,
                    snap.published_ms,
                    now_ms,
                    snap.is_playing,
                    snap.held_at_end,
                );
                let raw = advance_ms(
                    snap.raw_ms,
                    snap.published_ms,
                    now_ms,
                    snap.is_playing,
                    snap.held_at_end,
                );
                let size = self.size;
                let (w, h) = (size.0 as i32, size.1 as i32);
                doc.update(doc_cell, &snap, size, &mut |text| {
                    self.unit_width(text, w, h)
                });
                let t = t_start.elapsed().as_millis() as u64;
                match self.render(&snap, &doc, at, raw, t, &mut lyric_trace, &mut last_beat) {
                    Ok(true) => frames.hit(),
                    Ok(false) => frames.miss(),
                    Err(err) => {
                        crate::trace(&format!(
                            "d3d11 renderer stopped: {err}; falling back to GDI"
                        ));
                        return;
                    }
                }
            } else if let Err(err) = self.render_empty() {
                crate::trace(&format!(
                    "d3d11 renderer stopped: {err}; falling back to GDI"
                ));
                return;
            }
            let hr = unsafe { self.swap.Present(1, DXGI_PRESENT(0)) };
            if hr.is_err() {
                crate::trace(&format!(
                    "d3d11 Present failed: 0x{:08X}; falling back to GDI",
                    hr.0 as u32
                ));
                return;
            }
            if hr.0 as u32 == DXGI_STATUS_OCCLUDED {
                std::thread::sleep(Duration::from_millis(50));
            }
            frames.record(start.elapsed());
        }
    }

    /// The width `draw_unit` will paint for `text` on this surface.
    fn unit_width(&mut self, text: &str, screen_w: i32, screen_h: i32) -> f32 {
        let max_width = (screen_w as f32 * MAX_WIDTH_FRACTION) as i32;
        let mut measure = |s: &str, px: i32| self.text.measure(s, px, 700);
        drawn_width(text, max_width, screen_h, &mut measure)
    }

    /// The current back buffer. Flip-model buffers are addressed by index 0
    /// every frame; the reference is released before Present.
    fn back_buffer(&self) -> Result<ID3D11Texture2D, String> {
        unsafe { self.swap.GetBuffer(0) }.map_err(|err| format!("GetBuffer: {err}"))
    }

    /// The cached render-target view for `buffer`, created on first use.
    ///
    /// The back buffer alternates between the chain's two buffers, so keying
    /// by the buffer's own pointer caches both without asking DXGI for an
    /// index (the 1.x swapchain has none). The views are dropped on resize:
    /// `ResizeBuffers` fails while anything still references a buffer.
    fn buffer_rtv(&mut self, buffer: &ID3D11Texture2D) -> Result<ID3D11RenderTargetView, String> {
        if self.rtv_size != self.size {
            self.rtvs.clear();
            self.rtv_size = self.size;
        }
        let key = buffer.as_raw() as usize;
        if let Some((_, rtv)) = self.rtvs.iter().find(|(k, _)| *k == key) {
            return Ok(rtv.clone());
        }
        let mut rtv: Option<ID3D11RenderTargetView> = None;
        unsafe {
            self.device
                .CreateRenderTargetView(buffer, None, Some(&mut rtv))
        }
        .map_err(|err| format!("CreateRenderTargetView: {err}"))?;
        let rtv = rtv.ok_or("CreateRenderTargetView: none")?;
        self.rtvs.push((key, rtv.clone()));
        Ok(rtv)
    }

    /// The background half of a frame: the liquid shader into the swapchain
    /// buffer, every frame. The pass leaves the render target unbound; the
    /// composite that follows is ordered after it by the same context.
    fn draw_liquid(&mut self, buffer: &ID3D11Texture2D, frame: LiquidFrame) -> Result<(), String> {
        let aspect = self.size.0 as f32 / self.size.1.max(1) as f32;
        // This renderer never runs under reduced motion (want_d3d is false
        // there), but the shader keeps the branch so the flag stays honest.
        let params = LiquidParams::new(
            frame.palette,
            frame.drift,
            frame.ripple_phase,
            frame.bass_amp,
            aspect,
            false,
        );
        let rtv = self.buffer_rtv(buffer)?;
        self.liquid.draw(&self.context, &rtv, params, self.size)
    }

    /// Create the offscreen text layer, or recreate it after a resize. A fresh
    /// layer has no content, so the text key and the redraw clock are dropped
    /// with it: the next frame must paint, not composite an empty layer.
    fn ensure_layer(&mut self) -> Result<(), String> {
        if self.layer.as_ref().is_some_and(|l| l.size == self.size) {
            return Ok(());
        }
        self.layer = None;
        self.scene = None;
        self.last_draw = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: self.size.0,
            Height: self.size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .map_err(|err| format!("CreateTexture2D(text layer): {err}"))?;
        let texture = texture.ok_or("CreateTexture2D(text layer): none")?;
        let mut srv: Option<ID3D11ShaderResourceView> = None;
        unsafe {
            self.device
                .CreateShaderResourceView(&texture, None, Some(&mut srv))
        }
        .map_err(|err| format!("CreateShaderResourceView(text layer): {err}"))?;
        let srv = srv.ok_or("CreateShaderResourceView(text layer): none")?;
        let surface: IDXGISurface = texture
            .cast()
            .map_err(|err| format!("IDXGISurface(text layer): {err}"))?;
        let bitmap = unsafe {
            self.d2d
                .CreateBitmapFromDxgiSurface(&surface, Some(&self.layer_props))
        }
        .map_err(|err| format!("CreateBitmapFromDxgiSurface(text layer): {err}"))?;
        self.layer = Some(TextLayer {
            srv,
            bitmap,
            size: self.size,
        });
        Ok(())
    }

    /// Paint the trail and text into the layer. Only this path pays for D2D's
    /// `BeginDraw`/`EndDraw` and text shaping, and only when the text state
    /// changed: the backdrop is not an input here.
    #[allow(clippy::too_many_arguments)]
    fn draw_text_layer(
        &mut self,
        doc: &DocCache,
        phase: MotionPhase,
        cam: motion::Camera,
        window: motion::VisibleWindow,
        message: Option<&'static str>,
        cx: f32,
        cy: f32,
        w: i32,
        h: i32,
        at: u64,
    ) -> Result<(), String> {
        let bitmap = self.layer.as_ref().ok_or("no text layer")?.bitmap.clone();
        // Transparent, not the Mist base: the layer carries ink and coverage,
        // and the composite puts it over whatever the backdrop drew.
        let clear = D2D1_COLOR_F {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        };
        unsafe { self.d2d.SetTarget(&bitmap) };
        unsafe { self.d2d.BeginDraw() };
        unsafe { self.d2d.Clear(Some(&clear)) };

        // The trail is the camera's move, under the arriving word: same
        // Active/FadingOut gate as 2.1. Reduced motion never reaches this
        // renderer (want_d3d is false for it).
        if matches!(
            phase,
            MotionPhase::Active { .. } | MotionPhase::FadingOut { .. }
        ) && cam.settled < 1.0
        {
            if let Some(index) = phase.index() {
                if index > 0 {
                    self.trail(doc, index, cam, cx, cy);
                }
            }
        }
        // At most four units, faintest first, so the centre is painted last
        // and stays crisp. In line timing the active line carries the karaoke
        // fraction; the others are whole units.
        let fill = active_fill(doc, phase, at);
        for &(index, alpha) in draw_order(window.items())[..window.len()].iter() {
            let unit_fill = (Some(index) == phase.index()).then_some(fill).flatten();
            self.draw_unit(doc, index, cam, cx, cy, w, h, alpha, unit_fill);
        }
        if let Some(message) = message {
            let px = (h as f32 / 24.0).clamp(18.0, 40.0);
            self.draw_text(message, cx, cy, px, 400, 0.45, true);
        }
        // No chrome on the window; name the track and the way out.
        let chrome = (h / 60).clamp(12, 36) as f32;
        let y = h as f32 - 30.0;
        let title = self.fit(&doc.title, chrome as i32, w as f32 - 220.0);
        self.draw_text(&title, 32.0, y, chrome, 400, 0.32, false);
        let tw = self.text.measure("Esc  close", chrome as i32, 400) as f32;
        self.draw_text(
            "Esc  close",
            w as f32 - 32.0 - tw,
            y,
            chrome,
            400,
            0.32,
            false,
        );

        let end = unsafe { self.d2d.EndDraw(None, None) };
        unsafe { self.d2d.SetTarget(None::<&ID2D1Image>) };
        end.map_err(|err| format!("EndDraw(text layer): {err}"))
    }

    /// Lay the cached text layer over the backdrop already in `buffer`.
    fn composite_layer(&mut self, buffer: &ID3D11Texture2D) -> Result<(), String> {
        let Some(srv) = self.layer.as_ref().map(|layer| layer.srv.clone()) else {
            return Ok(());
        };
        let rtv = self.buffer_rtv(buffer)?;
        self.composite.draw(&self.context, &rtv, &srv, self.size)
    }

    /// The offset pill, drawn straight onto the back buffer with D2D.
    ///
    /// It runs only while the pill is up (1.5 s after a keypress), so the
    /// steady frame pays nothing and the cached text layer is never
    /// invalidated by it. `EndDraw` is the frame's last submission before
    /// Present.
    fn draw_hud(
        &mut self,
        buffer: &ID3D11Texture2D,
        offset_ms: f64,
        alpha: f32,
        lift: f32,
    ) -> Result<(), String> {
        let surface: IDXGISurface = buffer
            .cast()
            .map_err(|err| format!("IDXGISurface(hud): {err}"))?;
        let bitmap = unsafe {
            self.d2d
                .CreateBitmapFromDxgiSurface(&surface, Some(&self.bitmap_props))
        }
        .map_err(|err| format!("CreateBitmapFromDxgiSurface(hud): {err}"))?;
        let label = crate::hud::label(offset_ms);
        let (w, h) = (self.size.0 as f32, self.size.1 as f32);
        // A step up from the chrome line, so the pill reads at a glance.
        let px = (h / 50.0).clamp(14.0, 40.0);
        let weight = 600;
        let tw = self.text.measure(&label, px as i32, weight) as f32;
        let (pw, ph) = (tw + px * 1.8, px * 1.9);
        let cx = w * 0.5;
        // Above the track title / Esc line, which sits at h - 30, and above the
        // control bar when that is up.
        let chrome = (h / 60.0).clamp(12.0, 36.0);
        let cy = h - 30.0 - chrome - 26.0 - ph * 0.5 - lift;
        let pill = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: cx - pw * 0.5,
                top: cy - ph * 0.5,
                right: cx + pw * 0.5,
                bottom: cy + ph * 0.5,
            },
            radiusX: ph * 0.5,
            radiusY: ph * 0.5,
        };
        let theme = crate::themes::theme(self.theme_index);
        let ink = d2d_color(theme.hud_text);
        unsafe {
            self.d2d.SetTarget(&bitmap);
            self.d2d.BeginDraw();
            self.hud_bg.SetOpacity(alpha);
            self.d2d.FillRoundedRectangle(&pill, &self.hud_bg);
        }
        self.draw_text_in(&label, cx, cy, px, weight, alpha, true, ink);
        let end = unsafe { self.d2d.EndDraw(None, None) };
        unsafe { self.d2d.SetTarget(None::<&ID2D1Image>) };
        drop(bitmap);
        end.map_err(|err| format!("EndDraw(hud): {err}"))
    }

    /// The control bar, drawn straight onto the back buffer like the offset
    /// pill: only while visible, so the steady frame pays nothing and the text
    /// layer cache is untouched. The brushes belong to the session.
    fn draw_controls(
        &mut self,
        buffer: &ID3D11Texture2D,
        theme: &NamedTheme,
        timing: Option<&str>,
    ) -> Result<(), String> {
        let surface: IDXGISurface = buffer
            .cast()
            .map_err(|err| format!("IDXGISurface(controls): {err}"))?;
        let bitmap = unsafe {
            self.d2d
                .CreateBitmapFromDxgiSurface(&surface, Some(&self.bitmap_props))
        }
        .map_err(|err| format!("CreateBitmapFromDxgiSurface(controls): {err}"))?;
        let (w, h) = (self.size.0 as i32, self.size.1 as i32);
        let labels = crate::controls::labels(theme.name, timing);
        let refs: Vec<(crate::controls::Action, &str)> =
            labels.iter().map(|(a, s)| (*a, s.as_str())).collect();
        let mut measure = |s: &str, px: i32| self.text.measure(s, px, 600) as f32;
        let buttons = crate::controls::layout(w, h, &refs, &mut measure);
        let px = crate::controls::font_px(h);
        unsafe {
            self.d2d.SetTarget(&bitmap);
            self.d2d.BeginDraw();
            self.bar_bg.SetColor(&d2d_color(theme.hud_bg));
            self.bar_border.SetColor(&d2d_color(theme.hud_border));
        }
        for ((_, text), (_, rect)) in labels.iter().zip(buttons) {
            let pill = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: rect.x,
                    top: rect.y,
                    right: rect.right(),
                    bottom: rect.bottom(),
                },
                radiusX: rect.h * 0.5,
                radiusY: rect.h * 0.5,
            };
            unsafe {
                self.d2d.FillRoundedRectangle(&pill, &self.bar_bg);
                self.d2d
                    .DrawRoundedRectangle(&pill, &self.bar_border, 1.0, None);
            }
            let ink = d2d_color(theme.hud_text);
            self.draw_text_in(
                text,
                rect.mid_x(),
                rect.mid_y(),
                px as f32,
                600,
                1.0,
                true,
                ink,
            );
        }
        let end = unsafe { self.d2d.EndDraw(None, None) };
        unsafe { self.d2d.SetTarget(None::<&ID2D1Image>) };
        drop(bitmap);
        end.map_err(|err| format!("EndDraw(controls): {err}"))
    }

    /// The no-snapshot frame: just the clear colour, never a fabricated lyric.
    fn render_empty(&mut self) -> Result<(), String> {
        self.scene = None;
        let buffer = self.back_buffer()?;
        let surface: IDXGISurface = buffer
            .cast()
            .map_err(|err| format!("IDXGISurface: {err}"))?;
        let bitmap = unsafe {
            self.d2d
                .CreateBitmapFromDxgiSurface(&surface, Some(&self.bitmap_props))
        }
        .map_err(|err| format!("CreateBitmapFromDxgiSurface: {err}"))?;
        unsafe { self.d2d.SetTarget(&bitmap) };
        unsafe { self.d2d.BeginDraw() };
        unsafe { self.d2d.Clear(Some(&self.bg)) };
        let end = unsafe { self.d2d.EndDraw(None, None) };
        unsafe { self.d2d.SetTarget(None::<&ID2D1Image>) };
        drop(bitmap);
        end.map_err(|err| format!("EndDraw: {err}"))
    }

    /// Draw one frame and emit its trace lines. Returns whether the previous
    /// drawing was reused: a scene-cache hit or a redraw-cap skip.
    #[allow(clippy::too_many_arguments)]
    fn render(
        &mut self,
        snap: &Snapshot,
        doc: &DocCache,
        at: u64,
        raw: u64,
        t: u64,
        lyric_trace: &mut crate::LyricTrace,
        last_beat: &mut u32,
    ) -> Result<bool, String> {
        let (w, h) = (self.size.0 as i32, self.size.1 as i32);
        let (cx, cy) = (w as f32 * 0.5, h as f32 * 0.5);

        // The named theme decides the ink, the accent and the base colour. Its
        // values are used exactly: only the album-art palette is clamped.
        let theme = crate::themes::theme(snap.theme as usize);
        self.theme_index = snap.theme as usize;
        self.ink = d2d_color(theme.text);
        self.accent = d2d_color(theme.accent);
        self.bg = d2d_color(theme.base());
        // The bar's deadline is absolute on the process clock: it expires here
        // without a timer, a thread or a republish.
        let bar_visible = snap.controls_until_ms > t && snap.controls_flags & CONTROLS_HIDDEN == 0;

        // The same decisions the GDI painter makes, from the same pure model.
        let mut phase = MotionPhase::Idle;
        let mut line = None;
        let mut message = None;
        let mut cam = motion::Camera {
            x: 0.0,
            y: 0.0,
            settled: 1.0,
        };
        let mut window = motion::VisibleWindow::default();
        if let Some(lyrics) = doc.lyrics.as_deref() {
            if !lyrics.is_synced() {
                message = Some(NO_TIMED);
            } else if doc.track.is_empty() {
                message = Some(NO_LYRICS);
            } else {
                phase = doc.track.state(at, snap.is_playing, snap.held_at_end);
                // Pre-roll drives the camera onto the upcoming unit;
                // everything else uses the adaptive ease of the selected unit.
                cam = match phase {
                    MotionPhase::PreRoll { index, .. } => {
                        doc.track.preroll_camera(at, index, false)
                    }
                    _ => doc.track.camera_at(at, false),
                };
                line = phase.index().and_then(|i| doc.track.line(i));
                window = doc.track.visible_words(at, phase, cam.settled);
            }
        } else {
            message = Some(NO_LYRICS);
        }

        // The text layer only changes when its drawn inputs do, quantized to
        // what the eye can resolve: the document, the surface, the phase, the
        // camera and the text window (which carries the per-unit alphas). The
        // clock and the karaoke fill are not drawn, so they do not invalidate
        // it, and neither does the backdrop: that is drawn every frame.
        let mut items = [(0usize, 0.0f32); motion::VisibleWindow::MAX];
        for (slot, &(index, alpha)) in items.iter_mut().zip(window.items()) {
            *slot = (index, q_alpha(alpha, SCENE_ALPHA_STEPS));
        }
        let trail = matches!(
            phase,
            MotionPhase::Active { .. } | MotionPhase::FadingOut { .. }
        ) && cam.settled < 1.0
            && phase.index().is_some_and(|index| index > 0);
        let key = TextKey {
            doc_gen: doc.doc_gen,
            size: self.size,
            phase: q_phase(phase),
            cam: q_cam(cam),
            items,
            len: window.len(),
            message,
            trail,
            theme: snap.theme,
            fill: active_fill(doc, phase, at).map(|f| (f * 256.0).round() as u32),
        };
        // The backdrop's inputs, advanced on the render thread's own clock:
        // drift on wall time (never the playback clock), the ripple from the
        // last onset the snapshot carried.
        let drift = drift_at(t);
        if snap.beat_seq != *last_beat {
            *last_beat = snap.beat_seq;
            self.ripple_start_ms = Some(t);
            self.ripple_amp = crate::mist::onset_amp(snap.onset_peak);
        }
        let ripple_phase = ripple_phase_at(self.ripple_start_ms, t);
        if ripple_phase >= 1.0 {
            // A finished ripple is exactly zero, not a tiny tail forever.
            self.ripple_amp = 0.0;
        }
        self.ensure_layer()?;
        let buffer = self.back_buffer()?;
        // The backdrop is never cached: the shader's time moves every frame,
        // and a cached backdrop would freeze the drift and the ripple.
        self.draw_liquid(
            &buffer,
            LiquidFrame {
                palette: palette_or_mist(snap.palette),
                drift,
                ripple_phase,
                bass_amp: self.ripple_amp,
            },
        )?;
        let cached = self.scene.as_ref() == Some(&key) && self.layer.is_some();
        // The redraw cap bounds how often the text layer is repainted while it
        // keeps changing (a reveal, a fade, camera travel). A capped frame
        // composites the previous layer; the next one paints the exact state,
        // so the trajectory never changes. At 144 Hz it halves the D2D cost;
        // at 60 Hz it never triggers.
        let capped = !cached
            && self
                .last_draw
                .is_some_and(|drawn| drawn.elapsed() < ANIM_REDRAW_GAP);
        let hit = cached || capped;
        if !hit {
            self.draw_text_layer(doc, phase, cam, window, message, cx, cy, w, h, at)?;
            self.scene = Some(key);
            self.last_draw = Some(Instant::now());
        }
        self.composite_layer(&buffer)?;
        // The pill is an overlay, not part of the cached layer: it is D2D'd
        // onto the back buffer only while it fades, so the text cache key
        // stays exactly what the lyrics are. When the control bar is up, the
        // pill moves above it.
        let lift = if bar_visible {
            crate::controls::bar_height(h) + 10.0
        } else {
            0.0
        };
        let hud_left = snap.hud_until_ms.saturating_sub(t);
        if hud_left > 0 {
            let alpha = crate::hud::alpha(hud_left);
            if alpha > 0.0 {
                self.draw_hud(&buffer, snap.hud_offset_ms as f64, alpha, lift)?;
            }
        }
        if bar_visible {
            self.draw_controls(&buffer, theme, doc.timing.timing_label())?;
        }
        drop(buffer);

        // The lyric trace describes what was drawn, exactly like the GDI path.
        let (sel, drawn, fill) = crate::lyric_trace_fields(phase, line, doc.lyrics.as_deref(), at);
        if lyric_trace.due(sel, drawn, t) {
            let text: String = match (phase, doc.lyrics.as_deref()) {
                (MotionPhase::Idle, _) | (_, None) => String::new(),
                (_, Some(l)) => doc.track.text(drawn, l).chars().take(40).collect(),
            };
            let next = doc
                .lyrics
                .as_ref()
                .zip(line)
                .and_then(|(l, i)| l.next_index(i));
            crate::trace(&crate::lyric_trace_line(
                t,
                raw as f64,
                at,
                sel,
                drawn,
                fill,
                next,
                &text,
                snap.lyric_offset as f64,
                snap.track_offset as f64,
                doc.timing.label(),
            ));
        }
        // The snapshot carries every onset the UI thread has consumed: the
        // sequence jumps once per line, and the peak is the one published with
        // it. Several onsets between two polls collapse into the latest, which
        // is what the sequence number is for.
        if snap.beat_seq != *last_beat {
            *last_beat = snap.beat_seq;
            crate::trace(&format!(
                "beat onset seq={} peak={:.3} energy={:.6}",
                snap.beat_seq, snap.onset_peak, snap.bass_energy
            ));
        }
        Ok(hit)
    }

    /// Draw one plane unit at its camera-relative position, through the same
    /// ladder and wrap as the GDI painter.
    #[allow(clippy::too_many_arguments)]
    fn draw_unit(
        &mut self,
        doc: &DocCache,
        index: usize,
        cam: motion::Camera,
        cx: f32,
        cy: f32,
        screen_w: i32,
        screen_h: i32,
        alpha: f32,
        fill: Option<f32>,
    ) {
        let Some(lyrics) = doc.lyrics.as_deref() else {
            return;
        };
        let (px, py) = doc.track.point(index);
        let sx = cx + (px - cam.x);
        let sy = cy + (py - cam.y);
        // Cull before rasterising: the ribbon runs off screen within a verse.
        if sx < -screen_w as f32 * 0.5 || sx > screen_w as f32 * 1.5 || sy < -cy || sy > cy * 3.0 {
            return;
        }
        let text = doc.track.text(index, lyrics);
        if text.is_empty() {
            return;
        }
        // The ladder and the wrap are pure functions of the text, the screen
        // and the session's max width, so they are computed once per unit and
        // reused for every vsync the unit stays on screen. Rebuilding them
        // per frame was the dominant CPU cost of the D2D port.
        if self.fit_gen != doc.doc_gen || self.fit_size != self.size {
            self.fits.clear();
            self.fits.resize_with(doc.track.len(), || None);
            self.fit_gen = doc.doc_gen;
            self.fit_size = self.size;
        }
        if self.fits[index].is_none() {
            let max_width = (screen_w as f32 * MAX_WIDTH_FRACTION) as i32;
            let mut measure = |s: &str, px: i32| self.text.measure(s, px, 700);
            let size = fit_font_size(text, max_width, screen_h, &mut measure);
            // Only whole lines wrap, and only at the floor: a word that does
            // not fit there is left to clip the margin rather than broken
            // mid-word.
            let wrap = if size == font_floor(screen_h)
                && matches!(
                    lyrics.timing,
                    TimingQuality::LineSync | TimingQuality::Estimated
                ) {
                wrap_two_lines(text, max_width, size as i32, &mut measure)
            } else {
                None
            };
            self.fits[index] = Some(UnitFit { size, wrap });
        }
        let fit = self.fits[index].as_ref().expect("just filled");
        let (size, wrap) = (fit.size, fit.wrap.clone());
        match wrap {
            Some((first, second)) => {
                // The two line centres sit half a line above and below the
                // unit centre, so the block stays centered on the plane point.
                let half = size as f32 * 0.5;
                let w1 = self.text.measure(&first, size as i32, 700) as f32;
                let w2 = self.text.measure(&second, size as i32, 700) as f32;
                match fill {
                    Some(f) => {
                        let widths = [w1, w2];
                        let f1 = crate::fullscreen::row_fill(f, &widths, 0);
                        let f2 = crate::fullscreen::row_fill(f, &widths, 1);
                        self.draw_text_fill(
                            &first,
                            sx,
                            sy - half,
                            size as f32,
                            700,
                            alpha,
                            true,
                            f1,
                        );
                        self.draw_text_fill(
                            &second,
                            sx,
                            sy + half,
                            size as f32,
                            700,
                            alpha,
                            true,
                            f2,
                        );
                    }
                    None => {
                        self.draw_text(&first, sx, sy - half, size as f32, 700, alpha, true);
                        self.draw_text(&second, sx, sy + half, size as f32, 700, alpha, true);
                    }
                }
            }
            None => match fill {
                Some(f) => {
                    let width = self.text.measure(text, size as i32, 700) as f32;
                    self.draw_text_fill(text, sx, sy, size as f32, 700, alpha, true, f * width);
                }
                None => self.draw_text(text, sx, sy, size as f32, 700, alpha, true),
            },
        }
    }

    /// The 2.1 light trail: the camera's own path from the previous point to
    /// the current one, drawn as a fading comet tail under the arriving word.
    /// The curve and the pen-per-segment rule are shared with the GDI painter,
    /// so both renderers draw the same stroke.
    ///
    /// A path geometry cannot be rewritten once closed (D2DERR_WRONG_STATE),
    /// so each alpha bucket builds its geometry per draw. The trail only draws
    /// while the camera travels, a few hundred ms per unit.
    fn trail(&mut self, doc: &DocCache, index: usize, cam: motion::Camera, cx: f32, cy: f32) {
        let (pax, pay) = doc.track.point(index - 1);
        let (pbx, pby) = doc.track.point(index);
        let points = trail_points(
            (cx + pax - cam.x, cy + pay - cam.y),
            (cx + pbx - cam.x, cy + pby - cam.y),
        );
        for step in 0..TRAIL_PENS {
            let Ok(geometry) = (unsafe { self.factory.CreatePathGeometry() }) else {
                continue;
            };
            let Ok(sink) = (unsafe { geometry.Open() }) else {
                continue;
            };
            let mut started = false;
            for k in 1..=TRAIL_STEPS {
                if trail_pen(k) != step {
                    continue;
                }
                if !started {
                    let p = points[k - 1];
                    unsafe {
                        sink.BeginFigure(Vector2 { X: p.0, Y: p.1 }, D2D1_FIGURE_BEGIN_HOLLOW)
                    };
                    started = true;
                }
                let p = points[k];
                unsafe { sink.AddLine(Vector2 { X: p.0, Y: p.1 }) };
            }
            if !started {
                continue;
            }
            unsafe {
                sink.EndFigure(D2D1_FIGURE_END_OPEN);
                let _ = sink.Close();
                self.brush.SetColor(&self.ink);
                self.brush.SetOpacity(trail_pen_alpha(step));
                self.d2d.DrawGeometry(
                    &geometry,
                    &self.brush,
                    TRAIL_WIDTH,
                    None::<&ID2D1StrokeStyle>,
                );
            }
        }
    }

    /// Draw one run in the theme ink. `x` is the anchor, `y` the vertical
    /// centre.
    #[allow(clippy::too_many_arguments)]
    fn draw_text(
        &mut self,
        text: &str,
        x: f32,
        y: f32,
        px: f32,
        weight: i32,
        opacity: f32,
        center: bool,
    ) {
        let ink = self.ink;
        self.draw_text_in(text, x, y, px, weight, opacity, center, ink);
    }

    /// Draw one run in an explicit colour.
    #[allow(clippy::too_many_arguments)]
    fn draw_text_in(
        &mut self,
        text: &str,
        x: f32,
        y: f32,
        px: f32,
        weight: i32,
        opacity: f32,
        center: bool,
        color: D2D1_COLOR_F,
    ) {
        if text.is_empty() {
            return;
        }
        let px = px.round().max(8.0) as i32;
        let Some(layout) = self.text.layout(text, px, weight) else {
            return;
        };
        let mut metrics = DWRITE_TEXT_METRICS::default();
        unsafe {
            let _ = layout.GetMetrics(&mut metrics);
        };
        let x = if center { x - metrics.width * 0.5 } else { x };
        let y = y - metrics.height * 0.5;
        unsafe {
            self.brush.SetColor(&color);
            self.brush.SetOpacity(opacity);
            self.d2d.DrawTextLayout(
                Vector2 { X: x, Y: y },
                &layout,
                &self.brush,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
            );
        }
    }

    /// Draw one run karaoke-filled: the whole run dim, the sung prefix at full
    /// strength in the theme accent. `filled` is the sung width in pixels from
    /// the run's left edge, so the caller can sweep a wrapped unit row by row.
    #[allow(clippy::too_many_arguments)]
    fn draw_text_fill(
        &mut self,
        text: &str,
        x: f32,
        y: f32,
        px: f32,
        weight: i32,
        opacity: f32,
        center: bool,
        filled: f32,
    ) {
        let ink = self.ink;
        self.draw_text_in(text, x, y, px, weight, opacity * 0.5, center, ink);
        if filled <= 0.0 {
            return;
        }
        let px_round = px.round().max(8.0) as i32;
        let Some(layout) = self.text.layout(text, px_round, weight) else {
            return;
        };
        let mut metrics = DWRITE_TEXT_METRICS::default();
        unsafe {
            let _ = layout.GetMetrics(&mut metrics);
        };
        let left = if center { x - metrics.width * 0.5 } else { x };
        let rect = D2D_RECT_F {
            left,
            top: y - metrics.height,
            right: left + filled,
            bottom: y + metrics.height,
        };
        unsafe {
            self.d2d
                .PushAxisAlignedClip(&rect, D2D1_ANTIALIAS_MODE_ALIASED);
        }
        let accent = self.accent;
        self.draw_text_in(text, x, y, px, weight, opacity, center, accent);
        unsafe { self.d2d.PopAxisAlignedClip() };
    }

    /// Truncate `text` on an ellipsis so it cannot run into the Esc hint.
    fn fit(&mut self, text: &str, px: i32, max_w: f32) -> String {
        if self.text.measure(text, px, 400) as f32 <= max_w {
            return text.to_string();
        }
        let mut out = String::new();
        for ch in text.chars() {
            let mut probe = out.clone();
            probe.push(ch);
            probe.push('…');
            if self.text.measure(&probe, px, 400) as f32 > max_w {
                break;
            }
            out.push(ch);
        }
        out.push('…');
        out
    }

    /// Follow the window's client size. A resize only happens on a display
    /// change while fullscreen; no target is bound between frames, so the
    /// buffers have no reference from this thread when they are resized.
    fn resize_if_needed(&mut self) {
        let Some(size) = client_size(self.hwnd) else {
            return;
        };
        if size == self.size || size.0 == 0 || size.1 == 0 {
            return;
        }
        // ResizeBuffers refuses to run while any back-buffer reference is
        // alive, and the cached views are exactly that.
        self.rtvs.clear();
        self.rtv_size = (0, 0);
        match unsafe {
            self.swap.ResizeBuffers(
                0,
                size.0,
                size.1,
                DXGI_FORMAT_UNKNOWN,
                DXGI_SWAP_CHAIN_FLAG(0),
            )
        } {
            Ok(()) => self.size = size,
            Err(err) => crate::trace(&format!(
                "d3d11 resize to {}x{} failed: {err}; keeping {}x{}",
                size.0, size.1, self.size.0, self.size.1
            )),
        }
    }
}

// --- liquid background -----------------------------------------------------

/// The shader source, compiled when a D3D session starts (never in a test
/// only): a compile error fails the session, and the GDI painter takes over.
const LIQUID_HLSL: &str = include_str!("shaders/liquid.hlsl");

/// The composite shader, compiled with the liquid pair: it samples the text
/// layer over the backdrop.
const COMPOSITE_HLSL: &str = include_str!("shaders/composite.hlsl");

/// One frame of backdrop inputs, all advanced on the render thread.
#[derive(Clone, Copy)]
struct LiquidFrame {
    /// Gradient stops as `0xRRGGBB`.
    palette: [u32; 4],
    /// Drift angle in radians, from wall time only.
    drift: f32,
    /// Onset ripple, 0..1 (1 = finished).
    ripple_phase: f32,
    /// Clamped bass energy, 0..1.
    bass_amp: f32,
}

/// The shader's constant buffer, `cbuffer Params` in `liquid.hlsl`. `#[repr(C)]`
/// with only `float4`s: the layout is the HLSL packing rule (16-byte slots).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct LiquidParams {
    stops: [[f32; 4]; 4],
    /// drift, ripple phase, bass amp, aspect.
    motion: [f32; 4],
    /// reduced motion, centre darkening, seconds, unused.
    flags: [f32; 4],
}

impl LiquidParams {
    fn new(
        palette: [u32; 4],
        drift: f32,
        ripple_phase: f32,
        bass_amp: f32,
        aspect: f32,
        reduced: bool,
    ) -> Self {
        let stop = |c: u32| {
            [
                ((c >> 16) & 0xFF) as f32 / 255.0,
                ((c >> 8) & 0xFF) as f32 / 255.0,
                (c & 0xFF) as f32 / 255.0,
                1.0,
            ]
        };
        // Reduced motion is a still, dark gradient: no time warp, no bass.
        let (drift, ripple_phase, bass_amp) = if reduced {
            (0.0, 1.0, 0.0)
        } else {
            (
                drift,
                ripple_phase.clamp(0.0, 1.0),
                bass_amp.clamp(0.0, 1.0),
            )
        };
        Self {
            stops: palette.map(stop),
            motion: [drift, ripple_phase, bass_amp, aspect.max(0.01)],
            flags: [if reduced { 1.0 } else { 0.0 }, 1.0, 0.0, 0.0],
        }
    }
}

/// Drift angle for a wall time: the Mist drift rate, wrapped to one full
/// period so `sin`/`cos` keep their precision on a long session. Never the
/// playback clock, so a paused track still breathes.
fn drift_at(t_ms: u64) -> f32 {
    let turns = t_ms as f64 * 0.001 * crate::mist::DRIFT_PER_SEC as f64;
    (turns % std::f64::consts::TAU) as f32
}

/// Ripple phase from the last onset. The 0.6 s lifetime is the GDI Mist
/// ripple's (`mist::LIFE`): onsets come from the detector, not a beat grid, and
/// keeping one lifetime means the two renderers feel the same. It advances by
/// wall time, so it keeps moving between the 500 ms snapshot polls.
fn ripple_phase_at(start_ms: Option<u64>, t_ms: u64) -> f32 {
    match start_ms {
        Some(start) => (t_ms.saturating_sub(start) as f32 / (crate::mist::LIFE * 1000.0)).min(1.0),
        None => 1.0,
    }
}

/// Palette stops from the snapshot; an all-zero palette (a default snapshot)
/// keeps the Mist fallback rather than going black.
fn palette_or_mist(p: [u32; 4]) -> [u32; 4] {
    if p == [0; 4] {
        crate::palette::fallback().map(crate::palette::pack)
    } else {
        p
    }
}

/// An sRGB triple as a D2D colour.
fn d2d_color(c: [u8; 3]) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: c[0] as f32 / 255.0,
        g: c[1] as f32 / 255.0,
        b: c[2] as f32 / 255.0,
        a: 1.0,
    }
}

/// The karaoke fraction of the active unit when the plane is line timing, or
/// `None` for the word and forced planes (their units are whole words).
fn active_fill(doc: &DocCache, phase: MotionPhase, at: u64) -> Option<f32> {
    if doc.timing != crate::timing::RenderMode::Line {
        return None;
    }
    phase.index().map(|index| doc.track.unit_fill(index, at))
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer() as *const u8, blob.GetBufferSize())
    }
}

fn blob_text(blob: &ID3DBlob) -> String {
    String::from_utf8_lossy(blob_bytes(blob))
        .trim_end_matches('\0')
        .to_string()
}

/// Compile one entry point of [`LIQUID_HLSL`] with D3DCompile.
fn compile_stage(entry: &'static [u8], target: &'static [u8]) -> Result<ID3DBlob, String> {
    compile_source(LIQUID_HLSL.as_bytes(), c"liquid.hlsl", entry, target)
}

/// Compile one entry point of [`COMPOSITE_HLSL`] with D3DCompile.
fn compile_composite_stage(
    entry: &'static [u8],
    target: &'static [u8],
) -> Result<ID3DBlob, String> {
    compile_source(COMPOSITE_HLSL.as_bytes(), c"composite.hlsl", entry, target)
}

fn compile_source(
    src: &[u8],
    file: &CStr,
    entry: &'static [u8],
    target: &'static [u8],
) -> Result<ID3DBlob, String> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    let result = unsafe {
        D3DCompile(
            src.as_ptr() as *const c_void,
            src.len(),
            PCSTR::from_raw(file.as_ptr() as *const u8),
            None,
            None::<&ID3DInclude>,
            PCSTR::from_raw(entry.as_ptr()),
            PCSTR::from_raw(target.as_ptr()),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    result
        .map_err(|err| {
            let message = errors.as_ref().map(blob_text).unwrap_or_default();
            format!(
                "D3DCompile {}: {err}: {message}",
                String::from_utf8_lossy(&entry[..entry.len() - 1])
            )
        })
        .and_then(|()| code.ok_or_else(|| "D3DCompile: no bytecode".to_string()))
}

/// The rasterizer every fullscreen triangle wants: solid fill, no culling, no
/// depth, no scissor.
fn fullscreen_raster(device: &ID3D11Device) -> Result<ID3D11RasterizerState, String> {
    let desc = D3D11_RASTERIZER_DESC {
        FillMode: D3D11_FILL_SOLID,
        CullMode: D3D11_CULL_NONE,
        FrontCounterClockwise: BOOL(0),
        DepthBias: 0,
        DepthBiasClamp: 0.0,
        SlopeScaledDepthBias: 0.0,
        DepthClipEnable: BOOL(1),
        ScissorEnable: BOOL(0),
        MultisampleEnable: BOOL(0),
        AntialiasedLineEnable: BOOL(0),
    };
    let mut raster: Option<ID3D11RasterizerState> = None;
    unsafe { device.CreateRasterizerState(&desc, Some(&mut raster)) }
        .map_err(|err| format!("CreateRasterizerState: {err}"))?;
    raster.ok_or_else(|| "CreateRasterizerState: none".to_string())
}

/// The viewport a fullscreen pass covers.
fn fullscreen_viewport(size: (u32, u32)) -> D3D11_VIEWPORT {
    D3D11_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: size.0 as f32,
        Height: size.1 as f32,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    }
}

/// The liquid backdrop pipeline: shader pair, constant buffer and the one
/// rasterizer state the fullscreen pass needs. Lives inside the render thread's
/// `Presenter`, so it is released with the session.
struct Liquid {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cbuffer: ID3D11Buffer,
    raster: ID3D11RasterizerState,
    blend: ID3D11BlendState,
}

impl Liquid {
    fn new(device: &ID3D11Device) -> Result<Self, String> {
        let vs_code = compile_stage(b"VSMain\0", b"vs_5_0\0")?;
        let ps_code = compile_stage(b"PSMain\0", b"ps_5_0\0")?;
        let mut vs: Option<ID3D11VertexShader> = None;
        let mut ps: Option<ID3D11PixelShader> = None;
        unsafe {
            device.CreateVertexShader(
                blob_bytes(&vs_code),
                None::<&ID3D11ClassLinkage>,
                Some(&mut vs),
            )
        }
        .map_err(|err| format!("CreateVertexShader: {err}"))?;
        unsafe {
            device.CreatePixelShader(
                blob_bytes(&ps_code),
                None::<&ID3D11ClassLinkage>,
                Some(&mut ps),
            )
        }
        .map_err(|err| format!("CreatePixelShader: {err}"))?;
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<LiquidParams>() as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let mut cbuffer: Option<ID3D11Buffer> = None;
        unsafe { device.CreateBuffer(&desc, None, Some(&mut cbuffer)) }
            .map_err(|err| format!("CreateBuffer(constant): {err}"))?;
        // One triangle covers the screen; no culling, no depth, no scissor.
        let raster = fullscreen_raster(device)?;
        // Opaque: no blending, every channel written. The factors are the
        // identity even though blending is off: a zeroed descriptor carries
        // invalid D3D11_BLEND values and the AMD driver then drops the draw.
        let opaque = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: BOOL(0),
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_ZERO,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_ZERO,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let blend_desc = D3D11_BLEND_DESC {
            AlphaToCoverageEnable: BOOL(0),
            IndependentBlendEnable: BOOL(0),
            RenderTarget: [opaque; 8],
        };
        let mut blend: Option<ID3D11BlendState> = None;
        unsafe { device.CreateBlendState(&blend_desc, Some(&mut blend)) }
            .map_err(|err| format!("CreateBlendState: {err}"))?;
        Ok(Self {
            vs: vs.ok_or("CreateVertexShader: none")?,
            ps: ps.ok_or("CreatePixelShader: none")?,
            cbuffer: cbuffer.ok_or("CreateBuffer: none")?,
            raster,
            blend: blend.ok_or("CreateBlendState: none")?,
        })
    }

    /// Draw the fullscreen triangle into `rtv` and leave the render target
    /// unbound. No flush: the following composite issues its commands on the
    /// same context, and only the frame's last pass flushes.
    fn draw(
        &self,
        context: &ID3D11DeviceContext,
        rtv: &ID3D11RenderTargetView,
        params: LiquidParams,
        size: (u32, u32),
    ) -> Result<(), String> {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            context.Map(
                &self.cbuffer,
                0,
                D3D11_MAP_WRITE_DISCARD,
                0,
                Some(&mut mapped),
            )
        }
        .map_err(|err| format!("Map(constant): {err}"))?;
        unsafe {
            std::ptr::copy_nonoverlapping(
                &params as *const LiquidParams as *const u8,
                mapped.pData as *mut u8,
                std::mem::size_of::<LiquidParams>(),
            );
            context.Unmap(&self.cbuffer, 0);

            context.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None::<&ID3D11DepthStencilView>);
            context.RSSetViewports(Some(&[fullscreen_viewport(size)]));
            context.RSSetState(&self.raster);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            // The VS takes only SV_VertexID: there is nothing to describe.
            context.IASetInputLayout(None::<&ID3D11InputLayout>);
            context.VSSetShader(&self.vs, None);
            context.PSSetShader(&self.ps, None);
            let cb = [Some(self.cbuffer.clone())];
            context.VSSetConstantBuffers(0, Some(&cb));
            context.PSSetConstantBuffers(0, Some(&cb));
            // Explicit opaque state, with every sample enabled: a zero sample
            // mask silently drops all writes.
            context.OMSetBlendState(&self.blend, None, u32::MAX);
            context.Draw(3, 0);
            // The composite owns the next pass: leave no target bound.
            context.OMSetRenderTargets(None, None::<&ID3D11DepthStencilView>);
        }
        Ok(())
    }
}

/// The text-layer composite: one fullscreen triangle that samples the layer
/// and blends it, premultiplied, over the liquid backdrop.
struct Composite {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    raster: ID3D11RasterizerState,
    blend: ID3D11BlendState,
}

impl Composite {
    fn new(device: &ID3D11Device) -> Result<Self, String> {
        let vs_code = compile_composite_stage(b"VSMain\0", b"vs_5_0\0")?;
        let ps_code = compile_composite_stage(b"PSMain\0", b"ps_5_0\0")?;
        let mut vs: Option<ID3D11VertexShader> = None;
        let mut ps: Option<ID3D11PixelShader> = None;
        unsafe {
            device.CreateVertexShader(
                blob_bytes(&vs_code),
                None::<&ID3D11ClassLinkage>,
                Some(&mut vs),
            )
        }
        .map_err(|err| format!("CreateVertexShader(composite): {err}"))?;
        unsafe {
            device.CreatePixelShader(
                blob_bytes(&ps_code),
                None::<&ID3D11ClassLinkage>,
                Some(&mut ps),
            )
        }
        .map_err(|err| format!("CreatePixelShader(composite): {err}"))?;
        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MipLODBias: 0.0,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            BorderColor: [0.0; 4],
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
        };
        let mut sampler: Option<ID3D11SamplerState> = None;
        unsafe { device.CreateSamplerState(&sampler_desc, Some(&mut sampler)) }
            .map_err(|err| format!("CreateSamplerState: {err}"))?;
        let raster = fullscreen_raster(device)?;
        // Premultiplied source-over: the layer carries ink already multiplied
        // by coverage, so ONE + INV_SRC_ALPHA is the whole rule.
        let premultiplied = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: BOOL(1),
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let blend_desc = D3D11_BLEND_DESC {
            AlphaToCoverageEnable: BOOL(0),
            IndependentBlendEnable: BOOL(0),
            RenderTarget: [premultiplied; 8],
        };
        let mut blend: Option<ID3D11BlendState> = None;
        unsafe { device.CreateBlendState(&blend_desc, Some(&mut blend)) }
            .map_err(|err| format!("CreateBlendState(composite): {err}"))?;
        Ok(Self {
            vs: vs.ok_or("CreateVertexShader(composite): none")?,
            ps: ps.ok_or("CreatePixelShader(composite): none")?,
            sampler: sampler.ok_or("CreateSamplerState: none")?,
            raster,
            blend: blend.ok_or("CreateBlendState(composite): none")?,
        })
    }

    /// Draw the layer over `rtv`. This is the frame's last pass, so it is the
    /// one place that flushes: the commands are submitted before Present
    /// blocks at vsync.
    fn draw(
        &self,
        context: &ID3D11DeviceContext,
        rtv: &ID3D11RenderTargetView,
        layer: &ID3D11ShaderResourceView,
        size: (u32, u32),
    ) -> Result<(), String> {
        unsafe {
            context.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None::<&ID3D11DepthStencilView>);
            context.RSSetViewports(Some(&[fullscreen_viewport(size)]));
            context.RSSetState(&self.raster);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.IASetInputLayout(None::<&ID3D11InputLayout>);
            context.VSSetShader(&self.vs, None);
            context.PSSetShader(&self.ps, None);
            context.PSSetShaderResources(0, Some(&[Some(layer.clone())]));
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.OMSetBlendState(&self.blend, None, u32::MAX);
            context.Draw(3, 0);
            // Leave nothing bound for the next pass or Present.
            context.PSSetShaderResources(0, Some(&[None]));
            context.OMSetRenderTargets(None, None::<&ID3D11DepthStencilView>);
            context.Flush();
        }
        Ok(())
    }
}

const NO_TIMED: &str = "No timed lyrics for this track";
const NO_LYRICS: &str = "No lyrics for this track";

// --- text ------------------------------------------------------------------

struct TextSlot {
    px: i32,
    weight: i32,
    format: IDWriteTextFormat,
}

/// Recently shaped layouts. The visible window repeats for many vsyncs, and
/// re-shaping it every frame was most of the D2D port's CPU cost.
struct LayoutSlot {
    text: String,
    px: i32,
    weight: i32,
    layout: IDWriteTextLayout,
}

const LAYOUT_CACHE: usize = 24;

/// DWrite text: formats cached per (size, weight), layouts in a small ring.
struct TextEngine {
    factory: IDWriteFactory,
    family: Vec<u16>,
    locale: Vec<u16>,
    formats: Vec<TextSlot>,
    layouts: Vec<LayoutSlot>,
    layout_next: usize,
}

impl TextEngine {
    fn new(factory: IDWriteFactory) -> Result<Self, String> {
        let locale = wide("en-us");
        for name in [FONT_FAMILY, FONT_FAMILY_FALLBACK] {
            let family = wide(name);
            let format = unsafe {
                factory.CreateTextFormat(
                    PCWSTR::from_raw(family.as_ptr()),
                    None::<&IDWriteFontCollection>,
                    DWRITE_FONT_WEIGHT(400),
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    12.0,
                    PCWSTR::from_raw(locale.as_ptr()),
                )
            };
            if let Ok(format) = format {
                return Ok(Self {
                    factory,
                    family,
                    locale,
                    formats: vec![TextSlot {
                        px: 12,
                        weight: 400,
                        format,
                    }],
                    layouts: Vec::new(),
                    layout_next: 0,
                });
            }
        }
        Err("CreateTextFormat: no usable UI font".into())
    }

    fn format(&mut self, px: i32, weight: i32) -> Result<IDWriteTextFormat, String> {
        if let Some(slot) = self
            .formats
            .iter()
            .find(|slot| slot.px == px && slot.weight == weight)
        {
            return Ok(slot.format.clone());
        }
        let format = unsafe {
            self.factory.CreateTextFormat(
                PCWSTR::from_raw(self.family.as_ptr()),
                None::<&IDWriteFontCollection>,
                DWRITE_FONT_WEIGHT(weight),
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                px as f32,
                PCWSTR::from_raw(self.locale.as_ptr()),
            )
        }
        .map_err(|err| format!("CreateTextFormat({px}, {weight}): {err}"))?;
        unsafe {
            let _ = format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        }
        self.formats.push(TextSlot {
            px,
            weight,
            format: format.clone(),
        });
        Ok(format)
    }

    fn layout(&mut self, text: &str, px: i32, weight: i32) -> Option<IDWriteTextLayout> {
        if let Some(slot) = self
            .layouts
            .iter()
            .find(|slot| slot.px == px && slot.weight == weight && slot.text == text)
        {
            return Some(slot.layout.clone());
        }
        let format = self.format(px, weight).ok()?;
        let wide: Vec<u16> = text.encode_utf16().collect();
        let layout = unsafe {
            self.factory
                .CreateTextLayout(&wide, &format, MEASURE_MAX, MEASURE_MAX)
        }
        .ok()?;
        // The 2.3 wrap decides line breaks; a layout never wraps on its own.
        unsafe {
            let _ = layout.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        };
        let slot = LayoutSlot {
            text: text.to_string(),
            px,
            weight,
            layout: layout.clone(),
        };
        if self.layouts.len() < LAYOUT_CACHE {
            self.layouts.push(slot);
        } else {
            self.layouts[self.layout_next] = slot;
            self.layout_next = (self.layout_next + 1) % LAYOUT_CACHE;
        }
        Some(layout)
    }

    /// Width of `text` at `px`, rounded up so a borderline run is never
    /// reported as fitting when it overflows by a fraction.
    fn measure(&mut self, text: &str, px: i32, weight: i32) -> i32 {
        let Some(layout) = self.layout(text, px, weight) else {
            return 0;
        };
        let mut metrics = DWRITE_TEXT_METRICS::default();
        if unsafe { layout.GetMetrics(&mut metrics) }.is_err() {
            return 0;
        }
        metrics.width.ceil() as i32
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// --- document cache --------------------------------------------------------

/// The render thread's copy of the lyric plane: rebuilt only when the UI
/// thread publishes a new document, exactly like the GDI painter's
/// `TrackCache`, but owned by this thread.
#[derive(Default)]
struct DocCache {
    doc_gen: u64,
    track_gen: u64,
    title: String,
    lyrics: Option<Arc<Lyrics>>,
    /// The timing plane this document was built as.
    timing: crate::timing::RenderMode,
    track: motion::Track,
    /// The surface the plane's word widths were measured on. A resize rebuilds
    /// them: positions are a function of the drawn extents.
    size: (u32, u32),
}

impl DocCache {
    fn update(
        &mut self,
        cell: &DocumentCell,
        snap: &Snapshot,
        size: (u32, u32),
        measure: &mut dyn FnMut(&str) -> f32,
    ) {
        if snap.doc_gen == self.doc_gen && self.size == size {
            return;
        }
        let Some(doc) = cell.load() else {
            return;
        };
        // The snapshot is stored after the document, so a mismatch only means
        // a newer document is already in the cell: take it on the next frame.
        if doc.doc_gen != snap.doc_gen {
            return;
        }
        self.doc_gen = doc.doc_gen;
        self.track_gen = doc.track_gen;
        self.title = doc.title.clone();
        self.lyrics = doc.lyrics.clone();
        self.timing = doc.timing;
        self.size = size;
        let (synth, line_spans) = self.timing.plane_flags();
        self.track = match self.lyrics.as_deref() {
            Some(lyrics) if lyrics.is_synced() => {
                motion::Track::from_lyrics_measured_mode(lyrics, synth, line_spans, measure)
            }
            _ => motion::Track::default(),
        };
        // The GDI TrackCache's line, from the same inputs. Only one of the two
        // renderers runs at a time, so it is never duplicated.
        if self.lyrics.as_deref().is_some_and(|l| l.is_synced())
            && std::env::var_os("ISLAND_TRACE").is_some()
        {
            crate::trace(&format!(
                "fullscreen track key={} units={} word_timed={} synth={} line_units={} mode={}",
                self.track_gen,
                self.track.len(),
                self.track.is_word_timed(),
                self.track.is_synthesized(),
                self.track.is_line_units(),
                self.timing.label()
            ));
        }
    }
}

// --- device ----------------------------------------------------------------

fn create_device() -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    let levels = [
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let mut level = D3D_FEATURE_LEVEL(0);
    unsafe {
        D3D11CreateDevice(
            None::<&IDXGIAdapter>,
            // Hardware only: WARP would hide "no GPU" behind a slow software
            // device, so a failure here falls back to the GDI painter instead.
            D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut level),
            Some(&mut context),
        )
        .map_err(|err| format!("D3D11CreateDevice: {err}"))?;
    }
    let device = device.ok_or("D3D11CreateDevice: no device")?;
    let context = context.ok_or("D3D11CreateDevice: no immediate context")?;
    crate::trace(&format!("d3d11 device level={}", level.0));
    Ok((device, context))
}

fn create_swapchain(
    hwnd: HWND,
    size: (u32, u32),
    device: &ID3D11Device,
) -> Result<IDXGISwapChain1, String> {
    let factory: IDXGIFactory2 = unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)) }
        .map_err(|err| format!("CreateDXGIFactory2: {err}"))?;
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: size.0,
        Height: size.1,
        // BGRA: the format D2D draws text into without a conversion.
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        Stereo: windows::core::BOOL(0),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: 0,
    };
    unsafe { factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None::<&IDXGIOutput>) }
        .map_err(|err| format!("CreateSwapChainForHwnd: {err}"))
}

fn client_size(hwnd: HWND) -> Option<(u32, u32)> {
    let mut rc: RECT = unsafe { std::mem::zeroed() };
    if unsafe { GetClientRect(hwnd.0, &mut rc) } == 0 {
        return None;
    }
    Some((
        (rc.right - rc.left).max(0) as u32,
        (rc.bottom - rc.top).max(0) as u32,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(i: u64) -> Snapshot {
        Snapshot {
            valid: i != 0,
            at_ms: i,
            raw_ms: i * 2,
            published_ms: i * 3,
            lyric_offset: i as f32,
            track_offset: -(i as f32),
            hud_until_ms: i * 7,
            hud_offset_ms: (i as f32) * 0.5,
            is_playing: i % 2 == 0,
            held_at_end: i % 4 < 2,
            track_gen: i,
            doc_gen: i * 5,
            beat_seq: i as u32,
            onset_peak: i as f32,
            bass_energy: i as f32,
            palette: [i as u32; 4],
            theme: (i % 3) as u32,
            controls_until_ms: i * 11,
            controls_flags: (i % 2) as u32,
        }
    }

    #[test]
    fn a_snapshot_round_trips() {
        let cell = SnapshotCell::new();
        assert_eq!(cell.load(), Snapshot::default());
        cell.store(sample(7));
        assert_eq!(cell.load(), sample(7));
    }

    #[test]
    fn sequential_updates_are_read_back_in_order() {
        let cell = SnapshotCell::new();
        for i in 1..=1_000u64 {
            cell.store(sample(i));
            assert_eq!(cell.load(), sample(i));
        }
    }

    /// The seqlock contract: while a writer overwrites the cell, a reader sees
    /// the old snapshot or the new one, never a mix. Every field of `sample(i)`
    /// derives from `i`, so a torn read shows up as disagreement between them.
    #[test]
    fn a_reader_never_sees_a_torn_snapshot() {
        const FRAMES: u64 = 50_000;
        let cell = Arc::new(SnapshotCell::new());
        let writer = {
            let cell = Arc::clone(&cell);
            std::thread::spawn(move || {
                for i in 1..=FRAMES {
                    cell.store(sample(i));
                }
            })
        };
        let mut reads = 0u64;
        loop {
            let snap = cell.load();
            if snap.at_ms == 0 {
                // The initial value, not a written sample.
                continue;
            }
            assert!(snap.valid);
            assert_eq!(snap.at_ms, snap.track_gen, "fields from different writes");
            assert_eq!(snap.raw_ms, snap.at_ms * 2);
            assert_eq!(snap.published_ms, snap.at_ms * 3);
            assert_eq!(snap.doc_gen, snap.at_ms * 5);
            assert_eq!(snap.lyric_offset, snap.at_ms as f32);
            assert_eq!(snap.track_offset, -(snap.at_ms as f32));
            assert_eq!(snap.hud_until_ms, snap.at_ms * 7);
            assert_eq!(snap.hud_offset_ms, (snap.at_ms as f32) * 0.5);
            assert_eq!(snap.beat_seq, snap.at_ms as u32);
            assert_eq!(snap.onset_peak, snap.at_ms as f32);
            assert_eq!(snap.bass_energy, snap.at_ms as f32);
            assert_eq!(snap.palette, [snap.at_ms as u32; 4]);
            assert_eq!(snap.theme, (snap.at_ms % 3) as u32);
            assert_eq!(snap.controls_until_ms, snap.at_ms * 11);
            assert_eq!(snap.controls_flags, (snap.at_ms % 2) as u32);
            assert_eq!(snap.is_playing, snap.at_ms % 2 == 0);
            assert_eq!(snap.held_at_end, snap.at_ms % 4 < 2);
            reads += 1;
            if snap.at_ms == FRAMES {
                break;
            }
        }
        writer.join().unwrap();
        assert!(reads > 0);
    }

    /// The renderer reconstructs the clock's linear estimate between polls,
    /// and freezes it when the clock is not advancing.
    #[test]
    fn a_published_position_advances_only_while_the_clock_runs() {
        assert_eq!(advance_ms(1_000, 500, 800, true, false), 1_300);
        assert_eq!(advance_ms(1_000, 500, 800, false, false), 1_000, "paused");
        assert_eq!(advance_ms(1_000, 500, 800, true, true), 1_000, "held end");
        // A snapshot published after "now" (another thread's later sample)
        // never moves the position backwards.
        assert_eq!(advance_ms(1_000, 900, 800, true, false), 1_000);
    }

    /// The scene key rounds what the eye cannot resolve, so nearby frames
    /// share one drawing, but it never merges two units or two pixel positions.
    #[test]
    fn the_scene_key_quantizes_without_merging_structure() {
        // Opacities step in 1/32 (window) and 1/16 (phase).
        assert_eq!(
            q_alpha(0.50, SCENE_ALPHA_STEPS),
            q_alpha(0.51, SCENE_ALPHA_STEPS)
        );
        assert_ne!(
            q_alpha(0.50, SCENE_ALPHA_STEPS),
            q_alpha(0.56, SCENE_ALPHA_STEPS)
        );
        // The camera rounds to whole pixels and keeps its settle bucket.
        let a = q_cam(motion::Camera {
            x: 100.2,
            y: 50.4,
            settled: 0.50,
        });
        let b = q_cam(motion::Camera {
            x: 100.4,
            y: 50.2,
            settled: 0.51,
        });
        assert_eq!(a, b);
        assert_ne!(
            a,
            q_cam(motion::Camera {
                x: 101.2,
                y: 50.4,
                settled: 0.50,
            })
        );
        // Two different units never share a key, even at the same alpha.
        assert_ne!(
            q_phase(MotionPhase::Active {
                index: 3,
                alpha: 0.5
            }),
            q_phase(MotionPhase::Active {
                index: 4,
                alpha: 0.5
            })
        );
        assert_eq!(q_phase(MotionPhase::Idle), MotionPhase::Idle);
    }

    /// The 3.4b split: the text layer is keyed on the text state alone. The
    /// backdrop advancing (drift, ripple phase, bass) must never repaint it,
    /// while a text change must. The exhaustive destructure is the guard:
    /// adding a backdrop field to `TextKey` stops this test compiling.
    #[test]
    fn the_text_layer_key_ignores_the_backdrop() {
        let cam = motion::Camera {
            x: 100.0,
            y: 50.0,
            settled: 0.5,
        };
        let mut items = [(0usize, 0.0f32); motion::VisibleWindow::MAX];
        items[0] = (3, 0.5);
        let text = |phase| TextKey {
            doc_gen: 7,
            size: (1920, 1080),
            phase,
            cam,
            items,
            len: 1,
            message: None,
            trail: false,
            theme: 0,
            fill: None,
        };
        let active = MotionPhase::Active {
            index: 3,
            alpha: 0.5,
        };
        let key = text(active);
        let TextKey {
            doc_gen,
            size,
            phase,
            cam,
            items,
            len,
            message,
            trail,
            theme,
            fill,
        } = key;
        // Every field is text state: nothing of the backdrop is in here.
        assert_eq!(
            (doc_gen, size, len, message, trail, theme, fill),
            (7, (1920, 1080), 1, None, false, 0, None)
        );
        assert_eq!(phase, active);
        assert_eq!(items[0], (3, 0.5));
        assert_eq!(cam.x, 100.0);

        // Two frames a second apart: drift advanced, a ripple mid-ring, loud
        // bass and a new palette. The backdrop did change...
        let still = LiquidFrame {
            palette: [1, 2, 3, 4],
            drift: 0.0,
            ripple_phase: 1.0,
            bass_amp: 0.0,
        };
        let moving = LiquidFrame {
            palette: [9, 8, 7, 6],
            drift: 2.5,
            ripple_phase: 0.2,
            bass_amp: 0.9,
        };
        assert_ne!(still.drift, moving.drift);
        assert_ne!(still.ripple_phase, moving.ripple_phase);
        assert_ne!(still.bass_amp, moving.bass_amp);
        // ...but the layer's key did not: same text, same layer.
        assert_eq!(key, text(active));

        // Every text input still invalidates it.
        assert_ne!(
            key,
            text(MotionPhase::Active {
                index: 4,
                alpha: 0.5
            })
        );
        assert_ne!(
            key,
            TextKey {
                cam: motion::Camera { x: 101.0, ..cam },
                ..text(active)
            }
        );
        assert_ne!(
            key,
            TextKey {
                items: [(4, 0.5); motion::VisibleWindow::MAX],
                ..text(active)
            }
        );
        assert_ne!(
            key,
            TextKey {
                trail: true,
                ..text(active)
            }
        );
        assert_ne!(
            key,
            TextKey {
                message: Some(NO_TIMED),
                ..text(active)
            }
        );
        assert_ne!(
            key,
            TextKey {
                doc_gen: 8,
                ..text(active)
            }
        );
        assert_ne!(
            key,
            TextKey {
                size: (1280, 720),
                ..text(active)
            }
        );
    }

    /// The non-Copy handoff: the latest document is always the one loaded,
    /// and a reader on another thread sees a complete document.
    #[test]
    fn the_document_cell_hands_the_latest_document_across_threads() {
        let cell = Arc::new(DocumentCell::new());
        assert!(cell.load().is_none());
        cell.store(Document {
            doc_gen: 1,
            track_gen: 2,
            lyrics: None,
            timing: crate::timing::RenderMode::Forced,
            title: "first".into(),
        });
        let read = cell.load().expect("a document");
        assert_eq!((read.doc_gen, read.track_gen), (1, 2));
        assert_eq!(read.title, "first");

        let reader_cell = Arc::clone(&cell);
        let reader = std::thread::spawn(move || reader_cell.load().expect("a document"));
        cell.store(Document {
            doc_gen: 3,
            track_gen: 4,
            lyrics: None,
            timing: crate::timing::RenderMode::Line,
            title: "second".into(),
        });
        let doc = reader.join().unwrap();
        // Either whole document, never a mix of the two.
        assert!(
            (doc.doc_gen == 1 && doc.title == "first")
                || (doc.doc_gen == 3 && doc.title == "second"),
            "{:?}",
            (doc.doc_gen, doc.title.as_str())
        );
    }

    /// The DWrite measurement is a real text measurement: wider at a bigger
    /// size, and the 2.3 ladder picks a rung where the text actually fits.
    #[test]
    fn dwrite_measures_and_the_ladder_picks_a_fitting_rung() {
        let dwrite: IDWriteFactory =
            unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }.expect("DWrite");
        let mut text = TextEngine::new(dwrite).expect("text engine");
        let big = text.measure("evening", 190, 700);
        let small = text.measure("evening", 48, 700);
        assert!(small > 0, "DWrite measured nothing");
        assert!(big > small, "bigger type must be wider: {big} vs {small}");

        let max = 500;
        let mut measure = |s: &str, px: i32| text.measure(s, px, 700);
        let size = fit_font_size("evening", max, 1080, &mut measure);
        assert!(
            (48..190).contains(&size),
            "500 px cannot hold 190 px type, 48 can: got {size}"
        );
        assert!(text.measure("evening", size as i32, 700) <= max);
    }

    /// The wrap port keeps 2.3's contract through DWrite: every word is kept,
    /// both lines fit, and no single word is split.
    #[test]
    fn dwrite_wraps_a_long_line_without_losing_words() {
        let dwrite: IDWriteFactory =
            unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }.expect("DWrite");
        let mut text = TextEngine::new(dwrite).expect("text engine");
        let line = "one two three four five six seven eight nine ten";
        let (first, second) = {
            let mut measure = |s: &str, px: i32| text.measure(s, px, 700);
            wrap_two_lines(line, 700, 48, &mut measure)
        }
        .expect("700 px cannot hold the line at 48");
        assert_eq!(format!("{first} {second}"), line, "no word is lost");
        assert!(text.measure(&first, 48, 700) <= 700);
        assert!(text.measure(&second, 48, 700) <= 700);
        let mut measure = |s: &str, px: i32| text.measure(s, px, 700);
        assert_eq!(
            wrap_two_lines("UNFORGETTABLE", 10, 48, &mut measure),
            None,
            "a single word is never split"
        );
    }

    /// The HLSL compiles against the real d3dcompiler_47.dll: the same call the
    /// presenter makes at startup, so a broken shader fails the tests instead
    /// of silently falling back at runtime.
    #[test]
    fn the_liquid_shader_compiles() {
        compile_stage(b"VSMain\0", b"vs_5_0\0").expect("vertex shader");
        compile_stage(b"PSMain\0", b"ps_5_0\0").expect("pixel shader");
    }

    /// The composite shader compiles against the same real compiler: a broken
    /// one fails the session (GDI fallback), so the tests must catch it.
    #[test]
    fn the_composite_shader_compiles() {
        compile_composite_stage(b"VSMain\0", b"vs_5_0\0").expect("vertex shader");
        compile_composite_stage(b"PSMain\0", b"ps_5_0\0").expect("pixel shader");
    }

    /// The whole liquid pass on a real device, read back: the shader, the
    /// constant buffer, the states and the fullscreen triangle all have to work
    /// together before a single pixel changes. Skips without a D3D11 device.
    #[test]
    fn the_liquid_pass_draws_the_palette_into_a_texture() {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_USAGE_STAGING,
        };
        let Ok((device, context)) = create_device() else {
            eprintln!("skipping: no D3D11 hardware device");
            return;
        };
        let liquid = Liquid::new(&device).expect("pipeline");
        let size = (64u32, 36u32);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut target: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut target)) }.expect("target");
        let target = target.expect("target");
        let palette = [
            [0x80, 0x40, 0x20],
            [0x60, 0x50, 0x90],
            [0x50, 0x70, 0x40],
            [0x70, 0x60, 0x80],
        ]
        .map(crate::palette::pack);
        let params =
            LiquidParams::new(palette, 0.7, 0.5, 0.4, size.0 as f32 / size.1 as f32, false);
        let mut rtv: Option<ID3D11RenderTargetView> = None;
        unsafe { device.CreateRenderTargetView(&target, None, Some(&mut rtv)) }.expect("rtv");
        liquid
            .draw(&context, &rtv.expect("rtv"), params, size)
            .expect("draw");

        // Read back through a staging copy.
        let mut stage_desc = desc;
        stage_desc.Usage = D3D11_USAGE_STAGING;
        stage_desc.BindFlags = 0;
        stage_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&stage_desc, None, Some(&mut staging)) }.expect("staging");
        let staging = staging.expect("staging");
        unsafe { context.CopyResource(&staging, &target) };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }.expect("map");
        let mut max = 0u8;
        let mut lit = 0;
        for y in 0..size.1 as usize {
            let row = unsafe {
                std::slice::from_raw_parts(
                    (mapped.pData as *const u8).add(y * mapped.RowPitch as usize),
                    size.0 as usize * 4,
                )
            };
            for px in row.chunks_exact(4) {
                max = max.max(px[0]).max(px[1]).max(px[2]);
                if px[..3].iter().any(|&c| c > 0) {
                    lit += 1;
                }
            }
        }
        unsafe { context.Unmap(&staging, 0) };
        assert!(lit > 0, "the liquid pass drew nothing");
        assert!(max > 20, "the liquid pass drew black (max {max})");
    }

    /// The composite pass on a real device, read back: a premultiplied
    /// half-transparent red layer over opaque blue has to land exactly on the
    /// source-over result, which exercises the sampler, the SRV and the blend
    /// state together. Skips without a D3D11 device.
    #[test]
    fn the_composite_blends_the_text_layer_over_the_backdrop() {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_USAGE_STAGING,
        };
        let Ok((device, context)) = create_device() else {
            eprintln!("skipping: no D3D11 hardware device");
            return;
        };
        let composite = Composite::new(&device).expect("pipeline");
        let size = (64u32, 36u32);
        let make = |bind: u32| {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: size.0,
                Height: size.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: bind,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut texture: Option<ID3D11Texture2D> = None;
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }.expect("texture");
            texture.expect("texture")
        };
        let rtv = |texture: &ID3D11Texture2D| {
            let mut view: Option<ID3D11RenderTargetView> = None;
            unsafe { device.CreateRenderTargetView(texture, None, Some(&mut view)) }.expect("rtv");
            view.expect("rtv")
        };
        let backdrop = make(D3D11_BIND_RENDER_TARGET.0 as u32);
        let layer = make((D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32);
        // Opaque blue backdrop; half-transparent red text, premultiplied as
        // D2D leaves it on a transparent layer.
        unsafe { context.ClearRenderTargetView(&rtv(&backdrop), &[0.0, 0.0, 1.0, 1.0]) };
        unsafe { context.ClearRenderTargetView(&rtv(&layer), &[0.5, 0.0, 0.0, 0.5]) };
        let mut srv: Option<ID3D11ShaderResourceView> = None;
        unsafe { device.CreateShaderResourceView(&layer, None, Some(&mut srv)) }.expect("srv");
        let srv = srv.expect("srv");
        composite
            .draw(&context, &rtv(&backdrop), &srv, size)
            .expect("draw");

        // Read back through a staging copy.
        let stage_desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&stage_desc, None, Some(&mut staging)) }.expect("staging");
        let staging = staging.expect("staging");
        unsafe { context.CopyResource(&staging, &backdrop) };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }.expect("map");
        let row =
            unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, size.0 as usize * 4) };
        let px = [
            row[0] as f32 / 255.0,
            row[1] as f32 / 255.0,
            row[2] as f32 / 255.0,
            row[3] as f32 / 255.0,
        ];
        unsafe { context.Unmap(&staging, 0) };
        // BGRA: source (0.5, 0, 0, 0.5) over destination (0, 0, 1, 1) is
        // (0.5, 0, 0.5, 1) in RGBA, i.e. B=0.5 G=0 R=0.5 A=1.
        let expect = [0.5, 0.0, 0.5, 1.0];
        for (i, (got, want)) in px.iter().zip(expect).enumerate() {
            assert!(
                (got - want).abs() <= 2.0 / 255.0,
                "channel {i}: {px:?} != {expect:?}"
            );
        }
    }

    /// Reduced motion sends a still, dark gradient: no drift, no ripple, no
    /// bass surge, and the shader flag is set.
    #[test]
    fn reduced_motion_params_are_static() {
        let aspect = 16.0 / 9.0;
        let moving = LiquidParams::new([0x11_22_33; 4], 1.5, 0.4, 0.9, aspect, false);
        let still = LiquidParams::new([0x11_22_33; 4], 1.5, 0.4, 0.9, aspect, true);
        assert_eq!(still.flags[0], 1.0);
        assert_eq!(still.motion, [0.0, 1.0, 0.0, aspect]);
        assert_eq!(moving.flags[0], 0.0);
        assert_eq!(moving.motion, [1.5, 0.4, 0.9, aspect]);
        // Out-of-range inputs are clamped, not passed through.
        let wild = LiquidParams::new([0; 4], 0.0, 5.0, -3.0, 0.0, false);
        assert_eq!(wild.motion[1], 1.0);
        assert_eq!(wild.motion[2], 0.0);
        assert_eq!(wild.motion[3], 0.01);
    }

    /// The ripple starts on an onset and advances by wall time between polls.
    #[test]
    fn the_ripple_advances_between_snapshot_polls() {
        assert_eq!(ripple_phase_at(None, 1_000), 1.0, "no onset: finished");
        let start = 2_000;
        assert_eq!(ripple_phase_at(Some(start), start), 0.0);
        let half = start + (crate::mist::LIFE * 500.0) as u64;
        assert!((ripple_phase_at(Some(start), half) - 0.5).abs() < 1e-3);
        // 500 ms after the onset (one poll) it is still moving, not stuck.
        assert!(ripple_phase_at(Some(start), start + 500) > 0.7);
        assert_eq!(ripple_phase_at(Some(start), start + 10_000), 1.0);
        // A snapshot from before the onset never moves it backwards.
        assert_eq!(ripple_phase_at(Some(start), start - 10), 0.0);
    }

    /// Drift follows wall time only, and wraps so it stays precise.
    #[test]
    fn drift_follows_wall_time_and_wraps() {
        assert_eq!(drift_at(0), 0.0);
        assert!((drift_at(1_000) - crate::mist::DRIFT_PER_SEC).abs() < 1e-6);
        let period =
            (std::f64::consts::TAU / crate::mist::DRIFT_PER_SEC as f64 * 1000.0).ceil() as u64;
        assert!(drift_at(period) < 0.01, "wrapped to {}", drift_at(period));
        assert!(drift_at(60_000) > 0.0, "still moving after a minute");
    }

    /// A default (unpublished) palette is Mist, never black.
    #[test]
    fn an_unpublished_palette_is_mist() {
        let mist = crate::palette::fallback().map(crate::palette::pack);
        assert_eq!(palette_or_mist([0; 4]), mist);
        assert_eq!(palette_or_mist([1, 2, 3, 4]), [1, 2, 3, 4]);
    }
}
