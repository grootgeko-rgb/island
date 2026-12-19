//! D3D11 background presenter for the fullscreen surface (3.3a).
//!
//! The GDI painter in `fullscreen.rs` stays the fallback: it runs under
//! reduced motion, when `ISLAND_FORCE_GDI` is set, and whenever the D3D11
//! device or swapchain cannot be created. When this module runs, it owns
//! fullscreen presentation: a flip-discard swapchain bound to `hwnd_full`,
//! cleared to the Mist dark and presented at vsync from its own thread.
//!
//! 3.3a draws the background only: no D2D, no DWrite, no shader, no lyric text.
//! The render thread never touches the GDI surface, the motion model or the
//! player clock. What it needs from the UI thread crosses through
//! [`SnapshotCell`], a seqlock that never blocks either side.

use std::ffi::c_void;
use std::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11RenderTargetView, ID3D11Texture2D,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, IDXGIAdapter, IDXGIFactory2, IDXGIOutput, IDXGISwapChain1,
    DXGI_CREATE_FACTORY_FLAGS, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows_sys::Win32::Foundation::RECT;
use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;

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

// --- snapshot handoff ------------------------------------------------------

/// Everything the render thread may need from the UI thread, in 3.3a and
/// later: the effective lyric position, the transport state, the lyric
/// document identity and the beat atoms.
///
/// Plain data on purpose: a seqlock can only copy a `Copy` payload, and a
/// snapshot with references or a `String` would need a lock.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Snapshot {
    /// Playback position in ms after the global and per-track offsets.
    pub at_ms: u64,
    pub is_playing: bool,
    pub held_at_end: bool,
    /// Lyrics generation: moves when the lyric document is replaced.
    pub track_gen: u64,
    /// Latest onset sequence and bass energy from the beat detector.
    pub beat_seq: u32,
    pub bass_energy: f32,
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
    flags: AtomicU32,
    track_gen: AtomicU64,
    beat_seq: AtomicU32,
    bass_energy: AtomicU32,
}

const FLAG_PLAYING: u32 = 1;
const FLAG_HELD_AT_END: u32 = 2;

