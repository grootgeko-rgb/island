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
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use island_core::lrc::{Lyrics, TimingQuality};
use island_core::motion::{self, MotionPhase};
use island_core::Artwork;

use windows::core::{Interface, BOOL, PCSTR, PCWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_IGNORE, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_HOLLOW,
    D2D1_FIGURE_END_OPEN, D2D1_PIXEL_FORMAT, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Bitmap1, ID2D1Device, ID2D1DeviceContext, ID2D1Factory1, ID2D1Image,
    ID2D1SolidColorBrush, ID2D1StrokeStyle, D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
    D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1, D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
    D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_ROUNDED_RECT,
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
    D3D11_SAMPLER_DESC, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE_ADDRESS_MIRROR, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_DYNAMIC, D3D11_USAGE_IMMUTABLE, D3D11_VIEWPORT,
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
    trail_visible, wrap_two_lines, FrameRing, MAX_WIDTH_FRACTION, TRAIL_PENS, TRAIL_STEPS,
    TRAIL_WIDTH,
};
use crate::themes::NamedTheme;

/// How long a starting render thread may stay silent before the UI gives up on
/// it. This is a watchdog, not a wait: the UI thread keeps painting through
/// GDI and keeps pumping messages the whole time, so the normal case (tens of
/// milliseconds) is never blocked on, and a slow init cannot freeze anything.
const INIT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a close waits for the render thread. A presenting thread exits at
/// the next vsync; one still compiling its shaders is detached instead. That
/// is safe by construction: the swapchain is created last, so a detached init
/// never takes the window over.
const JOIN_TIMEOUT: Duration = Duration::from_millis(500);

/// While paused with nothing moving, the presenter stops presenting and only
/// re-reads the snapshot this often. Any publish (play, theme switch, seek,
/// mouse move, key press) is picked up within one sleep, so the wakeup stays
/// effectively instant while the GPU is idle instead of presenting at the
/// display's refresh rate.
const IDLE_POLL_MS: u64 = 15;
/// After any snapshot change, keep presenting this long: camera travel and
/// cross-fades outlive the publish that started them.
const SETTLE_MS: u64 = 1_000;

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

// --- cover-art handoff -----------------------------------------------------

/// The latest decoded cover, shared with the render thread.
///
/// The UI thread stores a new cover when the track changes and bumps
/// `generation`; the render thread reads it only when the generation moved, so
/// a 320 px cover is uploaded to the GPU once per track, never per frame. The
/// mutex is held for one store (or one `Arc` clone) and never blocks the UI
/// thread behind a frame.
#[derive(Default)]
pub struct ArtCell {
    generation: AtomicU64,
    slot: Mutex<Option<Arc<Artwork>>>,
}

impl ArtCell {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the cover (or clear it with `None`) and announce a new
    /// generation. Called from the UI thread on a track change.
    pub fn store(&self, art: Option<Artwork>) {
        {
            let mut slot = self
                .slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *slot = art.map(Arc::new);
        }
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// The newest cover if `seen` is stale, with the generation it belongs to.
    /// Called from the render thread; a `None` payload means "no cover".
    pub fn load_if_newer(&self, seen: u64) -> Option<(u64, Option<Arc<Artwork>>)> {
        let generation = self.generation.load(Ordering::Acquire);
        if generation == seen {
            return None;
        }
        let art = self
            .slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        Some((generation, art))
    }
}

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

/// What a [`Session`] reports on each poll.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// The thread is still creating its device, swapchain and pipelines.
    Starting,
    /// The presenter is up: the render thread now owns the surface.
    Started,
    /// Init failed; the message says why. The caller falls back to GDI.
    Failed(String),
    /// The thread exited after presenting (Present or resize error).
    Died,
}

/// The running render thread. Dropping it stops and joins the thread (bounded),
/// which is also when the swapchain, device and D2D objects are released: they
/// are locals of the thread.
pub struct Session {
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    ready: mpsc::Receiver<Result<(), String>>,
    /// Whether the thread has reported a working presenter.
    active: bool,
    started: Instant,
    join: Option<JoinHandle<()>>,
}

impl Session {
    /// Spawn the render thread. This returns as soon as the thread exists:
    /// init is reported through [`poll`](Self::poll), so the UI thread keeps
    /// pumping messages and painting through GDI meanwhile. That matters
    /// because DXGI calls made by the render thread can send window messages
    /// the UI thread has to answer; blocking the message loop to wait for
    /// them would deadlock until the wait expires.
    pub fn start(
        hwnd: *mut c_void,
        snap: Arc<SnapshotCell>,
        doc: Arc<DocumentCell>,
        art: Arc<ArtCell>,
        audio: Option<Arc<crate::beat::BeatAtoms>>,
        t_start: Instant,
    ) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let (ready_tx, ready) = mpsc::channel();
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
                    art,
                    audio,
                    t_start,
                    thread_stop,
                    thread_alive,
                    ready_tx,
                )
            })
            .map_err(|err| format!("spawn: {err}"))?;
        Ok(Self {
            stop,
            alive,
            ready,
            active: false,
            started: Instant::now(),
            join: Some(join),
        })
    }

    /// Whether the presenter is up and the render thread owns the surface.
    pub fn is_active(&self) -> bool {
        self.active
    }

    /// Non-blocking state of the session. Once it has reported `Started` it
    /// reports `Died` when the thread exits; before that it reports the init
    /// result, a watchdog failure, or `Starting`.
    pub fn poll(&mut self) -> Event {
        if self.active {
            return if self.is_alive() {
                Event::Started
            } else {
                Event::Died
            };
        }
        match self.ready.try_recv() {
            Ok(Ok(())) => {
                self.active = true;
                Event::Started
            }
            Ok(Err(err)) => Event::Failed(err),
            Err(mpsc::TryRecvError::Empty) => {
                if !self.is_alive() {
                    Event::Failed("render thread exited during init".into())
                } else if self.started.elapsed() > INIT_TIMEOUT {
                    Event::Failed(format!(
                        "init did not finish within {INIT_TIMEOUT:?}; giving up on it"
                    ))
                } else {
                    Event::Starting
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                Event::Failed("render thread exited during init".into())
            }
        }
    }

    /// Whether the render thread is still running. False lets the caller fall
    /// back to GDI after a Present or resize failure.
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
    art: Arc<ArtCell>,
    audio: Option<Arc<crate::beat::BeatAtoms>>,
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
    // A session can be cancelled while its thread is still queued: never
    // create a swapchain for a window the UI has already taken back.
    if stop.load(Ordering::Relaxed) {
        alive.store(false, Ordering::Relaxed);
        unsafe { CoUninitialize() };
        return;
    }
    let hwnd = HWND(hwnd as *mut c_void);
    let mut presenter = match Presenter::new(hwnd, art, &stop) {
        Ok(presenter) => presenter,
        Err(err) => {
            let _ = ready.send(Err(err));
            alive.store(false, Ordering::Relaxed);
            unsafe { CoUninitialize() };
            return;
        }
    };
    if stop.load(Ordering::Relaxed) {
        crate::trace("d3d11 render thread cancelled during init");
        alive.store(false, Ordering::Relaxed);
        unsafe { CoUninitialize() };
        return;
    }
    if ready.send(Ok(())).is_err() {
        // The UI dropped the session while init ran: nothing will read it.
        alive.store(false, Ordering::Relaxed);
        unsafe { CoUninitialize() };
        return;
    }
    presenter.audio = audio;
    presenter.run(&snap, &doc, t_start, &stop);
    alive.store(false, Ordering::Relaxed);
    unsafe { CoUninitialize() };
}

