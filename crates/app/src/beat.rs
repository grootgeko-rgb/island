//! WASAPI loopback capture and the bass-onset DSP behind the beat ripple.
//!
//! Deliberately two halves. `BeatDsp` is pure arithmetic over f32 samples, so
//! the detector is unit-tested without a device. `BeatDetector` owns the COM
//! capture thread and publishes what it hears through atomics; the renderer
//! only ever reads those. A machine with no audio device is not an error: the
//! thread logs why it could not capture and exits, and the fullscreen view
//! opens exactly as it would with a silent backdrop.

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::{GUID, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

// --- DSP -------------------------------------------------------------------

/// The six bands, low to high, as indices into every per-band array.
pub const KICK: usize = 0;
pub const BASS: usize = 1;
pub const GUITAR: usize = 2;
pub const VOCAL: usize = 3;
pub const VIOLIN: usize = 4;
pub const HATS: usize = 5;
/// Number of bands in the shared analysis.
pub const BANDS: usize = 6;

/// Low and high edge of each band in Hz: one high-pass and one low-pass
/// biquad (Q 0.7) per band, in that order, on the mono mix.
const EDGE_HZ: [(f32, f32); BANDS] = [
    (18.0, 80.0),
    (80.0, 260.0),
    (260.0, 750.0),
    (750.0, 2200.0),
    (2200.0, 6000.0),
    (6000.0, 20000.0),
];
/// Biquad Q of both band edges.
const BAND_Q: f32 = 0.7;
/// Mono samples per energy block (10.7 ms at 48 kHz).
const BLOCK: usize = 512;
/// Block energies in the rolling average (about 430 ms at 48 kHz).
const HISTORY: usize = 40;
/// Blocks of history required before an onset can fire.
const WARMUP: usize = 8;
/// How far a block must rise above the rolling average to be an onset.
const ONSET_RATIO: f32 = 1.5;
/// Absolute mean-square floor: a block quieter than this is noise even when
/// it dwarfs a silent average.
const ONSET_FLOOR: f32 = 1e-7;
/// Minimum distance between two onsets of the same band.
const COOLDOWN_S: f32 = 0.090;
/// Per-band envelope attack time.
const ATTACK_S: [f32; BANDS] = [0.018, 0.016, 0.014, 0.012, 0.010, 0.008];
/// Per-band envelope release time.
const RELEASE_S: [f32; BANDS] = [0.240, 0.200, 0.170, 0.150, 0.120, 0.100];
/// RMS-to-presence scale per band: high bands need less RMS to read full.
const PRESENCE: [f32; BANDS] = [4.5, 6.0, 8.0, 10.0, 16.0, 26.0];
/// Onset flash decay time.
const ONSET_DECAY_S: f32 = 0.09;
/// Echo lifetime: an onset's echo amplitude clears after this.
const ECHO_LIFE_S: f32 = 0.65;
/// Impulse decay time.
const IMPULSE_DECAY_S: f32 = 0.12;

/// One block's analysis as published to the renderer: the six band envelopes,
/// the six onset flashes, the echo each onset left behind, the global impulse
/// and the integrated wave phase.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BeatFrame {
    pub levels: [f32; BANDS],
    pub onsets: [f32; BANDS],
    pub echo_life: [f32; BANDS],
    pub echo_amp: [f32; BANDS],
    pub impulse: f32,
    pub phase: f32,
}

/// The 3-band view the GDI painter and the existing theme shaders consume:
/// two neighbouring bands summed per group, clamped to 1. Kick+Bass is the
/// low group, Guitar+Vocal the mid, Violin+Hats the high.
pub fn legacy3(levels: [f32; BANDS]) -> [f32; 3] {
    [
        (levels[KICK] + levels[BASS]).min(1.0),
        (levels[GUITAR] + levels[VOCAL]).min(1.0),
        (levels[VIOLIN] + levels[HATS]).min(1.0),
    ]
}

/// One biquad, direct form II transposed, coefficients normalized by a0.
#[derive(Clone, Copy, Default)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    s1: f32,
    s2: f32,
}

impl Biquad {
    /// RBJ cookbook low-pass at `hz`, Q `q`.
    fn lowpass(fs: f32, hz: f32, q: f32) -> Self {
        let w0 = std::f32::consts::TAU * (hz / fs).clamp(1e-4, 0.49);
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: (1.0 - cos) / 2.0 / a0,
            b1: (1.0 - cos) / a0,
            b2: (1.0 - cos) / 2.0 / a0,
            a1: -2.0 * cos / a0,
            a2: (1.0 - alpha) / a0,
            ..Self::default()
        }
    }

    /// RBJ cookbook high-pass at `hz`, Q `q`.
    fn highpass(fs: f32, hz: f32, q: f32) -> Self {
        let w0 = std::f32::consts::TAU * (hz / fs).clamp(1e-4, 0.49);
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q);
        let a0 = 1.0 + alpha;
        Self {
            b0: (1.0 + cos) / 2.0 / a0,
            b1: -(1.0 + cos) / a0,
            b2: (1.0 + cos) / 2.0 / a0,
            a1: -2.0 * cos / a0,
            a2: (1.0 - alpha) / a0,
            ..Self::default()
        }
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.s1;
        self.s1 = self.b1 * x - self.a1 * y + self.s2;
        self.s2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// One band: its filter chain, rolling energies and envelope state.