impl SnapshotCell {
    pub const fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            at_ms: AtomicU64::new(0),
            flags: AtomicU32::new(0),
            track_gen: AtomicU64::new(0),
            beat_seq: AtomicU32::new(0),
            bass_energy: AtomicU32::new(0),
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
        let mut flags = 0;
        if snap.is_playing {
            flags |= FLAG_PLAYING;
        }
        if snap.held_at_end {
            flags |= FLAG_HELD_AT_END;
        }
        self.flags.store(flags, Ordering::Relaxed);
        self.track_gen.store(snap.track_gen, Ordering::Relaxed);
        self.beat_seq.store(snap.beat_seq, Ordering::Relaxed);
        self.bass_energy
            .store(snap.bass_energy.to_bits(), Ordering::Relaxed);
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
            let flags = self.flags.load(Ordering::Relaxed);
            let track_gen = self.track_gen.load(Ordering::Relaxed);
            let beat_seq = self.beat_seq.load(Ordering::Relaxed);
            let bass_energy = f32::from_bits(self.bass_energy.load(Ordering::Relaxed));
            fence(Ordering::Acquire);
            if self.seq.load(Ordering::Relaxed) == before {
                return Snapshot {
                    at_ms,
                    is_playing: flags & FLAG_PLAYING != 0,
                    held_at_end: flags & FLAG_HELD_AT_END != 0,
                    track_gen,
                    beat_seq,
                    bass_energy,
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

// --- session ---------------------------------------------------------------

/// The running render thread. Dropping it stops and joins the thread (bounded),
/// which is also when the swapchain, views and device are released: they are
/// locals of the thread.
pub struct Session {
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl Session {
    /// Spawn the render thread and wait, bounded, until it has created the
    /// device and swapchain. `Err` means "use the GDI painter": the thread has
    /// already exited, or will exit without presenting.
    pub fn start(hwnd: *mut c_void, snap: Arc<SnapshotCell>) -> Result<Self, String> {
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
            .spawn(move || render_thread(hwnd, snap, thread_stop, thread_alive, ready_tx))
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

fn render_thread(
    hwnd: usize,
    snap: Arc<SnapshotCell>,
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    ready: mpsc::Sender<Result<(), String>>,
) {
    let hwnd = HWND(hwnd as *mut c_void);
    let mut presenter = match Presenter::new(hwnd) {
        Ok(presenter) => presenter,
        Err(err) => {
            let _ = ready.send(Err(err));
            alive.store(false, Ordering::Relaxed);
            return;
        }
    };
    if ready.send(Ok(())).is_err() || stop.load(Ordering::Relaxed) {
        alive.store(false, Ordering::Relaxed);
        return;
    }
    presenter.run(&snap, &stop);
    alive.store(false, Ordering::Relaxed);
}

/// The D3D11 objects, all created and released on the render thread.
struct Presenter {
    hwnd: HWND,
    swap: IDXGISwapChain1,
    /// `None` only while a resize is between buffers, or after a failed one.
    rtv: Option<ID3D11RenderTargetView>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    size: (u32, u32),
    /// The Mist dark, linear in the swapchain's sRGB-less UNORM space: a
    /// solid colour for 3.3a, the reduced-motion backdrop of 2.6.
    color: [f32; 4],
}

impl Presenter {
    fn new(hwnd: HWND) -> Result<Self, String> {
        let size = client_size(hwnd).unwrap_or((0, 0));
        if size.0 == 0 || size.1 == 0 {
            return Err(format!("fullscreen window is {}x{}", size.0, size.1));
        }
        let (device, context) = create_device()?;
        let swap = create_swapchain(hwnd, size, &device)?;
        let rtv = back_buffer_view(&swap, &device)?;
        let base = crate::mist::BASE;
        Ok(Self {
            hwnd,
            swap,
            rtv: Some(rtv),
            device,
            context,
            size,
            color: [
                base[0] as f32 / 255.0,
                base[1] as f32 / 255.0,
                base[2] as f32 / 255.0,
                1.0,
            ],
        })
    }

    /// Clear and present until `stop`. Present(1, 0) is the whole cadence: it
    /// blocks at vsync, so this loop is the 60 Hz clock the UI thread no
    /// longer has to provide.
    fn run(&mut self, snap: &SnapshotCell, stop: &AtomicBool) {
        // The 2.0 frame ring, now fed by the render thread: frame time is
        // Clear + Present, interval is present-to-present. The GDI fallback
        // keeps its own ring on the UI thread; only one path runs at a time.
        let mut frames = crate::fullscreen::FrameRing::new();
        while !stop.load(Ordering::Relaxed) {
            let start = Instant::now();
            if let Err(err) = self.resize_if_needed() {
                crate::trace(&format!(
                    "d3d11 renderer stopped: {err}; falling back to GDI"
                ));
                return;
            }
            // 3.3a consumes nothing yet; 3.3b will read the lyric fields here.
            let _snapshot = snap.load();
            let Some(rtv) = &self.rtv else {
                return;
            };
            unsafe { self.context.ClearRenderTargetView(rtv, &self.color) };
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

    /// Follow the window's client size. A resize only happens on a display
    /// change while fullscreen; ResizeBuffers requires the back-buffer view to
    /// be released first.
    fn resize_if_needed(&mut self) -> Result<(), String> {
        let Some(size) = client_size(self.hwnd) else {
            return Ok(());
        };
        if size == self.size || size.0 == 0 || size.1 == 0 {
            return Ok(());
        }
        let old = self.rtv.take();
        match unsafe {
            self.swap.ResizeBuffers(
                0,
                size.0,
                size.1,
                DXGI_FORMAT_UNKNOWN,
                DXGI_SWAP_CHAIN_FLAG(0),
            )
        } {
            Ok(()) => {
                self.size = size;
                self.rtv = Some(back_buffer_view(&self.swap, &self.device)?);
                Ok(())
            }
            Err(err) => {
                // The buffers are unchanged, so the old view is still valid:
                // keep presenting at the old size rather than going black.
                self.rtv = old;
                crate::trace(&format!(
                    "d3d11 resize to {}x{} failed: {err}; keeping {}x{}",
                    size.0, size.1, self.size.0, self.size.1
                ));
                Ok(())
            }
        }
    }
}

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
        // BGRA: the format D2D text will want in 3.3b, so no conversion later.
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

fn back_buffer_view(
    swap: &IDXGISwapChain1,
    device: &ID3D11Device,
) -> Result<ID3D11RenderTargetView, String> {
    let buffer: ID3D11Texture2D =
        unsafe { swap.GetBuffer(0) }.map_err(|err| format!("GetBuffer: {err}"))?;
    let mut view: Option<ID3D11RenderTargetView> = None;
    unsafe { device.CreateRenderTargetView(&buffer, None, Some(&mut view)) }
        .map_err(|err| format!("CreateRenderTargetView: {err}"))?;
    view.ok_or_else(|| "CreateRenderTargetView: no view".to_string())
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
            at_ms: i,
            is_playing: i % 2 == 0,
            held_at_end: i % 4 < 2,
            track_gen: i,
            beat_seq: i as u32,
            bass_energy: i as f32,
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
            assert_eq!(snap.at_ms, snap.track_gen, "fields from different writes");
            assert_eq!(snap.beat_seq, snap.at_ms as u32);
            assert_eq!(snap.bass_energy, snap.at_ms as f32);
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
}
