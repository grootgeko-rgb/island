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
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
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

/// Low-pass corner: a kick's fundamental, and where the bass line lives.
const LOWPASS_HZ: f32 = 140.0;
/// Mono samples per energy block (10.7 ms at 48 kHz).
const BLOCK: usize = 512;
/// Block energies in the rolling average (about 430 ms at 48 kHz).
const HISTORY: usize = 40;
/// Blocks of history required before an onset can fire.
const WARMUP: usize = 8;
/// How far a block must rise above the rolling average to be an onset.
const ONSET_RATIO: f32 = 1.45;
/// Absolute mean-square floor: RMS 0.001, i.e. -60 dBFS. A block quieter than
/// this is noise even when it dwarfs a silent average.
const NOISE_FLOOR: f32 = 1e-6;
/// Minimum distance between onsets.
const COOLDOWN_MS: u32 = 120;

/// Pure DSP: low-pass, block energy, rolling average, onset. No Windows types,
/// so every rule here is testable on a synthetic sample stream.
pub struct BeatDsp {
    channels: u16,
    /// Direct-form-II-transposed coefficients, already normalized by a0.
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    s1: f32,
    s2: f32,
    /// The last `BLOCK` filtered mono samples.
    ring: [f32; BLOCK],
    next: usize,
    filled: usize,
    /// Rolling block energies; the newest overwrites the oldest.
    energies: [f32; HISTORY],
    e_next: usize,
    e_count: usize,
    /// Mono samples since the last onset (saturated; MAX before the first).
    since_onset: u64,
    /// Samples that must pass between onsets.
    cooldown: u64,
    last_energy: f32,
}

impl BeatDsp {
    pub fn new(sample_rate: u32, channels: u16) -> Self {
        let fs = sample_rate.max(1) as f32;
        // Bilinear transform of a 2nd-order Butterworth low-pass.
        let w0 = 2.0 * std::f32::consts::PI * LOWPASS_HZ / fs;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * std::f32::consts::FRAC_1_SQRT_2);
        let a0 = 1.0 + alpha;
        let b0 = (1.0 - cos) / 2.0 / a0;
        let b1 = (1.0 - cos) / a0;
        let b2 = b0;
        let a1 = -2.0 * cos / a0;
        let a2 = (1.0 - alpha) / a0;
        Self {
            channels: channels.max(1),
            b0,
            b1,
            b2,
            a1,
            a2,
            s1: 0.0,
            s2: 0.0,
            ring: [0.0; BLOCK],
            next: 0,
            filled: 0,
            energies: [0.0; HISTORY],
            e_next: 0,
            e_count: 0,
            since_onset: u64::MAX,
            cooldown: sample_rate as u64 * COOLDOWN_MS as u64 / 1000,
            last_energy: 0.0,
        }
    }

    /// Feed interleaved f32 samples from one WASAPI packet.
    ///
    /// Downmixes to mono (mean of the channels), low-passes, and completes a
    /// block every `BLOCK` samples. Returns the strongest onset peak that
    /// fired during the call, if any.
    pub fn push_interleaved(&mut self, samples: &[f32]) -> Option<f32> {
        let ch = self.channels as usize;
        let mut strongest: Option<f32> = None;
        // A trailing partial frame is ignored: WASAPI always delivers whole
        // frames, and a partial one cannot be downmixed.
        for frame in samples.chunks_exact(ch) {
            let mono = frame.iter().sum::<f32>() / ch as f32;
            // DF-II-T: one state update per sample, numerically well behaved
            // for a normalized low-pass.
            let y = self.b0 * mono + self.s1;
            self.s1 = self.b1 * mono - self.a1 * y + self.s2;
            self.s2 = self.b2 * mono - self.a2 * y;

            self.ring[self.next] = y;
            self.next = (self.next + 1) % BLOCK;
            self.filled += 1;
            self.since_onset = self.since_onset.saturating_add(1);
            if self.filled == BLOCK {
                if let Some(peak) = self.finish_block() {
                    strongest = Some(strongest.map_or(peak, |s: f32| s.max(peak)));
                }
            }
        }
        strongest
    }

    /// Energy of the last completed block.
    pub fn last_energy(&self) -> f32 {
        self.last_energy
    }

    /// Complete one block: publish its energy, compare with the average of the
    /// previous blocks, and report an onset's peak (E / avg_E).
    fn finish_block(&mut self) -> Option<f32> {
        let energy = self.ring.iter().map(|v| v * v).sum::<f32>() / BLOCK as f32;
        self.last_energy = energy;
        self.filled = 0;
        // Unused history slots stay zero, so the whole array over the count
        // is the rolling mean.
        let avg = if self.e_count == 0 {
            0.0
        } else {
            self.energies.iter().sum::<f32>() / self.e_count as f32
        };
        let warm = self.e_count >= WARMUP;
        let onset = warm
            && energy > avg * ONSET_RATIO
            && energy > NOISE_FLOOR
            && self.since_onset >= self.cooldown;
        self.energies[self.e_next] = energy;
        self.e_next = (self.e_next + 1) % HISTORY;
        self.e_count = (self.e_count + 1).min(HISTORY);
        if onset {
            self.since_onset = 0;
            // Guard the ratio only for the silent-average case: a kick out of
            // digital silence is a huge ratio by construction.
            Some(energy / avg.max(f32::MIN_POSITIVE))
        } else {
            None
        }
    }
}

// --- shared state ----------------------------------------------------------

/// Shared between the capture thread and the renderer. f32 lives in
/// `AtomicU32` as bits: there is no AtomicF32.
#[derive(Default)]
pub struct BeatAtoms {
    bass_energy: AtomicU32,
    onset_seq: AtomicU32,
    onset_peak: AtomicU32,
}

impl BeatAtoms {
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

/// Publish one block. The peak is stored *before* the release bump of the
/// sequence, which is what makes it visible to a reader that acquires it.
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

    pub fn atoms(&self) -> &BeatAtoms {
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
            publish(atoms, dsp.last_energy(), onset);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A kick: 60 Hz sine, sharp attack, 15 ms exponential decay.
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
        // 48 kHz), so the exact 119/121 ms boundary is not resolvable: a
        // kick and its twin 2 ms apart fall in the same block. The window is
        // tested well inside and well outside instead.
        let mut near = vec![0.0f32; 48_000];
        let k = kick(48_000, 0.8, 60);
        for (i, s) in k.iter().enumerate() {
            near[i] += s;
            near[4_800 + i] += s; // 100 ms later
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
        // amplitude². DC keeps the comparison on a settled block.
        let mut mono_dsp = BeatDsp::new(48_000, 1);
        let mut stereo_dsp = BeatDsp::new(48_000, 2);
        let mono: Vec<f32> = vec![1.0; 512 * 12];
        let stereo: Vec<f32> = (0..512 * 12).flat_map(|_| [1.0, 0.0]).collect();
        mono_dsp.push_interleaved(&mono);
        stereo_dsp.push_interleaved(&stereo);
        let (m, s) = (mono_dsp.last_energy(), stereo_dsp.last_energy());
        assert!(m > 0.0);
        assert!((s - m / 4.0).abs() < m * 0.01, "stereo {s}, mono {m}");
    }

    #[test]
    fn block_energy_matches_a_known_signal() {
        // DC passes the low-pass at gain 1: after the transient, a block of
        // 1.0 has mean square 1.0.
        let mut dsp = BeatDsp::new(48_000, 1);
        for _ in 0..12 {
            dsp.push_interleaved(&[1.0; BLOCK]);
        }
        assert!((dsp.last_energy() - 1.0).abs() < 1e-3);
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
}