struct Band {
    hp: Biquad,
    lp: Biquad,
    /// Running sum of y² for the block in progress.
    sum: f32,
    /// The last HISTORY block energies; the newest overwrites the oldest.
    energies: [f32; HISTORY],
    /// Release-shaped envelope before the attack smoother.
    envelope: f32,
    /// Published envelope, 0..1.
    level: f32,
    /// Onset flash, 0..1, decaying over ONSET_DECAY_S.
    onset: f32,
    /// Seconds since the last onset, as a fraction of ECHO_LIFE_S.
    echo_life: f32,
    /// Echo amplitude of the last onset, held until echo_life ends.
    echo_amp: f32,
    /// Samples since this band's last onset (saturated; MAX before the first).
    since_onset: u64,
}

impl Band {
    fn new(index: usize, fs: f32) -> Self {
        let (low, high) = EDGE_HZ[index];
        Self {
            hp: Biquad::highpass(fs, low, BAND_Q),
            lp: Biquad::lowpass(fs, high, BAND_Q),
            sum: 0.0,
            energies: [0.0; HISTORY],
            envelope: 0.0,
            level: 0.0,
            onset: 0.0,
            echo_life: 1.0,
            echo_amp: 0.0,
            since_onset: u64::MAX,
        }
    }
}

/// Pure DSP: six band-pass filters, block energies, rolling averages, onsets,
/// envelopes, echo, impulse and phase. No Windows types, so every rule here is
/// testable on a synthetic sample stream.
pub struct BeatDsp {
    bands: [Band; BANDS],
    channels: u16,
    /// Samples into the block in progress.
    filled: usize,
    history_index: usize,
    history_count: usize,
    impulse: f32,
    phase: f32,
    last_energy: f32,
    /// Sum of mono² for the block in progress, for the auto-gain.
    mono_sum: f32,
    /// Running RMS the auto-gain normalizes to, 0.28 at rest.
    agc_rms: f32,
    /// Block duration in seconds.
    dt: f32,
    /// Samples that must pass between two onsets of one band.
    cooldown: u64,
}

impl BeatDsp {
    pub fn new(sample_rate: u32, channels: u16) -> Self {
        let fs = sample_rate.max(1) as f32;
        Self {
            bands: std::array::from_fn(|i| Band::new(i, fs)),
            channels: channels.max(1),
            filled: 0,
            history_index: 0,
            history_count: 0,
            impulse: 0.0,
            phase: 0.0,
            last_energy: 0.0,
            mono_sum: 0.0,
            agc_rms: 0.28,
            dt: BLOCK as f32 / fs,
            cooldown: (fs * COOLDOWN_S) as u64,
        }
    }

    /// Feed interleaved f32 samples from one WASAPI packet.
    ///
    /// Downmixes to mono (mean of the channels) and runs it through every
    /// band's filter chain, completing a block every `BLOCK` samples. Returns
    /// the strongest Kick onset peak that fired during the call, if any: that
    /// is the GDI ripple's trigger.
    pub fn push_interleaved(&mut self, samples: &[f32]) -> Option<f32> {
        let ch = self.channels as usize;
        let mut ripple: Option<f32> = None;
        // A trailing partial frame is ignored: WASAPI always delivers whole
        // frames, and a partial one cannot be downmixed.
        for frame in samples.chunks_exact(ch) {
            let mono = frame.iter().sum::<f32>() / ch as f32;
            self.mono_sum += mono * mono;
            for band in &mut self.bands {
                let y = band.lp.process(band.hp.process(mono));
                band.sum += y * y;
            }
            self.filled += 1;
            if self.filled == BLOCK {
                if let Some(peak) = self.finish_block() {
                    ripple = Some(ripple.map_or(peak, |r: f32| r.max(peak)));
                }
            }
        }
        ripple
    }

    /// Mean-square energy of the last block in the low bands (Kick and Bass).
    pub fn last_energy(&self) -> f32 {
        self.last_energy
    }

    /// The current analysis, in the shape the renderer consumes.
    pub fn frame(&self) -> BeatFrame {
        let mut out = BeatFrame::default();
        for (i, band) in self.bands.iter().enumerate() {
            out.levels[i] = band.level;
            out.onsets[i] = band.onset;
            out.echo_life[i] = band.echo_life;
            out.echo_amp[i] = band.echo_amp;
        }
        out.impulse = self.impulse;
        out.phase = self.phase;
        out
    }