/// Everything drawn on the render thread: the D3D11 device's swapchain, the
/// D2D context bound to its current back buffer, and the DWrite text stack.
struct Presenter {
    hwnd: HWND,
    /// The current track's decoded cover, published by the UI thread.
    art: Arc<ArtCell>,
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
    /// The theme index the frame was drawn with, for overlay colours.
    theme_index: usize,
    /// The offset pill's translucent backing, drawn straight onto the back
    /// buffer only while the pill fades.
    hud_bg: ID2D1SolidColorBrush,
    /// The control bar's pill and hairline, recoloured per theme per draw.
    bar_bg: ID2D1SolidColorBrush,
    bar_border: ID2D1SolidColorBrush,
    /// The bar's labels, refilled in place: no per-frame Vec<String>.
    controls_labels: crate::controls::Labels,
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
    /// D2D wrappers of the swapchain back buffers, keyed by the buffer's raw
    /// pointer like `rtvs`: the HUD, the control bar and the empty frame draw
    /// onto the back buffer every frame, and recreating the wrapper each time
    /// was pure churn. Emptied before `ResizeBuffers` with the views.
    targets: Vec<(usize, ID2D1Bitmap1)>,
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
    audio: Option<Arc<crate::beat::BeatAtoms>>,
    waves: crate::waves::Motion,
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
    /// Line-mode teleprompter slots `(index, dy px, alpha bits)`, quantized to
    /// whole pixels and 1/32 alpha. Empty for the word and forced planes.
    lines: [(usize, i32, u32); motion::LineWindow::MAX],
    lines_len: usize,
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

/// Whether a presenter frame can be skipped: paused, nothing settling, no
/// pill, no control bar, no live ripple and no six-band reaction. Pure, so the
/// paused cadence is testable without a GPU or a clock. Any `true` input is a
/// reason to keep presenting.
fn can_skip_frame(
    playing: bool,
    settling: bool,
    hud: bool,
    bar: bool,
    ripple: bool,
    audio: bool,
) -> bool {
    !playing && !settling && !hud && !bar && !ripple && !audio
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

/// The line-mode teleprompter slots quantized for the scene key: whole-pixel
/// offsets and 1/32 alpha steps, exactly what the eye can resolve.
fn q_lines(window: motion::LineWindow) -> ([(usize, i32, u32); motion::LineWindow::MAX], usize) {
    let mut out = [(0usize, 0i32, 0u32); motion::LineWindow::MAX];
    for (slot, item) in out.iter_mut().zip(window.items()) {
        *slot = (
            item.index,
            item.dy.round() as i32,
            q_alpha(item.alpha, SCENE_ALPHA_STEPS).to_bits(),
        );
    }
    (out, window.len())
}

/// Whether the timing pill has anything to do for this plane: the renderer's
/// form of the UI's `Action::enabled(can_toggle_timing)`. Word and reading
/// planes offer no choice, and without forced-word synthesis the line is the
/// only honest unit, so the pill is drawn greyed instead of acting.
fn timing_pill_enabled(mode: crate::timing::RenderMode, synth: bool) -> bool {
    synth
        && matches!(
            mode,
            crate::timing::RenderMode::Line | crate::timing::RenderMode::Forced
        )
}

/// The left edge of the status marker: just outside the drawn run, so it never
/// overlaps the lyric and the lyric never moves for it.
fn status_origin(center_x: f32, half_width: f32, px: f32) -> f32 {
    center_x + half_width + px * 0.35
}

/// What the 2.3 ladder decided for one unit: the rung and, at the floor, the
/// two-line split.
struct UnitFit {
    size: u32,
    wrap: Option<(String, String)>,
}

impl Presenter {
    fn new(hwnd: HWND, art: Arc<ArtCell>, stop: &AtomicBool) -> Result<Self, String> {
        let size = client_size(hwnd).unwrap_or((0, 0));
        if size.0 == 0 || size.1 == 0 {
            return Err(format!("fullscreen window is {}x{}", size.0, size.1));
        }
        let (device, context) = create_device()?;
        crate::trace("d3d11 init: device");
        let dxgi_device: IDXGIDevice =
            device.cast().map_err(|err| format!("IDXGIDevice: {err}"))?;
        let factory: ID2D1Factory1 =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                .map_err(|err| format!("D2D1CreateFactory: {err}"))?;
        crate::trace("d3d11 init: d2d factory");
        let d2d_device: ID2D1Device = unsafe { factory.CreateDevice(&dxgi_device) }
            .map_err(|err| format!("ID2D1Factory1::CreateDevice: {err}"))?;
        let d2d: ID2D1DeviceContext =
            unsafe { d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE) }
                .map_err(|err| format!("CreateDeviceContext: {err}"))?;
        crate::trace("d3d11 init: d2d context");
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
        crate::trace("d3d11 init: text engine");
        // A shader that does not compile is a hard init error: the caller
        // falls back to the GDI painter, never to a blank background.
        let liquid = Liquid::new(&device)?;
        crate::trace("d3d11 init: liquid pipeline");
        let composite = Composite::new(&device)?;
        crate::trace("d3d11 init: composite pipeline");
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
        // The swapchain is the only window-bound object, and it is created
        // last: a session cancelled while the slow shader compile ran (a
        // quick close, or the UI's watchdog) never takes the window over.
        if stop.load(Ordering::Relaxed) {
            return Err("cancelled before the swapchain".into());
        }
        let swap = create_swapchain(hwnd, size, &device)?;
        crate::trace("d3d11 init: swapchain");
        Ok(Self {
            hwnd,
            art,
            swap,
            device,
            context,
            d2d,
            factory,
            text,
            brush,
            ink,
            theme_index: 0,
            hud_bg,
            bar_bg,
            bar_border,
            controls_labels: Default::default(),
            bitmap_props,
            layer_props,
            size,
            rtvs: Vec::new(),
            rtv_size: (0, 0),
            targets: Vec::new(),
            bg,
            fits: Vec::new(),
            fit_gen: u64::MAX,
            fit_size: (0, 0),
            layer: None,
            scene: None,
            last_draw: None,
            liquid,
            composite,
            audio: None,
            waves: Default::default(),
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
        // The paused cadence: a snapshot is cheap to read, so while nothing is
        // moving the loop only checks for one every frame period and skips the
        // render and Present entirely. Any publish (play, theme, seek, mouse,
        // key, offset) changes the snapshot and resumes the full rate at once.
        let mut last_snap = Snapshot::default();
        // The first second always presents: the swapchain starts with an
        // undefined buffer, and the first snapshot may still be the default.
        let mut settle_until: Option<Instant> =
            Some(Instant::now() + Duration::from_millis(SETTLE_MS));
        // The bar is static ink: once it expires, one more frame erases it.
        let mut bar_drawn = false;
        while !stop.load(Ordering::Relaxed) {
            let start = Instant::now();
            let size_before = self.size;
            self.resize_if_needed();
            let snap = snap.load();
            let now_ms = t_start.elapsed().as_millis() as u64;
            let changed = snap != last_snap || self.size != size_before;
            if changed {
                settle_until = Some(start + Duration::from_millis(SETTLE_MS));
            }
            let settling = settle_until.is_some_and(|until| start < until);
            let playing = snap.is_playing && !snap.held_at_end;
            let hud = snap.hud_until_ms > now_ms;
            let bar = snap.controls_until_ms > now_ms && snap.controls_flags & CONTROLS_HIDDEN == 0;
            let ripple =
                self.ripple_amp > 0.0 && ripple_phase_at(self.ripple_start_ms, now_ms) < 1.0;
            let idle = can_skip_frame(playing, settling, hud, bar, ripple, self.audio_active());
            if idle && !bar_drawn {
                std::thread::sleep(Duration::from_millis(IDLE_POLL_MS));
                continue;
            }
            last_snap = snap;
            bar_drawn = bar;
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
            frames.record(start.elapsed(), snap.theme as usize);
        }
    }

    /// Whether the six-band reaction is still moving: a level above the noise
    /// floor, a live echo or an impulse. While it is, a paused track keeps its
    /// full-rate backdrop; once it decays, the paused cadence takes over.
    fn audio_active(&self) -> bool {
        let Some(audio) = &self.audio else {
            return false;
        };
        let frame = audio.frame();
        frame.levels.iter().any(|v| *v > 0.01)
            || frame.echo_life.iter().any(|v| *v > 0.01)
            || frame.impulse > 0.01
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
            self.targets.clear();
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

    /// The D2D wrapper of `buffer`, created on first use and kept while the
    /// surface size holds: the back buffer alternates between the chain's two
    /// buffers, so the cache holds at most two.
    fn target_bitmap(&mut self, buffer: &ID3D11Texture2D) -> Result<ID2D1Bitmap1, String> {
        let key = buffer.as_raw() as usize;
        if let Some((_, bitmap)) = self.targets.iter().find(|(k, _)| *k == key) {
            return Ok(bitmap.clone());
        }
        let surface: IDXGISurface = buffer
            .cast()
            .map_err(|err| format!("IDXGISurface: {err}"))?;
        let bitmap = unsafe {
            self.d2d
                .CreateBitmapFromDxgiSurface(&surface, Some(&self.bitmap_props))
        }
        .map_err(|err| format!("CreateBitmapFromDxgiSurface: {err}"))?;
        self.targets.push((key, bitmap.clone()));
        Ok(bitmap)
    }

    /// The background half of a frame: the liquid shader into the swapchain
    /// buffer, every frame. The pass leaves the render target unbound; the
    /// composite that follows is ordered after it by the same context.
    fn draw_liquid(&mut self, buffer: &ID3D11Texture2D, frame: LiquidFrame) -> Result<(), String> {
        self.liquid.sync_art(&self.device, &self.art);
        let aspect = self.size.0 as f32 / self.size.1.max(1) as f32;
        // This renderer never runs under reduced motion (want_d3d is false
        // there), but the shader keeps the branch so the flag stays honest.
        let mut params = LiquidParams::new(
            frame.palette,
            frame.drift,
            frame.ripple_phase,
            frame.bass_amp,
            aspect,
            false,
        );
        params.flags[3] = self.theme_index as f32;
        if self.theme_index >= crate::themes::SPEAKER {
            let input = self
                .audio
                .as_ref()
                .map_or(crate::beat::BeatFrame::default(), |a| a.frame());
            params.reaction = self.waves.sample6(input).into();
        } else if self.theme_index == crate::themes::TIDE {
            let levels = self.audio.as_ref().map_or([0.; 3], |a| a.levels());
            params.pools = crate::mist::pools(aspect, frame.drift, levels);
        }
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
        // Active/FadingOut gate as 2.1, and never in line mode - the
        // teleprompter has no horizontal camera move to trace. Reduced motion
        // never reaches this renderer (want_d3d is false for it).
        if trail_visible(doc.timing, phase, cam.settled, false) {
            if let Some(index) = phase.index() {
                self.trail(doc, index, cam, cx, cy);
            }
        }
        if doc.timing.scrolls() {
            // The teleprompter: previous above, current centred, next below,
            // scrolled by the transition into the current line. Every slot is
            // drawn uniformly in the theme ink: no karaoke fill, no trail.
            // The approximate-timing marker rides beside the current line,
            // outside its measured text, so the plane never shifts for it.
            let status = doc.timing.status();
            let current = status.map(|_| doc.track.line_scroll(at, false).into);
            for slot in doc.track.line_window(at, false).items() {
                let marker = if current == Some(slot.index) {
                    status
                } else {
                    None
                };
                self.draw_unit_at(doc, slot.index, cx, cy + slot.dy, w, h, slot.alpha, marker);
            }
        } else {
            // At most four units, faintest first, so the centre is painted
            // last and stays crisp.
            for &(index, alpha) in draw_order(window.items())[..window.len()].iter() {
                self.draw_unit(doc, index, cam, cx, cy, w, h, alpha);
            }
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
        let bitmap = self.target_bitmap(buffer)?;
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
        timing_enabled: bool,
    ) -> Result<(), String> {
        let bitmap = self.target_bitmap(buffer)?;
        let (w, h) = (self.size.0 as i32, self.size.1 as i32);
        // Taken out for the draw so its strings can be borrowed while `self` is
        // borrowed mutably by the text calls; put back at the end, buffers and
        // all, so the next frame does not allocate either.
        let mut labels = std::mem::take(&mut self.controls_labels);
        labels.update(theme.name, timing);
        let (refs, len) = labels.refs();
        let mut measure = |s: &str, px: i32| self.text.measure(s, px, 600) as f32;
        let buttons = crate::controls::layout(w, h, &refs[..len], &mut measure);
        let px = crate::controls::font_px(h);
        unsafe {
            self.d2d.SetTarget(&bitmap);
            self.d2d.BeginDraw();
        }
        for index in 0..len {
            let (action, text) = refs[index];
            let (_, rect) = buttons[index];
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
            // The same gate the click path consults: a pill with nothing to
            // switch is drawn greyed in its slot, never hidden or moved, so
            // the row never reflows. The dimming is the GDI painter's exact
            // mix towards the theme base.
            let enabled = action.enabled(timing_enabled);
            let base = theme.base();
            let (fill, border, ink) = if enabled {
                (
                    d2d_color(theme.hud_bg),
                    d2d_color(theme.hud_border),
                    d2d_color(theme.hud_text),
                )
            } else {
                (
                    dimmed(theme.hud_bg, 0.55, base),
                    dimmed(theme.hud_border, 0.45, base),
                    dimmed(theme.hud_text, 0.35, base),
                )
            };
            unsafe {
                self.bar_bg.SetColor(&fill);
                self.bar_border.SetColor(&border);
                self.d2d.FillRoundedRectangle(&pill, &self.bar_bg);
                self.d2d
                    .DrawRoundedRectangle(&pill, &self.bar_border, 1.0, None);
            }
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
        self.controls_labels = labels;
        end.map_err(|err| format!("EndDraw(controls): {err}"))
    }

    /// The no-snapshot frame: just the clear colour, never a fabricated lyric.
    fn render_empty(&mut self) -> Result<(), String> {
        self.scene = None;
        let buffer = self.back_buffer()?;
        let bitmap = self.target_bitmap(&buffer)?;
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
        let theme_index = snap.theme as usize;
        let theme = crate::themes::theme(theme_index);
        if self.theme_index != theme_index {
            self.theme_index = theme_index;
            crate::trace(&format!(
                "fullscreen theme index={theme_index} name={} stop0=#{:02x}{:02x}{:02x}",
                theme.name, theme.gradient[0][0], theme.gradient[0][1], theme.gradient[0][2]
            ));
        }
        self.ink = d2d_color(theme.text);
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
        let trail = trail_visible(doc.timing, phase, cam.settled, false);
        let (lines, lines_len) = if doc.timing.scrolls() {
            q_lines(doc.track.line_window(at, false))
        } else {
            ([(0, 0, 0); motion::LineWindow::MAX], 0)
        };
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
            lines,
            lines_len,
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
            let timing = doc.timing.timing_label();
            let timing_enabled = timing.is_some()
                && timing_pill_enabled(doc.timing, crate::fullscreen::word_synth_enabled());
            self.draw_controls(&buffer, theme, timing, timing_enabled)?;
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
            // Line mode reports its teleprompter progress as the additive
            // `scroll=` field; the word planes have none.
            let scroll = doc
                .timing
                .scrolls()
                .then(|| doc.track.line_scroll(at, false).progress);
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
                scroll,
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

    /// Draw one plane unit at its camera-relative position.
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
    ) {
        let (px, py) = doc.track.point(index);
        self.draw_unit_at(
            doc,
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
    /// offset from the scroll, never from the camera.
    #[allow(clippy::too_many_arguments)]
    fn draw_unit_at(
        &mut self,
        doc: &DocCache,
        index: usize,
        sx: f32,
        sy: f32,
        screen_w: i32,
        screen_h: i32,
        alpha: f32,
        status: Option<&str>,
    ) {
        let Some(lyrics) = doc.lyrics.as_deref() else {
            return;
        };
        // Cull before rasterising: the ribbon runs off screen within a verse.
        if sx < -screen_w as f32 * 0.5
            || sx > screen_w as f32 * 1.5
            || sy < -(screen_h as f32)
            || sy > screen_h as f32 * 3.0
        {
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
        let size = self.fits[index].as_ref().expect("just filled").size;
        // The wrap is moved out for the draw, never cloned: the text calls
        // need `self` mutably, which a live borrow of the fit would forbid.
        // It is put back below, on the same frame.
        let wrap = self.fits[index].as_mut().and_then(|fit| fit.wrap.take());
        // The widest run drawn for this unit, measured separately from the
        // layout: the status marker is placed outside it and never enters the
        // text the ladder, the wrap or the cache key see.
        let half = match wrap.as_ref() {
            Some((first, second)) => {
                // The two line centres sit half a line above and below the
                // unit centre, so the block stays centered on the plane point.
                let half = size as f32 * 0.5;
                self.draw_text(first, sx, sy - half, size as f32, 700, alpha, true);
                self.draw_text(second, sx, sy + half, size as f32, 700, alpha, true);
                let a = self.text.measure(first, size as i32, 700) as f32;
                let b = self.text.measure(second, size as i32, 700) as f32;
                a.max(b) * 0.5
            }
            None => {
                self.draw_text(text, sx, sy, size as f32, 700, alpha, true);
                self.text.measure(text, size as i32, 700) as f32 * 0.5
            }
        };
        if let Some(fit) = self.fits[index].as_mut() {
            fit.wrap = wrap;
        }
        if let Some(status) = status {
            let px = (size as f32 * 0.5).max(10.0);
            self.draw_text(
                status,
                status_origin(sx, half, size as f32),
                sy,
                px,
                400,
                alpha * 0.5,
                false,
            );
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

    /// Truncate `text` on an ellipsis so it cannot run into the Esc hint.
    fn fit(&mut self, text: &str, px: i32, max_w: f32) -> String {
        if self.text.measure(text, px, 400) as f32 <= max_w {
            return text.to_string();
        }
        // One kept prefix and one reused probe: no per-character clone.
        let mut out = String::new();
        let mut probe = String::new();
        for ch in text.chars() {
            out.push(ch);
            probe.clear();
            probe.push_str(&out);
            probe.push('…');
            if self.text.measure(&probe, px, 400) as f32 > max_w {
                out.pop();
                break;
            }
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
        // alive, and the cached views and D2D wrappers are exactly that.
        self.rtvs.clear();
        self.targets.clear();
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

/// The shader's audio view: the legacy two `float4`s existing themes read,
/// plus the six-band analysis. Every field is one HLSL `float4` register (or
/// an array of them), so the Rust layout is the HLSL packing exactly.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Reaction {
    /// bass3, mid3, treble3, impulse.
    bands: [f32; 4],
    /// seconds, phase, dominant 3-band, orientation.
    wave: [f32; 4],
    /// Six band levels: [0] = Kick, Bass, Guitar, Vocal; [1] = Violin, Hats.
    levels: [[f32; 4]; 2],
    onsets: [[f32; 4]; 2],
    echo_life: [[f32; 4]; 2],
    echo_amp: [[f32; 4]; 2],
}

impl From<crate::waves::Frame> for Reaction {
    fn from(frame: crate::waves::Frame) -> Self {
        // Band i lives at [i / 4][i % 4]; the second register's spare
        // components stay zero.
        let split = |values: [f32; crate::beat::BANDS]| {
            [
                [values[0], values[1], values[2], values[3]],
                [values[4], values[5], 0.0, 0.0],
            ]
        };
        Self {
            bands: frame.bands,
            wave: frame.wave,
            levels: split(frame.bands6),
            onsets: split(frame.onsets),
            echo_life: split(frame.echo_life),
            echo_amp: split(frame.echo_amp),
        }
    }
}

/// The shader's constant buffer, `cbuffer Params` in `liquid.hlsl`. `#[repr(C)]`
/// with only `float4`s: the layout is the HLSL packing rule (16-byte slots).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct LiquidParams {
    stops: [[f32; 4]; 4],
    /// drift, ripple phase, bass amp, aspect.
    motion: [f32; 4],
    /// reduced motion, spare, cover art present, theme index.
    /// `Liquid::draw` fills the cover flag from the bound texture and turns the
    /// theme index into the pixel-shader entry point.
    flags: [f32; 4],
    pools: [[f32; 4]; 6],
    reaction: Reaction,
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
            pools: [[0.; 4]; 6],
            reaction: Default::default(),
            flags: [if reduced { 1.0 } else { 0.0 }, 0.0, 0.0, 0.0],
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
/// is the default theme's gradient, never black.
fn palette_or_mist(p: [u32; 4]) -> [u32; 4] {
    if p == [0; 4] {
        crate::themes::THEMES[0].gradient.map(crate::palette::pack)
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

/// A theme colour pulled towards the backdrop by `weight`, the same mix the
/// GDI painter uses for the disabled timing pill (`blended`): foreground
/// weight, then background. `weight` 1 is the colour itself, 0 the base.
fn dimmed(c: [u8; 3], weight: f32, base: [u8; 3]) -> D2D1_COLOR_F {
    let a = weight.clamp(0.0, 1.0);
    let mix = |f: u8, b: u8| (f as f32 * a + b as f32 * (1.0 - a)).round() as u8;
    d2d_color([mix(c[0], base[0]), mix(c[1], base[1]), mix(c[2], base[2])])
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

/// Compiled DXBC bytecode, cached for the process lifetime.
///
/// `D3DCompile` takes seconds on the liquid shader, and every fullscreen open
/// used to create a fresh session and recompile the same static source: the
/// 4-10 s stall before the presenter came up. The bytecode is immutable data,
/// so one compile serves every session (and every test in the process).
type StageCache = OnceLock<Result<Vec<u8>, String>>;

/// The pixel-shader entry point of each named theme, in [`THEMES`] order.
///
/// One entry per theme instead of a single `PSMain` dispatching on flags.w:
/// each compiled shader then carries only its own look, so a theme is not
/// paying register pressure for the other eleven.
///
/// [`THEMES`]: crate::themes::THEMES
const LIQUID_PS_ENTRIES: [&[u8]; crate::themes::THEMES.len()] = [
    b"PSRiso\0",
    b"PSNight\0",
    b"PSTide\0",
    b"PSSpeaker\0",
    b"PSSmoke\0",
    b"PSHorizon\0",
    b"PSPrismaticSilk\0",
    b"PSCaesarSilk\0",
    b"PSPaintedClouds\0",
    b"PSAlbumArt\0",
    b"PSLanternMist\0",
    b"PSAurora\0",
];

static LIQUID_VS: StageCache = OnceLock::new();
/// One cache per theme: compiled on first use, then shared process-wide.
static LIQUID_PS: [StageCache; crate::themes::THEMES.len()] =
    [const { OnceLock::new() }; crate::themes::THEMES.len()];
static COMPOSITE_VS: StageCache = OnceLock::new();
static COMPOSITE_PS: StageCache = OnceLock::new();

/// Compile `entry`/`target` once and hand out the cached bytecode. A failed
/// compile is cached too: the source is static, so retrying cannot succeed.
fn cached_stage(
    cache: &'static StageCache,
    src: &[u8],
    file: &CStr,
    entry: &'static [u8],
    target: &'static [u8],
) -> Result<&'static [u8], String> {
    let result = cache.get_or_init(|| {
        let started = Instant::now();
        let blob = compile_source(src, file, entry, target)?;
        let bytes = blob_bytes(&blob).to_vec();
        crate::trace(&format!(
            "d3d11 shader {} {} {} compiled: {} bytes in {:.1} ms",
            file.to_string_lossy(),
            String::from_utf8_lossy(&entry[..entry.len() - 1]),
            String::from_utf8_lossy(&target[..target.len() - 1]),
            bytes.len(),
            started.elapsed().as_secs_f32() * 1000.0,
        ));
        Ok(bytes)
    });
    match result {
        Ok(bytes) => Ok(bytes),
        Err(err) => Err(err.clone()),
    }
}

/// Compile (or fetch from cache) the liquid vertex shader.
fn compile_liquid_vs() -> Result<&'static [u8], String> {
    cached_stage(
        &LIQUID_VS,
        LIQUID_HLSL.as_bytes(),
        c"liquid.hlsl",
        b"VSMain\0",
        b"vs_5_0\0",
    )
}

/// Compile (or fetch from cache) the pixel shader of one theme.
fn compile_liquid_ps(theme: usize) -> Result<&'static [u8], String> {
    let index = theme % LIQUID_PS_ENTRIES.len();
    cached_stage(
        &LIQUID_PS[index],
        LIQUID_HLSL.as_bytes(),
        c"liquid.hlsl",
        LIQUID_PS_ENTRIES[index],
        b"ps_5_0\0",
    )
}

/// Compile (or fetch from cache) one entry point of [`COMPOSITE_HLSL`].
fn compile_composite_stage(
    entry: &'static [u8],
    target: &'static [u8],
) -> Result<&'static [u8], String> {
    let cache = if entry == b"VSMain\0" && target == b"vs_5_0\0" {
        &COMPOSITE_VS
    } else if entry == b"PSMain\0" && target == b"ps_5_0\0" {
        &COMPOSITE_PS
    } else {
        return Err("unsupported composite shader stage".into());
    };
    cached_stage(
        cache,
        COMPOSITE_HLSL.as_bytes(),
        c"composite.hlsl",
        entry,
        target,
    )
}

/// Compile every stage ahead of the first fullscreen open. Runs on a
/// background thread while the island is on screen, so opening fullscreen
/// never pays for `D3DCompile` at all: the cache is already warm.
///
/// `active` is the theme showing now: it is compiled first, so the first
/// fullscreen open has its shader even if the rest is still warming.
pub fn prewarm_shaders(active: usize) {
    let _ = compile_liquid_vs();
    let _ = compile_composite_stage(b"VSMain\0", b"vs_5_0\0");
    let _ = compile_composite_stage(b"PSMain\0", b"ps_5_0\0");
    let active = active % LIQUID_PS_ENTRIES.len();
    let _ = compile_liquid_ps(active);
    for theme in 0..LIQUID_PS_ENTRIES.len() {
        if theme != active {
            let _ = compile_liquid_ps(theme);
        }
    }
    crate::trace("d3d11 shader cache warm");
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
    /// Kept so a theme's pixel shader can be created on first use.
    device: ID3D11Device,
    vs: ID3D11VertexShader,
    /// One pixel shader per theme, created on first use from the cached
    /// bytecode: a session only pays for the themes it actually shows.
    ps: [Option<ID3D11PixelShader>; crate::themes::THEMES.len()],
    cbuffer: ID3D11Buffer,
    raster: ID3D11RasterizerState,
    blend: ID3D11BlendState,
    /// Linear, mirrored sampling for the cover art (the preview's texture
    /// wrap), and the 1x1 texture bound when there is no cover.
    art_sampler: ID3D11SamplerState,
    art_fallback: ID3D11ShaderResourceView,
    /// The current cover's view, or the fallback.
    art_srv: ID3D11ShaderResourceView,
    /// Generation of the cover `art_srv` was built from.
    art_gen: u64,
    /// Whether `art_srv` holds a real cover (the shader's `flags.z`).
    art_ready: bool,
}

impl Liquid {
    fn new(device: &ID3D11Device) -> Result<Self, String> {
        // Cached DXBC: only the first session in the process pays D3DCompile.
        let vs_code = compile_liquid_vs()?;
        let mut vs: Option<ID3D11VertexShader> = None;
        unsafe { device.CreateVertexShader(vs_code, None::<&ID3D11ClassLinkage>, Some(&mut vs)) }
            .map_err(|err| format!("CreateVertexShader: {err}"))?;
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
        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_MIRROR,
            AddressV: D3D11_TEXTURE_ADDRESS_MIRROR,
            AddressW: D3D11_TEXTURE_ADDRESS_MIRROR,
            MipLODBias: 0.0,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            BorderColor: [0.0; 4],
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
        };
        let mut art_sampler: Option<ID3D11SamplerState> = None;
        unsafe { device.CreateSamplerState(&sampler_desc, Some(&mut art_sampler)) }
            .map_err(|err| format!("CreateSamplerState(art): {err}"))?;
        // Bind something at t0 even without a cover: the shader's procedural
        // branch never samples it, but a null binding is the kind of state the
        // AMD driver dislikes.
        let art_fallback = upload_art(
            device,
            &Artwork {
                width: 1,
                height: 1,
                pixels: vec![0xFF20_2028],
            },
        )?;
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
            device: device.clone(),
            vs: vs.ok_or("CreateVertexShader: none")?,
            ps: Default::default(),
            cbuffer: cbuffer.ok_or("CreateBuffer: none")?,
            raster,
            blend: blend.ok_or("CreateBlendState: none")?,
            art_sampler: art_sampler.ok_or("CreateSamplerState(art): none")?,
            art_fallback: art_fallback.clone(),
            art_srv: art_fallback,
            art_gen: 0,
            art_ready: false,
        })
    }

    /// Re-upload the cover when the UI thread published a new one. Called once
    /// per frame on the render thread: an unchanged generation costs one
    /// atomic load, and the texture is rebuilt only on a track change.
    fn sync_art(&mut self, device: &ID3D11Device, cell: &ArtCell) {
        let Some((generation, art)) = cell.load_if_newer(self.art_gen) else {
            return;
        };
        self.art_gen = generation;
        match art {
            Some(art) => match upload_art(device, &art) {
                Ok(srv) => {
                    crate::trace(&format!(
                        "d3d11 cover uploaded {}x{} gen={generation}",
                        art.width, art.height
                    ));
                    self.art_srv = srv;
                    self.art_ready = true;
                }
                Err(err) => {
                    crate::trace(&format!(
                        "d3d11 cover upload failed: {err}; using the procedural look"
                    ));
                    self.art_srv = self.art_fallback.clone();
                    self.art_ready = false;
                }
            },
            None => {
                self.art_srv = self.art_fallback.clone();
                self.art_ready = false;
            }
        }
    }

    /// Draw the fullscreen triangle into `rtv` and leave the render target
    /// unbound. No flush: the following composite issues its commands on the
    /// same context, and only the frame's last pass flushes.
    fn draw(
        &mut self,
        context: &ID3D11DeviceContext,
        rtv: &ID3D11RenderTargetView,
        mut params: LiquidParams,
        size: (u32, u32),
    ) -> Result<(), String> {
        // flags.z tells the shader whether t0 is a real cover or the fallback.
        params.flags[2] = if self.art_ready { 1.0 } else { 0.0 };
        // flags.w names the theme; the Rust side turns it into the entry
        // point, so the shader itself never branches on it.
        let theme = (params.flags[3].max(0.0) as usize) % LIQUID_PS_ENTRIES.len();
        let ps = match &self.ps[theme] {
            Some(ps) => ps.clone(),
            None => {
                let code = compile_liquid_ps(theme)?;
                let mut ps: Option<ID3D11PixelShader> = None;
                unsafe {
                    self.device
                        .CreatePixelShader(code, None::<&ID3D11ClassLinkage>, Some(&mut ps))
                }
                .map_err(|err| format!("CreatePixelShader({theme}): {err}"))?;
                let ps = ps.ok_or("CreatePixelShader: none")?;
                self.ps[theme] = Some(ps.clone());
                ps
            }
        };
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
            context.PSSetShader(&ps, None);
            let cb = [Some(self.cbuffer.clone())];
            context.VSSetConstantBuffers(0, Some(&cb));
            context.PSSetConstantBuffers(0, Some(&cb));
            // t0/s0: the cover art, or the 1x1 fallback when there is none.
            context.PSSetShaderResources(0, Some(&[Some(self.art_srv.clone())]));
            context.PSSetSamplers(0, Some(&[Some(self.art_sampler.clone())]));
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

/// Upload a decoded cover as a BGRA texture and return its view.
///
/// [`Artwork`] words are `0xAARRGGBB`, which in little-endian memory is exactly
/// B, G, R, A: the byte order `DXGI_FORMAT_B8G8R8A8_UNORM` expects, with the
/// decoder's top-down rows. One immutable texture per cover; the next track
/// replaces it.
fn upload_art(device: &ID3D11Device, art: &Artwork) -> Result<ID3D11ShaderResourceView, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: art.width,
        Height: art.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: art.pixels.as_ptr() as *const c_void,
        SysMemPitch: art.width * 4,
        SysMemSlicePitch: 0,
    };
    let mut texture: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut texture)) }
        .map_err(|err| format!("CreateTexture2D(art): {err}"))?;
    let texture = texture.ok_or("CreateTexture2D(art): none")?;
    let mut srv: Option<ID3D11ShaderResourceView> = None;
    unsafe { device.CreateShaderResourceView(&texture, None, Some(&mut srv)) }
        .map_err(|err| format!("CreateShaderResourceView(art): {err}"))?;
    srv.ok_or_else(|| "CreateShaderResourceView(art): none".to_string())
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
        // Cached DXBC: shared with every other session in the process.
        let vs_code = compile_composite_stage(b"VSMain\0", b"vs_5_0\0")?;
        let ps_code = compile_composite_stage(b"PSMain\0", b"ps_5_0\0")?;
        let mut vs: Option<ID3D11VertexShader> = None;
        let mut ps: Option<ID3D11PixelShader> = None;
        unsafe { device.CreateVertexShader(vs_code, None::<&ID3D11ClassLinkage>, Some(&mut vs)) }
            .map_err(|err| format!("CreateVertexShader(composite): {err}"))?;
        unsafe { device.CreatePixelShader(ps_code, None::<&ID3D11ClassLinkage>, Some(&mut ps)) }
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
    lyric_family: Vec<u16>,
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
                    lyric_family: wide("Bahnschrift"),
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
                PCWSTR::from_raw(if weight == 700 {
                    self.lyric_family.as_ptr()
                } else {
                    self.family.as_ptr()
                }),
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
    /// The paused cadence: only a fully quiet frame may be skipped. Every
    /// single input is a reason to keep presenting, so a transition, the pill,
    /// the bar, a ripple or live audio can never be frozen mid-flight.
    #[test]
    fn only_a_fully_quiet_paused_frame_is_skipped() {
        assert!(can_skip_frame(false, false, false, false, false, false));
        for reason in 0..6 {
            let mut inputs = [false; 6];
            inputs[reason] = true;
            assert!(
                !can_skip_frame(inputs[0], inputs[1], inputs[2], inputs[3], inputs[4], inputs[5]),
                "input {reason} must keep the presenter running"
            );
        }
        // Playing is never skipped, whatever else is quiet.
        assert!(!can_skip_frame(true, false, false, false, false, false));
    }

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

    /// The timing pill is live only where it can switch planes, the same
    /// predicate the UI gates clicks on: a greyed pill is never clickable and
    /// a live one is never inert.
    #[test]
    fn the_timing_pill_is_enabled_only_when_it_can_switch() {
        use crate::timing::RenderMode;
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
            lines: [(0, 0, 0); motion::LineWindow::MAX],
            lines_len: 0,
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
            lines,
            lines_len,
        } = key;
        // Every field is text state: nothing of the backdrop is in here.
        assert_eq!(
            (doc_gen, size, len, message, trail, theme, lines_len),
            (7, (1920, 1080), 1, None, false, 0, 0)
        );
        assert_eq!(lines[0], (0, 0, 0));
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
        // Line-mode teleprompter slots are text state too: a moved line or a
        // changed alpha is a new picture.
        assert_ne!(
            key,
            TextKey {
                lines: [(4, 0, 0); motion::LineWindow::MAX],
                lines_len: 1,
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

    /// The cover handoff: a new generation carries the latest cover, an old
    /// one is not re-read, and clearing the cover is itself a generation.
    #[test]
    fn the_art_cell_hands_the_latest_cover_across_generations() {
        let cell = ArtCell::new();
        assert!(cell.load_if_newer(0).is_none(), "nothing published yet");
        let cover = Artwork {
            width: 1,
            height: 1,
            pixels: vec![0xFF11_2233],
        };
        cell.store(Some(cover.clone()));
        let (gen, art) = cell.load_if_newer(0).expect("a cover");
        assert_eq!(gen, 1);
        assert_eq!(art.expect("a cover").pixels, cover.pixels);
        assert!(cell.load_if_newer(gen).is_none(), "already seen");
        cell.store(None);
        let (gen, art) = cell.load_if_newer(gen).expect("a clear");
        assert!(art.is_none());
        assert!(cell.load_if_newer(gen).is_none(), "the clear was seen too");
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
        compile_liquid_vs().expect("vertex shader");
        // Every theme entry point must exist and compile: each one is a
        // separate PS blob, so a broken look fails here, not at runtime.
        for theme in 0..LIQUID_PS_ENTRIES.len() {
            compile_liquid_ps(theme).unwrap_or_else(|err| {
                panic!(
                    "theme {theme} ({}): {err}",
                    crate::themes::theme(theme).name
                )
            });
        }
    }

    /// The composite shader compiles against the same real compiler: a broken
    /// one fails the session (GDI fallback), so the tests must catch it.
    #[test]
    fn the_composite_shader_compiles() {
        compile_composite_stage(b"VSMain\0", b"vs_5_0\0").expect("vertex shader");
        compile_composite_stage(b"PSMain\0", b"ps_5_0\0").expect("pixel shader");
    }

    /// The DXBC cache really caches: the second call hands back the same
    /// bytes instead of recompiling. Pointer identity is the proof - a
    /// recompile would allocate a fresh vector. This is the per-open stall:
    /// every fullscreen toggle used to pay `D3DCompile` again.
    #[test]
    fn compiled_stages_are_cached_not_recompiled() {
        let vs = compile_liquid_vs().expect("liquid vertex stage");
        assert_eq!(
            vs.as_ptr(),
            compile_liquid_vs().expect("liquid vertex stage").as_ptr(),
            "liquid vertex shader recompiled"
        );
        // Each theme has its own cache: a second request is the same bytes,
        // and two themes are two distinct blobs.
        for theme in [0, crate::themes::ALBUM_ART] {
            let first = compile_liquid_ps(theme).expect("liquid pixel stage");
            let second = compile_liquid_ps(theme).expect("liquid pixel stage");
            assert_eq!(first.as_ptr(), second.as_ptr(), "theme {theme} recompiled");
        }
        assert_ne!(
            compile_liquid_ps(0).expect("riso").as_ptr(),
            compile_liquid_ps(1).expect("night").as_ptr(),
            "two themes must not share one blob"
        );
        for (entry, target) in [(b"VSMain\0", b"vs_5_0\0"), (b"PSMain\0", b"ps_5_0\0")] {
            let first = compile_composite_stage(entry, target).expect("composite stage");
            let second = compile_composite_stage(entry, target).expect("composite stage");
            assert_eq!(first.as_ptr(), second.as_ptr(), "composite recompiled");
        }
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
        let mut liquid = Liquid::new(&device).expect("pipeline");
        let size = (160u32, 90u32);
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
        let rtv = rtv.expect("rtv");
        // Read back through a staging copy.
        let mut stage_desc = desc;
        stage_desc.Usage = D3D11_USAGE_STAGING;
        stage_desc.BindFlags = 0;
        stage_desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut staging: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&stage_desc, None, Some(&mut staging)) }.expect("staging");
        let staging = staging.expect("staging");
        let readback = |liquid: &mut Liquid, params| {
            liquid.draw(&context, &rtv, params, size).expect("draw");
            let mut pixels = Vec::new();
            unsafe { context.CopyResource(&staging, &target) };
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }.expect("map");
            for y in 0..size.1 as usize {
                let row = unsafe {
                    std::slice::from_raw_parts(
                        (mapped.pData as *const u8).add(y * mapped.RowPitch as usize),
                        size.0 as usize * 4,
                    )
                };
                pixels.extend_from_slice(row);
            }
            unsafe { context.Unmap(&staging, 0) };
            pixels
        };
        assert!(readback(&mut liquid, params)
            .chunks_exact(4)
            .any(|px| px[..3].iter().any(|v| *v > 20)));
        for index in crate::themes::SPEAKER..=crate::themes::NORDIC_AURORA {
            let mut p = LiquidParams::new(
                crate::themes::theme(index)
                    .gradient
                    .map(crate::palette::pack),
                0.,
                1.,
                0.,
                size.0 as f32 / size.1 as f32,
                false,
            );
            p.flags[3] = index as f32;
            p.reaction = Reaction::from(crate::waves::Frame {
                bands: [0.55, 0.36, 0.2, 0.72],
                wave: [3.6, 5.4, 0., 1.2],
                bands6: [0.5, 0.3, 0.6, 0.4, 0.2, 0.8],
                onsets: [0.4; crate::beat::BANDS],
                echo_life: [0.6; crate::beat::BANDS],
                echo_amp: [0.5; crate::beat::BANDS],
                ..crate::waves::Frame::default()
            });
            let bass = readback(&mut liquid, p);

            for impulse in [0.2, 0.8] {
                // The impulse drives the legacy themes; the six-band levels
                // drive every new preview theme. Move both so every index is
                // exercised through a uniform it actually reads.
                p.reaction.bands[3] = impulse;
                p.reaction.levels = [[impulse; 4]; 2];
                let other = readback(&mut liquid, p);
                assert!(
                    bass.iter()
                        .zip(&other)
                        .filter(|(a, b)| a.abs_diff(**b) > 4)
                        .count()
                        > bass.len() / 1000,
                    "theme {index}"
                );
            }
            p.flags[0] = 1.;
            let still = readback(&mut liquid, p);
            assert!(still.chunks_exact(4).all(|px| px == &still[..4]));
        }

        // flags.z is the cover-art flag, and the album-art look is its only
        // reader: every legacy look (0..=6) must be pixel-identical whichever
        // way it is set. This is the guard against a legacy theme quietly
        // reading it as elapsed seconds again.
        for index in 0..=crate::themes::PRISMATIC_SILK {
            let mut p = LiquidParams::new(
                crate::themes::theme(index)
                    .gradient
                    .map(crate::palette::pack),
                0.7,
                0.5,
                0.4,
                size.0 as f32 / size.1 as f32,
                false,
            );
            p.flags[3] = index as f32;
            p.flags[2] = 0.;
            let without = readback(&mut liquid, p);
            p.flags[2] = 1.;
            let with = readback(&mut liquid, p);
            assert_eq!(without, with, "flags.z is album-art only (theme {index})");
        }

        let tide = |liquid: &mut Liquid, levels| {
            let mut p = LiquidParams::new(
                crate::themes::THEMES[crate::themes::TIDE]
                    .gradient
                    .map(crate::palette::pack),
                0.7,
                1.,
                0.,
                size.0 as f32 / size.1 as f32,
                false,
            );
            p.flags[3] = crate::themes::TIDE as f32;
            p.pools = crate::mist::pools(p.motion[3], p.motion[0], levels);
            readback(liquid, p)
        };
        let idle = tide(&mut liquid, [0.; 3]);

        for i in 0..3 {
            let mut levels = [0.; 3];
            levels[i] = 1.;
            let frame = tide(&mut liquid, levels);
            assert!(
                frame
                    .iter()
                    .zip(&idle)
                    .filter(|(a, b)| a.abs_diff(**b) > 15)
                    .count()
                    > frame.len() / 100
            );
            let row = (size.1 / 2 * size.0 * 4) as usize;
            assert!(frame[row..row + size.0 as usize * 4]
                .chunks_exact(4)
                .all(|px| px[..3].iter().all(|v| *v < 85)));
        }

        // Cover art: the album-art look samples t0, the generation handoff
        // re-uploads once, and clearing the cover returns to the procedural
        // look. Red and blue halves make "the texture is really sampled"
        // visible in the readback.
        //
        // A presenter that just started has uploaded nothing, while the
        // ArtCell may already hold a cover decoded while the mini island was
        // showing. Starting at 0 is what guarantees that cover is uploaded on
        // the first fullscreen frame instead of being skipped as "seen".
        assert_eq!(liquid.art_gen, 0, "a fresh presenter has uploaded nothing");
        let art = ArtCell::new();
        // The size Chrome really serves for a YouTube cover: it must upload
        // like any other thumbnail (see `d3d11 cover uploaded 150x83`).
        let mut pixels = Vec::with_capacity(150 * 83);
        for _ in 0..83 {
            for x in 0..150 {
                pixels.push(if x < 75 { 0xFFFF_0000 } else { 0xFF00_00FF });
            }
        }
        art.store(Some(Artwork {
            width: 150,
            height: 83,
            pixels,
        }));
        assert!(
            art.load_if_newer(0).is_some_and(|(gen, _)| gen >= 1),
            "the cell already has a cover before the session starts"
        );
        let mut p = LiquidParams::new(
            crate::themes::theme(crate::themes::ALBUM_ART)
                .gradient
                .map(crate::palette::pack),
            0.7,
            0.5,
            0.4,
            size.0 as f32 / size.1 as f32,
            false,
        );
        p.flags[3] = crate::themes::ALBUM_ART as f32;
        let procedural = readback(&mut liquid, p);
        liquid.sync_art(&device, &art);
        assert!(liquid.art_ready, "the cover uploaded");
        let covered = readback(&mut liquid, p);
        assert!(
            procedural
                .iter()
                .zip(&covered)
                .filter(|(a, b)| a.abs_diff(**b) > 4)
                .count()
                > procedural.len() / 10,
            "the cover changes the album-art look"
        );
        // BGRA: both cover halves must appear, red-dominant and blue-dominant.
        let red = covered
            .chunks_exact(4)
            .map(|px| px[2] as i32 - px[0] as i32)
            .max()
            .unwrap();
        let blue = covered
            .chunks_exact(4)
            .map(|px| px[0] as i32 - px[2] as i32)
            .max()
            .unwrap();
        assert!(red > 60 && blue > 60, "both halves sampled: {red} {blue}");
        // The generation was consumed: nothing re-uploads until it moves.
        assert!(art.load_if_newer(liquid.art_gen).is_none());
        art.store(None);
        liquid.sync_art(&device, &art);
        assert!(!liquid.art_ready, "clearing the cover clears the flag");
        assert_eq!(readback(&mut liquid, p), procedural, "back to the stops");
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

    /// The six-band frame lands in the two-register arrays in band order, and
    /// the uniform block stays a whole number of float4 slots.
    #[test]
    fn the_reaction_packs_the_six_bands_in_order() {
        let frame = crate::waves::Frame {
            bands: [0.5, 0.4, 0.3, 0.2],
            wave: [1.0, 2.0, 1.0, 0.5],
            bands6: [0.1, 0.2, 0.3, 0.4, 0.5, 0.6],
            onsets: [1.0, 2.0, 3.0, 4.0, 5.0, 6.0],
            echo_life: [0.6, 0.5, 0.4, 0.3, 0.2, 0.1],
            echo_amp: [0.0, 0.1, 0.2, 0.3, 0.4, 0.5],
            impulse: 0.2,
            phase: 2.0,
            seconds: 1.0,
        };
        let reaction = Reaction::from(frame);
        assert_eq!(reaction.bands, frame.bands);
        assert_eq!(reaction.wave, frame.wave);
        assert_eq!(
            reaction.levels,
            [[0.1, 0.2, 0.3, 0.4], [0.5, 0.6, 0.0, 0.0]]
        );
        assert_eq!(
            reaction.onsets,
            [[1.0, 2.0, 3.0, 4.0], [5.0, 6.0, 0.0, 0.0]]
        );
        assert_eq!(reaction.echo_life[0], [0.6, 0.5, 0.4, 0.3]);
        assert_eq!(reaction.echo_amp[1], [0.4, 0.5, 0.0, 0.0]);
        // The cbuffer is exactly the HLSL register count: 22 float4s.
        assert_eq!(std::mem::size_of::<LiquidParams>(), 22 * 16);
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

    /// A default (unpublished) palette is the default theme, never black.
    #[test]
    fn an_unpublished_palette_is_the_default_theme() {
        let mist = crate::themes::THEMES[0].gradient.map(crate::palette::pack);
        assert_eq!(palette_or_mist([0; 4]), mist);
        assert_eq!(palette_or_mist([1, 2, 3, 4]), [1, 2, 3, 4]);
    }

    // --- session readiness -------------------------------------------------

    fn session(
        ready: mpsc::Receiver<Result<(), String>>,
        active: bool,
        alive: bool,
        age: Duration,
    ) -> Session {
        Session {
            stop: Arc::new(AtomicBool::new(false)),
            alive: Arc::new(AtomicBool::new(alive)),
            ready,
            active,
            started: Instant::now()
                .checked_sub(age)
                .expect("the test process is older than the age"),
            join: None,
        }
    }

    /// A slow init is "starting", not a failure: the UI keeps painting through
    /// GDI until the render thread says it is up, then stops.
    #[test]
    fn a_slow_init_becomes_active_without_latching_a_failure() {
        let (tx, rx) = mpsc::channel();
        let mut s = session(rx, false, true, Duration::ZERO);
        assert_eq!(s.poll(), Event::Starting);
        assert!(!s.is_active());
        tx.send(Ok(())).unwrap();
        assert_eq!(s.poll(), Event::Started);
        assert!(s.is_active());
        assert_eq!(s.poll(), Event::Started);
    }

    /// An init error carries its message and is never mistaken for success.
    #[test]
    fn an_init_error_is_reported_with_its_message() {
        let (tx, rx) = mpsc::channel();
        let mut s = session(rx, false, true, Duration::ZERO);
        tx.send(Err("D3D11CreateDevice: no GPU".into())).unwrap();
        assert_eq!(s.poll(), Event::Failed("D3D11CreateDevice: no GPU".into()));
        assert!(!s.is_active());
    }

    /// A thread that exits before reporting ready is a failure, not an
    /// infinite "starting" state that would pin the UI to a dead surface.
    #[test]
    fn a_thread_that_exits_before_ready_is_a_failure() {
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        drop(tx);
        let mut s = session(rx, false, false, Duration::ZERO);
        assert!(matches!(s.poll(), Event::Failed(_)));
    }

    /// A presenter that dies after starting reports it, so the UI can hand the
    /// surface back to GDI instead of leaving the last frame frozen.
    #[test]
    fn a_presenter_that_dies_after_start_reports_died() {
        let (_tx, rx) = mpsc::channel();
        let mut s = session(rx, true, false, Duration::ZERO);
        assert_eq!(s.poll(), Event::Died);
    }

    /// The watchdog only fires after the generous deadline, so a driver call
    /// that takes a few seconds is not mistaken for a failure.
    #[test]
    fn the_watchdog_gives_up_only_after_the_deadline() {
        let (_tx, rx) = mpsc::channel();
        let mut fresh = session(rx, false, true, Duration::from_millis(50));
        assert_eq!(fresh.poll(), Event::Starting);

        let (_tx, rx) = mpsc::channel();
        let mut stale = session(rx, false, true, INIT_TIMEOUT + Duration::from_secs(1));
        match stale.poll() {
            Event::Failed(message) => assert!(message.contains("did not finish")),
            other => panic!("expected a watchdog failure, got {other:?}"),
        }
    }
}