    /// Complete one block: per-band energies, rolling averages, onsets,
    /// envelopes, echo and impulse decay, phase. Returns the Kick onset peak
    /// when the Kick band fired.
    fn finish_block(&mut self) -> Option<f32> {
        self.filled = 0;
        let dt = self.dt;
        // Auto-gain: follow the program loudness so quiet tracks still light
        // the bands. Onsets below keep the unscaled energies: the ratio test
        // is level-independent by construction.
        let mono_rms = (self.mono_sum / BLOCK as f32).sqrt();
        self.mono_sum = 0.0;
        if mono_rms > 0.002 {
            let rate = if mono_rms > self.agc_rms {
                dt / 0.15
            } else {
                dt / 3.0
            };
            self.agc_rms += (mono_rms - self.agc_rms) * (1.0 - (-rate).exp());
        }
        let gain = (0.28 / self.agc_rms.max(0.008)).clamp(1.0, 22.0);
        let gain2 = gain * gain;
        let count = self.history_count as f32;
        let warm = self.history_count >= WARMUP;
        let h_index = self.history_index;
        let cooldown = self.cooldown;
        let mut energies = [0.0f32; BANDS];
        let mut averages = [0.0f32; BANDS];
        let mut hits = [false; BANDS];
        let mut peaks = [0.0f32; BANDS];
        for (i, band) in self.bands.iter_mut().enumerate() {
            let e = band.sum / BLOCK as f32;
            band.sum = 0.0;
            let avg = if self.history_count == 0 {
                0.0
            } else {
                band.energies.iter().sum::<f32>() / count
            };
            energies[i] = e;
            averages[i] = avg;
            if warm && e > avg * ONSET_RATIO && e > ONSET_FLOOR && band.since_onset >= cooldown {
                band.since_onset = 0;
                hits[i] = true;
                // A kick out of digital silence is a huge ratio by
                // construction; the cap keeps the flash sane.
                peaks[i] = (e / avg.max(1e-12)).min(2.5);
            } else {
                band.since_onset = band.since_onset.saturating_add(BLOCK as u64);
            }
        }
        // Decay first, so a fresh onset below starts at its full value.
        self.impulse *= (-dt / IMPULSE_DECAY_S).exp();
        let onset_decay = (-dt / ONSET_DECAY_S).exp();
        let echo_step = dt / ECHO_LIFE_S;
        for band in &mut self.bands {
            band.onset *= onset_decay;
            band.echo_life = (band.echo_life + echo_step).min(1.0);
            if band.echo_life >= 1.0 {
                band.echo_amp = 0.0;
            }
        }
        let mut impulse = self.impulse;
        for (i, band) in self.bands.iter_mut().enumerate() {
            let e = energies[i];
            let avg = averages[i];
            let e_s = e * gain2;
            let avg_s = avg * gain2;
            let presence = (e_s.sqrt() * PRESENCE[i]).min(1.0);
            let attack = ((e_s - avg_s * 1.1) / (e_s + avg_s + 1e-5)).clamp(0.0, 1.0);
            let target = if e > ONSET_FLOOR {
                presence * (0.32 + 0.68 * attack)
            } else {
                0.0
            };
            band.envelope = target.max(band.envelope * (-dt / RELEASE_S[i]).exp());
            band.level += (1.0 - (-dt / ATTACK_S[i]).exp()) * (band.envelope - band.level);
            if hits[i] {
                let peak = peaks[i];
                band.onset = (0.5 + 0.28 * peak).min(1.0);
                band.echo_life = 0.0;
                band.echo_amp = (0.55 + 0.25 * peak).min(1.0);
                impulse = impulse.max(0.4 + 0.3 * peak.min(1.5));
            }
            band.energies[h_index] = e;
        }
        self.impulse = impulse;
        self.phase += dt
            * (0.55
                + 1.8 * self.bands[KICK].level
                + 1.2 * self.bands[BASS].level
                + 1.0 * self.bands[GUITAR].level
                + 1.5 * impulse);
        self.history_index = (h_index + 1) % HISTORY;
        self.history_count = (self.history_count + 1).min(HISTORY);
        self.last_energy = (energies[KICK] + energies[BASS]) * 0.5;
        hits[KICK].then_some(peaks[KICK])
    }
}

// --- shared state ----------------------------------------------------------

/// Shared between the capture thread and the renderer. f32 lives in
/// `AtomicU32`/`AtomicU64` as bits: there is no AtomicF32.
///
/// The six-band frame crosses as a seqlock: the capture thread bumps `seq`
/// odd, writes the payload slots, then bumps it even; a reader retries while
/// the number is odd or changed under it, exactly like `d3d::SnapshotCell`.
/// Every payload slot is one `AtomicU64` holding two f32 bit patterns, so the
/// payload needs 13 slots plus the stamp. The GDI ripple keeps its own
/// single-consumer sequence cursor (`take_onset`), unchanged.
#[derive(Default)]
pub struct BeatAtoms {
    origin: std::sync::OnceLock<Instant>,
    /// Seqlock sequence: odd while the frame below is being written.
    seq: AtomicU32,
    /// Wall-clock ms of the last block, for the packet-loss fade.
    stamp_ms: AtomicU64,
    /// Two f32 bit patterns per slot: element 2i in the high half, 2i+1 low.
    levels: [AtomicU64; 3],
    onsets: [AtomicU64; 3],
    echo_life: [AtomicU64; 3],
    echo_amp: [AtomicU64; 3],
    /// Impulse in the low half, phase in the high half.
    impulse_phase: AtomicU64,
    onset_seq: AtomicU32,
    onset_peak: AtomicU32,
    bass_energy: AtomicU32,
}

/// Two f32 as one u64: `a` in the high half, `b` in the low.
fn pack2(a: f32, b: f32) -> u64 {
    (u64::from(a.to_bits()) << 32) | u64::from(b.to_bits())
}

fn unpack2(v: u64) -> (f32, f32) {
    (f32::from_bits((v >> 32) as u32), f32::from_bits(v as u32))
}

impl BeatAtoms {
    /// Publish one block's frame. Capture thread only; readers use [`frame`].
    ///
    /// [`frame`]: Self::frame
    fn publish_frame(&self, frame: &BeatFrame) {
        let origin = self.origin.get_or_init(Instant::now);
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
        // Release: the payload stores below must not become visible before
        // the odd sequence number that announces them.
        fence(Ordering::Release);
        self.stamp_ms
            .store(origin.elapsed().as_millis() as u64, Ordering::Relaxed);
        for i in 0..3 {
            self.levels[i].store(
                pack2(frame.levels[2 * i], frame.levels[2 * i + 1]),
                Ordering::Relaxed,
            );
            self.onsets[i].store(
                pack2(frame.onsets[2 * i], frame.onsets[2 * i + 1]),
                Ordering::Relaxed,
            );
            self.echo_life[i].store(
                pack2(frame.echo_life[2 * i], frame.echo_life[2 * i + 1]),
                Ordering::Relaxed,
            );
            self.echo_amp[i].store(
                pack2(frame.echo_amp[2 * i], frame.echo_amp[2 * i + 1]),
                Ordering::Relaxed,
            );
        }
        self.impulse_phase
            .store(pack2(frame.impulse, frame.phase), Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
    }

    /// Read a consistent frame. Never blocks the writer.
    ///
    /// WASAPI can stop delivering packets altogether on pause or device loss,
    /// so every animated value fades with age: a frozen last block must not
    /// stay on screen. `phase` is an angle and simply holds.
    pub fn frame(&self) -> BeatFrame {
        let Some(origin) = self.origin.get() else {
            return BeatFrame::default();
        };
        loop {
            let before = self.seq.load(Ordering::Acquire);
            if before & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            fence(Ordering::Acquire);
            let stamp = self.stamp_ms.load(Ordering::Relaxed);
            let mut out = BeatFrame::default();
            for i in 0..3 {
                let (a, b) = unpack2(self.levels[i].load(Ordering::Relaxed));
                out.levels[2 * i] = a;
                out.levels[2 * i + 1] = b;
                let (a, b) = unpack2(self.onsets[i].load(Ordering::Relaxed));
                out.onsets[2 * i] = a;
                out.onsets[2 * i + 1] = b;
                let (a, b) = unpack2(self.echo_life[i].load(Ordering::Relaxed));
                out.echo_life[2 * i] = a;
                out.echo_life[2 * i + 1] = b;
                let (a, b) = unpack2(self.echo_amp[i].load(Ordering::Relaxed));
                out.echo_amp[2 * i] = a;
                out.echo_amp[2 * i + 1] = b;
            }
            let (impulse, phase) = unpack2(self.impulse_phase.load(Ordering::Relaxed));
            out.impulse = impulse;
            out.phase = phase;
            fence(Ordering::Acquire);
            if self.seq.load(Ordering::Relaxed) != before {
                continue;
            }
            let age = (origin.elapsed().as_millis() as u64).saturating_sub(stamp);
            let fade = 1. - (age.saturating_sub(35) as f32 / 300.).min(1.);
            for v in out.levels.iter_mut().chain(out.onsets.iter_mut()) {
                *v *= fade;
            }
            for v in out.echo_amp.iter_mut() {
                *v *= fade;
            }
            out.impulse *= fade;
            return out;
        }
    }

    /// The 3-band view the GDI painter draws: the same derivation the shader's
    /// legacy `bands` uniform uses.
    pub fn levels(&self) -> [f32; 3] {
        legacy3(self.frame().levels)
    }

    pub fn bass_energy(&self) -> f32 {
        f32::from_bits(self.bass_energy.load(Ordering::Relaxed))
    }

    /// Render thread consumes onsets: `(new_seq, peak)` when the sequence has
    /// advanced since `last_seq`, else `None`.
    ///
    /// The acquire load pairs with the capture thread's release bump of the
    /// sequence: the peak store happens before it, so seeing the new sequence
    /// guarantees seeing the matching peak. Several onsets between two reads
    /// collapse into the latest one, which is the point of a sequence number.
    pub fn take_onset(&self, last_seq: u32) -> Option<(u32, f32)> {
        let seq = self.onset_seq.load(Ordering::Acquire);
        if seq == last_seq {
            return None;
        }
        Some((seq, f32::from_bits(self.onset_peak.load(Ordering::Relaxed))))
    }
}

/// Publish one block's ripple trigger. The peak is stored *before* the release
/// bump of the sequence, which is what makes it visible to a reader that
/// acquires it.
fn publish(atoms: &BeatAtoms, energy: f32, onset: Option<f32>) {
    atoms.bass_energy.store(energy.to_bits(), Ordering::Relaxed);
    if let Some(peak) = onset {
        atoms.onset_peak.store(peak.to_bits(), Ordering::Relaxed);
        atoms.onset_seq.fetch_add(1, Ordering::Release);
    }
}

// --- capture thread --------------------------------------------------------

/// Owns the WASAPI capture thread. Drop-safe: it signals the thread, waits a
/// bounded time and never lets a stuck driver hang the message loop.
pub struct BeatDetector {
    atoms: Arc<BeatAtoms>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl BeatDetector {
    /// Start loopback capture on a worker thread.
    ///
    /// Never fails: a COM or endpoint error is traced once and the thread
    /// exits, leaving the atomics at zero. Fullscreen opens regardless.
    pub fn start() -> Self {
        let atoms = Arc::new(BeatAtoms::default());
        let stop = Arc::new(AtomicBool::new(false));
        let thread_atoms = Arc::clone(&atoms);
        let thread_stop = Arc::clone(&stop);
        let join = match std::thread::Builder::new()
            .name("wasapi-loopback".into())
            .spawn(move || capture_thread(thread_atoms, thread_stop))
        {
            Ok(handle) => Some(handle),
            Err(err) => {
                crate::trace(&format!("beat capture failed: spawn: {err}"));
                None
            }
        };
        Self { atoms, stop, join }
    }

    pub fn atoms(&self) -> &Arc<BeatAtoms> {
        &self.atoms
    }
}

impl Drop for BeatDetector {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let Some(join) = self.join.take() else {
            return;
        };
        // Bounded wait: the loop wakes every 15 ms, so a healthy thread exits
        // quickly; a stuck driver must not hang the message loop.
        let deadline = Instant::now() + Duration::from_millis(500);
        while !join.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        if join.is_finished() {
            let _ = join.join();
        } else {
            crate::trace("beat capture failed: join timed out; thread detached");
        }
    }
}

/// The MMDeviceEnumerator class, which the windows crate does not name.
const MMDEVICE_ENUMERATOR_CLSID: GUID = GUID::from_u128(0xbcde0395_e52f_467c_8e3d_c4579291692e);
/// The IEEE-float subformat of WAVE_FORMAT_EXTENSIBLE.
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// A 200 ms shared-mode buffer, in 100 ns units.
const BUFFER_100NS: i64 = 2_000_000;

/// Short one-line reason: HRESULT plus the system message.
fn short(err: windows::core::Error) -> String {
    let code = err.code().0 as u32;
    let message = err.message();
    if message.is_empty() {
        format!("0x{code:08X}")
    } else {
        format!("{message} (0x{code:08X})")
    }
}

/// A CoTaskMem-owned pointer, freed on drop: every `?` path releases it.
struct CoTask<T>(*mut T);

impl<T> Drop for CoTask<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0 as *const c_void)) }
        }
    }
}

/// The event handle, closed however the capture exits.
struct Event(HANDLE);

impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn capture_thread(atoms: Arc<BeatAtoms>, stop: Arc<AtomicBool>) {
    unsafe {
        // This thread is fresh, so MTA is uncontended; it is also the only
        // thread that initializes COM here. The main thread is unaffected.
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr.is_err() {
            crate::trace(&format!(
                "beat capture failed: CoInitializeEx 0x{:08X}",
                hr.0 as u32
            ));
            return;
        }
        match run_capture(&atoms, &stop) {
            Ok(()) => crate::trace("beat capture stop"),
            Err(reason) => crate::trace(&format!("beat capture failed: {reason}")),
        }
        CoUninitialize();
    }
}

/// Open the default render endpoint in loopback mode and capture until asked
/// to stop or the device goes away.
unsafe fn run_capture(atoms: &BeatAtoms, stop: &AtomicBool) -> Result<(), String> {
    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDEVICE_ENUMERATOR_CLSID, None, CLSCTX_ALL).map_err(short)?;
    let device = enumerator
        .GetDefaultAudioEndpoint(eRender, eConsole)
        .map_err(short)?;
    let client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(short)?;
    // CoTaskMem-owned; the guard frees it on every path, after Initialize has
    // copied it.
    let mix = CoTask(client.GetMixFormat().map_err(short)?);
    let (sample_rate, channels, is_float) = {
        let f = &*mix.0;
        let is_float = if f.wFormatTag == WAVE_FORMAT_IEEE_FLOAT {
            f.wBitsPerSample == 32
        } else if f.wFormatTag == WAVE_FORMAT_EXTENSIBLE
            && f.cbSize as usize
                >= std::mem::size_of::<WAVEFORMATEXTENSIBLE>() - std::mem::size_of::<WAVEFORMATEX>()
        {
            // The extensible header is packed(1): read the GUID without making
            // an unaligned reference to the field.
            let sub =
                ptr::addr_of!((*(mix.0 as *const WAVEFORMATEXTENSIBLE)).SubFormat).read_unaligned();
            sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        } else {
            false
        };
        (f.nSamplesPerSec, f.nChannels, is_float)
    };
    if !is_float {
        return Err("unsupported mix format (not 32-bit float)".into());
    }
    let mut dsp = BeatDsp::new(sample_rate, channels);
    let event = Event(CreateEventW(None, false, false, PCWSTR::null()).map_err(short)?);
    client
        .Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            BUFFER_100NS,
            0,
            mix.0,
            None,
        )
        .map_err(short)?;
    // The event handle can only be registered once the client is initialized.
    client.SetEventHandle(event.0).map_err(short)?;
    let capture: IAudioCaptureClient = client.GetService().map_err(short)?;
    client.Start().map_err(short)?;
    crate::trace(&format!(
        "beat capture start sample_rate={sample_rate} channels={channels}"
    ));
    let result = capture_loop(atoms, stop, &capture, &mut dsp, event.0);
    let _ = client.Stop();
    result
}

/// Drain packets until told to stop. A stop request is checked at least every
/// 15 ms, the wait timeout, so Drop's bounded join always succeeds on a
/// healthy device.
unsafe fn capture_loop(
    atoms: &BeatAtoms,
    stop: &AtomicBool,
    capture: &IAudioCaptureClient,
    dsp: &mut BeatDsp,
    event: HANDLE,
) -> Result<(), String> {
    let channels = dsp.channels as usize;
    let mut zeros: Vec<f32> = Vec::new();
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        // A timeout is the normal idle case (and the stop-flag poll); never
        // wait INFINITE, or Drop would be unbounded.
        let wait = WaitForSingleObject(event, 15);
        if wait == WAIT_TIMEOUT {
            continue;
        }
        if wait != WAIT_OBJECT_0 {
            return Err(format!("wait failed (0x{:08X})", wait.0));
        }
        loop {
            let packet = capture.GetNextPacketSize().map_err(short)?;
            if packet == 0 {
                break;
            }
            let mut data: *mut u8 = ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            capture
                .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                .map_err(short)?;
            let n = frames as usize * channels;
            let onset = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                // Silent packets still advance the IIR state: feed zeros so
                // the filter decays instead of freezing on stale samples.
                zeros.clear();
                zeros.resize(n, 0.0);
                dsp.push_interleaved(&zeros)
            } else {
                dsp.push_interleaved(std::slice::from_raw_parts(data as *const f32, n))
            };
            capture.ReleaseBuffer(frames).map_err(short)?;
            atoms.publish_frame(&dsp.frame());
            publish(atoms, dsp.last_energy(), onset);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A steady sine at `hz`, amplitude `amp`, `ms` long.
    fn tone(fs: u32, hz: f32, amp: f32, ms: u32) -> Vec<f32> {
        let n = (ms as u64 * fs as u64 / 1000) as usize;
        (0..n)
            .map(|i| amp * (i as f32 * std::f32::consts::TAU * hz / fs as f32).sin())
            .collect()
    }

    /// Steady-state RMS gain of band `band`'s chain for a sine at `hz`.
    fn chain_gain(fs: f32, band: usize, hz: f32) -> f32 {
        let mut hp = Biquad::highpass(fs, EDGE_HZ[band].0, BAND_Q);
        let mut lp = Biquad::lowpass(fs, EDGE_HZ[band].1, BAND_Q);
        let n = fs as usize;
        let (mut sum, mut count) = (0.0, 0);
        for i in 0..n {
            let x = (i as f32 * std::f32::consts::TAU * hz / fs).sin();
            let y = lp.process(hp.process(x));
            if i >= n / 2 {
                sum += y * y;
                count += 1;
            }
        }
        // The input RMS is 1/sqrt(2).
        (sum / count as f32).sqrt() * std::f32::consts::SQRT_2
    }

    #[test]
    fn each_band_chain_passes_its_own_band_and_rejects_neighbours() {
        for fs in [44_100.0, 48_000.0] {
            for (band, (low, high)) in EDGE_HZ.iter().copied().enumerate() {
                let center = (low * high).sqrt();
                let own = chain_gain(fs, band, center);
                assert!(own > 0.7, "band {band} at {center} Hz: {own}");
                for other in 0..BANDS {
                    if other != band {
                        assert!(
                            chain_gain(fs, other, center) < own,
                            "band {other} hears {center} Hz louder than band {band}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_tone_lights_its_band_and_only_far_bands_stay_dark() {
        for (index, hz) in [
            (KICK, 50.),
            (BASS, 150.),
            (GUITAR, 500.),
            (VOCAL, 1000.),
            (VIOLIN, 3500.),
            (HATS, 9000.),
        ] {
            let mut dsp = BeatDsp::new(48_000, 1);
            dsp.push_interleaved(&tone(48_000, hz, 0.5, 400));
            let levels = dsp.frame().levels;
            assert!(levels[index] > 0.15, "{hz} Hz: {levels:?}");
            for (other, level) in levels.iter().enumerate() {
                if other.abs_diff(index) >= 3 {
                    assert!(*level < 0.05, "{hz} Hz: {levels:?}");
                }
            }
        }
    }

    fn kick(fs: u32, amp: f32, ms: u32) -> Vec<f32> {
        let n = (ms as u64 * fs as u64 / 1000) as usize;
        (0..n)
            .map(|i| {
                let t = i as f32 / fs as f32;
                amp * (2.0 * std::f32::consts::PI * 60.0 * t).sin() * (-t / 0.015).exp()
            })
            .collect()
    }

    /// A silent bed with one kick every `period_ms`.
    fn train(fs: u32, period_ms: u32, kicks: u32) -> Vec<f32> {
        let period = (period_ms as u64 * fs as u64 / 1000) as usize;
        let mut out = vec![0.0f32; period * kicks as usize];
        let one = kick(fs, 0.8, 60);
        for b in 0..kicks as usize {
            let at = b * period;
            for (i, s) in one.iter().enumerate() {
                if at + i < out.len() {
                    out[at + i] += s;
                }
            }
        }
        out
    }

    /// Silence before the first kick: the 8-block warm-up would otherwise eat
    /// exactly the first onset of a train that starts at t = 0.
    const LEAD_MS: u32 = 400;

    fn with_lead(fs: u32, samples: &[f32]) -> Vec<f32> {
        let lead = (LEAD_MS as u64 * fs as u64 / 1000) as usize;
        let mut out = vec![0.0; lead];
        out.extend_from_slice(samples);
        out
    }

    /// All onsets for a stream, fed in small packets like WASAPI delivers.
    fn onsets(fs: u32, ch: u16, samples: &[f32]) -> Vec<f32> {
        let mut dsp = BeatDsp::new(fs, ch);
        let mut out = Vec::new();
        let packet = 480 * ch as usize;
        for chunk in samples.chunks(packet) {
            if let Some(peak) = dsp.push_interleaved(chunk) {
                out.push(peak);
            }
        }
        out
    }

    #[test]
    fn a_kick_train_fires_one_onset_per_kick() {
        let samples = with_lead(48_000, &train(48_000, 500, 6));
        let hits = onsets(48_000, 1, &samples);
        assert_eq!(hits.len(), 6, "one onset per kick, got {hits:?}");
        assert!(hits.iter().all(|p| p.is_finite() && *p > 0.0));
    }

    #[test]
    fn a_steady_sine_has_no_onsets() {
        let samples: Vec<f32> = (0..48_000 * 2)
            .map(|i| 0.5 * (2.0 * std::f32::consts::PI * 60.0 * i as f32 / 48_000.0).sin())
            .collect();
        assert_eq!(onsets(48_000, 1, &samples), Vec::<f32>::new());
    }

    #[test]
    fn silence_is_silent_and_finite() {
        let mut dsp = BeatDsp::new(48_000, 2);
        for _ in 0..20 {
            assert_eq!(dsp.push_interleaved(&[0.0; 1024]), None);
        }
        assert_eq!(dsp.last_energy(), 0.0);
        assert!(dsp.last_energy().is_finite());
    }

    #[test]
    fn cold_start_needs_eight_blocks() {
        // A kick inside the warm-up is ignored; the same kick later fires.
        let mut early = vec![0.0f32; 48_000];
        let k = kick(48_000, 0.8, 60);
        for (i, s) in k.iter().enumerate() {
            early[512 * 3 + i] += s;
        }
        assert_eq!(onsets(48_000, 1, &early), Vec::<f32>::new());
        let mut late = vec![0.0f32; 48_000];
        for (i, s) in k.iter().enumerate() {
            late[512 * 20 + i] += s;
        }
        assert_eq!(onsets(48_000, 1, &late).len(), 1);
    }

    #[test]
    fn the_cooldown_suppresses_a_second_kick_too_soon() {
        // Onsets are decided at block boundaries (512 samples = 10.7 ms at
        // 48 kHz), so the exact 90 ms boundary is not resolvable. The window
        // is tested well inside and well outside instead.
        let mut near = vec![0.0f32; 48_000];
        let k = kick(48_000, 0.8, 60);
        for (i, s) in k.iter().enumerate() {
            near[i] += s;
            near[1_920 + i] += s; // 40 ms later
        }
        let near = with_lead(48_000, &near);
        assert_eq!(onsets(48_000, 1, &near).len(), 1, "inside the cooldown");
        let mut far = vec![0.0f32; 48_000];
        for (i, s) in k.iter().enumerate() {
            far[i] += s;
            far[9_600 + i] += s; // 200 ms later
        }
        let far = with_lead(48_000, &far);
        assert_eq!(onsets(48_000, 1, &far).len(), 2, "outside the cooldown");
    }

    #[test]
    fn the_noise_floor_rejects_a_very_quiet_kick() {
        let mut quiet = vec![0.0f32; 48_000];
        let k = kick(48_000, 0.0004, 60);
        for (i, s) in k.iter().enumerate() {
            quiet[9_600 + i] += s;
        }
        assert_eq!(onsets(48_000, 1, &quiet), Vec::<f32>::new());
    }

    #[test]
    fn onset_counts_do_not_depend_on_the_sample_rate() {
        let a = onsets(44_100, 1, &with_lead(44_100, &train(44_100, 500, 6)));
        let b = onsets(48_000, 1, &with_lead(48_000, &train(48_000, 500, 6)));
        assert_eq!(a.len(), b.len());
        assert_eq!(a.len(), 6);
    }

    #[test]
    fn the_downmix_is_the_mean_of_the_channels() {
        // Stereo [signal, silence] is half the mono signal, so a quarter of
        // its energy: mean downmix halves amplitude, and energy is
        // amplitude². A steady tone keeps the comparison on settled blocks.
        let n = BLOCK * 12;
        let mono: Vec<f32> = (0..n)
            .map(|i| (i as f32 * std::f32::consts::TAU * 60.0 / 48_000.0).sin())
            .collect();
        let stereo: Vec<f32> = mono.iter().flat_map(|s| [*s, 0.0]).collect();
        let mut mono_dsp = BeatDsp::new(48_000, 1);
        let mut stereo_dsp = BeatDsp::new(48_000, 2);
        mono_dsp.push_interleaved(&mono);
        stereo_dsp.push_interleaved(&stereo);
        let (m, s) = (mono_dsp.last_energy(), stereo_dsp.last_energy());
        assert!(m > 0.0);
        assert!((s - m / 4.0).abs() < m * 0.01, "stereo {s}, mono {m}");
    }

    #[test]
    fn a_dc_step_settles_to_silence() {
        // Every band edge is a high-pass at 18 Hz or above, so DC decays away.
        let mut dsp = BeatDsp::new(48_000, 1);
        for _ in 0..12 {
            dsp.push_interleaved(&[1.0; BLOCK]);
        }
        assert!(dsp.last_energy() < 1e-4, "{}", dsp.last_energy());
        let frame = dsp.frame();
        assert!(frame.levels.iter().all(|v| v.is_finite() && *v <= 1.0));
    }

    #[test]
    fn publishing_an_onset_hands_it_to_the_renderer_once() {
        let atoms = BeatAtoms::default();
        assert_eq!(atoms.take_onset(0), None);
        publish(&atoms, 0.25, Some(7.5));
        let (seq, peak) = atoms.take_onset(0).expect("an onset");
        assert_eq!(seq, 1);
        assert!((peak - 7.5).abs() < 1e-6);
        assert!((atoms.bass_energy() - 0.25).abs() < 1e-6);
        assert_eq!(atoms.take_onset(seq), None, "consumed");
        // Two onsets before a read: the sequence jumps, latest peak wins.
        publish(&atoms, 0.3, Some(2.0));
        publish(&atoms, 0.4, Some(3.0));
        let (seq, peak) = atoms.take_onset(seq).expect("the newer onset");
        assert_eq!(seq, 3);
        assert!((peak - 3.0).abs() < 1e-6);
    }

    #[test]
    fn the_detector_starts_and_drops_within_a_bounded_time() {
        // Either a thread starts (endpoint found) or it logs failure and
        // exits; both are fine, and Drop must stay bounded.
        let t = Instant::now();
        let detector = BeatDetector::start();
        assert!(detector.atoms().bass_energy().is_finite());
        drop(detector);
        assert!(
            t.elapsed() < Duration::from_secs(1),
            "Drop took {:?}",
            t.elapsed()
        );
    }

    #[test]
    fn echo_life_runs_from_zero_to_one_and_clears_the_amp() {
        let mut dsp = BeatDsp::new(48_000, 1);
        dsp.push_interleaved(&with_lead(48_000, &kick(48_000, 0.8, 60)));
        let frame = dsp.frame();
        assert!(frame.echo_amp[KICK] > 0.5, "{frame:?}");
        assert!(frame.echo_life[KICK] < 1.0);
        assert_eq!(frame.onsets[HATS], 0.0);
        assert_eq!(frame.echo_amp[HATS], 0.0);
        // One second of silence outlives the echo.
        dsp.push_interleaved(&vec![0.0; 48_000]);
        let frame = dsp.frame();
        assert_eq!(frame.echo_life[KICK], 1.0);
        assert_eq!(frame.echo_amp[KICK], 0.0);
    }

    #[test]
    fn the_impulse_decays_by_its_time_constant() {
        let mut dsp = BeatDsp::new(48_000, 1);
        dsp.impulse = 0.6;
        let blocks = 10;
        dsp.push_interleaved(&vec![0.0; blocks * BLOCK]);
        let expected = 0.6 * (-(blocks as f32) * dsp.dt / IMPULSE_DECAY_S).exp();
        assert!((dsp.impulse - expected).abs() < 1e-6);
    }

    #[test]
    fn the_phase_integrates_the_band_weights() {
        let mut dsp = BeatDsp::new(48_000, 1);
        let blocks = 20;
        dsp.push_interleaved(&vec![0.0; blocks * BLOCK]);
        let expected = (0.55 * blocks as f32 * dsp.dt) % std::f32::consts::TAU;
        assert!((dsp.phase - expected).abs() < 1e-5);
        // A loud kick/bass block moves it much faster than the base rate.
        let before = dsp.phase;
        dsp.bands[KICK].level = 1.0;
        dsp.bands[BASS].level = 1.0;
        dsp.impulse = 1.0;
        dsp.push_interleaved(&[0.0; BLOCK]);
        let step = dsp.phase - before;
        assert!(step > 2.0 * 0.55 * dsp.dt, "step {step}");
    }

    #[test]
    fn frames_are_finite_and_bounded() {
        let mut dsp = BeatDsp::new(48_000, 2);
        let mut samples: Vec<f32> = with_lead(48_000, &train(48_000, 250, 8));
        samples.extend(std::iter::repeat_n(0.9, 48_000 / 2).flat_map(|v| [v, -v]));
        for chunk in samples.chunks(480 * 2) {
            dsp.push_interleaved(chunk);
            let frame = dsp.frame();
            for i in 0..BANDS {
                assert!(frame.levels[i].is_finite() && (0.0..=1.0).contains(&frame.levels[i]));
                assert!(frame.onsets[i].is_finite() && (0.0..=1.0).contains(&frame.onsets[i]));
                assert!(
                    frame.echo_life[i].is_finite() && (0.0..=1.0).contains(&frame.echo_life[i])
                );
                assert!(frame.echo_amp[i].is_finite() && (0.0..=1.0).contains(&frame.echo_amp[i]));
            }
            assert!(frame.impulse.is_finite() && frame.impulse >= 0.0);
            assert!(frame.phase.is_finite());
        }
    }

    #[test]
    fn publishing_a_frame_round_trips_through_the_seqlock() {
        let atoms = BeatAtoms::default();
        assert_eq!(atoms.frame(), BeatFrame::default());
        let frame = BeatFrame {
            levels: [0.1, 0.2, 0.3, 0.4, 0.5, 0.6],
            onsets: [0.9, 0.0, 0.8, 0.0, 0.7, 0.1],
            echo_life: [0.0, 0.5, 0.9, 1.0, 0.2, 0.3],
            echo_amp: [0.3, 0.0, 0.4, 0.0, 0.5, 0.2],
            impulse: 0.42,
            phase: 1.5,
        };
        atoms.publish_frame(&frame);
        assert_eq!(atoms.frame(), frame);
    }

    #[test]
    fn the_gdi_levels_are_the_three_band_view() {
        let atoms = BeatAtoms::default();
        atoms.publish_frame(&BeatFrame {
            levels: [0.2, 0.3, 0.4, 0.5, 0.6, 0.7],
            ..BeatFrame::default()
        });
        let levels = atoms.levels();
        assert!((levels[0] - 0.5).abs() < 1e-6);
        assert!((levels[1] - 0.9).abs() < 1e-6);
        assert_eq!(levels[2], 1.0, "0.6 + 0.7 clamps");
    }
}
