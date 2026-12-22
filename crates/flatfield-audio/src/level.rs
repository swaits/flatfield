//! Level-step guidance loop (SPEC §4 step 4).
//!
//! The app never changes system volume. This loop records the room's noise
//! first, then plays ONE continuous broadband signal, a seamless loop of
//! pink noise ([`level_loop`], about 11 s long so no repetition is audible),
//! at one fixed digital level just under the hard output ceiling, on every
//! channel that will be measured, so the person's own volume control is the
//! only variable. The microphone is analysed continuously with overlapping FFT
//! frames ([`FFT_N`] samples, hop [`HOP`]); the bins are summed into the
//! octave bands, smoothed with a short exponential average, and every frame
//! produces a live reading and an [`Instruction`] from [`LevelJudge`]. The
//! loop honours the [`StopHandle`] and returns the last reading, which is the
//! level setting to return to for Verify.
//!
//! Band levels are reported as the *sine-equivalent* level the Measure sweep
//! will deliver: the sweep puts a full-level sine into one band at a time,
//! while pink noise spreads the same peak over all bands (about 19 dB less
//! per band). The measured band power is divided by the loop's own band power
//! (so the speaker/room/mic transfer is what remains) and re-scaled to a sine
//! at the digital peak level. Room noise is subtracted before and added back
//! after that scaling, so the noise floor keeps its true meaning.

use crate::{AudioError, Backend, LoopStreamRequest, RecordRequest, StopHandle, linear_to_dbfs};
use crate::{dbfs_to_linear, safety::DEFAULT_CEILING_DBFS, spl_from_dbfs};
use flatfield_dsp::fft::{irfft, rfft};
pub use flatfield_dsp::level::{
    BandReading, BandStatus, CORE_BAND_HZ, Instruction, LevelAssessment, LevelJudge, LevelTargets,
    band_centers, room_too_loud,
};
use num_complex::Complex64;
use std::f64::consts::{PI, SQRT_2};

/// Fixed digital peak level of the test signal: 1 dB under the -10 dBFS
/// ceiling. Measure uses the same peak level, so the sweep plays as loud, at
/// every frequency, as a sine at this peak.
pub const LEVEL_DIGITAL_DBFS: f64 = -11.0;
/// Nominal UMIK sensitivity when no cal file gives one: -18 dBFS RMS at 94 dB SPL.
pub const NOMINAL_SENSITIVITY_DBFS: f64 = -18.0;
/// Analysis FFT length (samples); frames are Hann-windowed, so the signal
/// needs no period of its own.
pub const FFT_N: usize = 8192;
/// Samples between analysis frames (50 % overlap: about 12 updates/s at 48 kHz).
pub const HOP: usize = 4096;
/// Capture ignored at the start of playback (s): the output ramp-up plus
/// output and input latency.
const WARMUP_S: f64 = 0.25;
/// Exponential smoothing per update of the band powers: steady, but a knob
/// turn is mostly visible within three updates.
const SMOOTH: f64 = 0.45;
/// Default laptop level loop. Stereo also checks the octave centered at 31.5 Hz.
const LOOP_BAND_HZ: (f64, f64) = (35.0, 20_000.0);
/// Length of the test loop (samples): 2^19, about 11 s at 48 kHz. A short
/// loop is heard as a rhythm (8192 samples pulsed at about 6 Hz).
pub const LOOP_N: usize = 1 << 19;
/// Hop for the noise-floor analysis (75 % overlap).
const NOISE_HOP: usize = FFT_N / 4;

/// Inputs for [`run_level`].
#[derive(Clone, Debug)]
pub struct LevelRequest {
    pub output_device: String,
    pub input_device: String,
    /// Every output channel the noise plays on, at the same level (all the
    /// channels that will be measured, so the level is the real listening
    /// level). Empty plays on `output_channel` alone.
    pub output_channels: Vec<usize>,
    pub output_channel: usize,
    pub input_channel: usize,
    pub sample_rate: u32,
    /// Peak digital level of the test signal (clamped to `ceiling_dbfs`).
    pub digital_dbfs: f64,
    pub ceiling_dbfs: f64,
    pub allow_rate_mismatch: bool,
    /// The calibrated loudness of the microphone is relied on, so its system volume
    /// must be at 100 % (see [`crate::PlayRecordRequest::needs_full_mic_volume`]).
    pub needs_full_mic_volume: bool,
    /// Octave-band centres to read (see [`band_centers`]).
    pub bands: Vec<f64>,
    pub targets: LevelTargets,
    /// Mic sensitivity: dBFS RMS at 94 dB SPL.
    pub sensitivity_dbfs_at_94: f64,
    /// Mic calibration deviation per band (dB, subtracted), same order as `bands`.
    pub cal_db: Vec<f64>,
    /// Silence recorded first for the noise floor (s).
    pub noise_s: f64,
    /// Stop after this many live updates (tests, CLI). `None` = until stopped.
    pub max_updates: Option<usize>,
    pub stop: StopHandle,
}

impl LevelRequest {
    #[must_use]
    pub fn new(output_device: impl Into<String>, input_device: impl Into<String>) -> Self {
        Self {
            output_device: output_device.into(),
            input_device: input_device.into(),
            output_channels: Vec::new(),
            output_channel: 0,
            input_channel: 0,
            sample_rate: 48_000,
            digital_dbfs: LEVEL_DIGITAL_DBFS,
            ceiling_dbfs: DEFAULT_CEILING_DBFS,
            allow_rate_mismatch: false,
            needs_full_mic_volume: false,
            bands: band_centers(50.0, 20_000.0),
            targets: LevelTargets::nearfield(),
            sensitivity_dbfs_at_94: NOMINAL_SENSITIVITY_DBFS,
            cal_db: Vec::new(),
            noise_s: 0.6,
            max_updates: None,
            stop: StopHandle::new(),
        }
    }
}

/// One live update.
#[derive(Clone, Debug, PartialEq)]
pub struct LevelUpdate {
    pub bands: Vec<f64>,
    /// Room noise per band, dB SPL.
    pub noise_spl: Vec<f64>,
    /// Latest sine-equivalent level per band, dB SPL (`None` until read).
    pub level_spl: Vec<Option<f64>>,
    /// Seconds from the start of the noise recording to the end of the
    /// capture this update was computed from (the sample clock, not wall
    /// time).
    pub t_s: f64,
    /// Decision, once the bands have been read (or immediately for
    /// [`Instruction::RoomTooLoud`] before playing).
    pub assessment: Option<LevelAssessment>,
    /// Digital peak level the test signal played at (dBFS).
    pub digital_dbfs: f64,
}

/// How the loop ended. `last` is the level setting noted for Verify.
#[derive(Clone, Debug, PartialEq)]
pub struct LevelOutcome {
    pub last: LevelUpdate,
    /// Ended by the stop handle.
    pub stopped: bool,
    /// Ended before playing anything because the room is too loud.
    pub room_too_loud: bool,
    /// Raw room-silence recording captured before playback (for session autosave).
    pub noise_capture: crate::Capture,
}

/// First and last FFT bin of the octave band around `fc` (inclusive).
fn band_bins(fs: f64, fc: f64, n: usize) -> (usize, usize) {
    let bin = fs / n as f64;
    let lo = ((fc / SQRT_2) / bin).ceil().max(1.0) as usize;
    let hi = ((fc * SQRT_2) / bin).floor().min((n / 2 - 1) as f64) as usize;
    (lo, hi.max(lo))
}

/// The test signal: [`LOOP_N`] samples of band-limited pink noise (power per
/// Hz proportional to 1/f, random but fixed phases), peak-scaled to
/// `digital_dbfs`. It repeats only every ~11 s, which cannot be heard as a
/// rhythm, and the wrap from the last sample to the first is as smooth as
/// any other step, so the loop has no click or gap.
#[must_use]
pub fn level_loop(fs: f64, digital_dbfs: f64) -> Vec<f64> {
    level_loop_for_bands(fs, digital_dbfs, &[])
}

fn level_loop_for_bands(fs: f64, digital_dbfs: f64, bands: &[f64]) -> Vec<f64> {
    // Include the entire bottom octave when requested so that the reading
    // reflects the subwoofer, even with a crossover near the old cutoff.
    let low = if bands.contains(&31.5) {
        31.5 / std::f64::consts::SQRT_2
    } else {
        LOOP_BAND_HZ.0
    };
    let bin = fs / LOOP_N as f64;
    let k_lo = ((low / bin).ceil() as usize).max(1);
    let k_hi = ((LOOP_BAND_HZ.1 / bin).floor() as usize).min(LOOP_N / 2 - 1);
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as f64 / (1u64 << 53) as f64
    };
    let mut spec = vec![Complex64::new(0.0, 0.0); LOOP_N / 2 + 1];
    for (k, slot) in spec.iter_mut().enumerate().take(k_hi + 1).skip(k_lo) {
        let mag = 1.0 / (k as f64).sqrt();
        let phase = 2.0 * PI * next();
        *slot = Complex64::from_polar(mag, phase);
    }
    let mut x = irfft(&spec, LOOP_N);
    let peak = x.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    let g = if peak > 0.0 {
        dbfs_to_linear(digital_dbfs) / peak
    } else {
        0.0
    };
    x.iter_mut().for_each(|v| *v *= g);
    x
}

/// Mean-square power per band of the whole loop (exact, unwindowed).
fn loop_band_ms(x: &[f64], fs: f64, bands: &[f64]) -> Vec<f64> {
    let n = x.len();
    let spec = rfft(x, n);
    let n2 = (n * n) as f64;
    bands
        .iter()
        .map(|&fc| {
            let (lo, hi) = band_bins(fs, fc, n);
            2.0 * spec[lo..=hi].iter().map(|c| c.norm_sqr()).sum::<f64>() / n2
        })
        .collect()
}

/// Per-band mean-square of Hann-windowed [`FFT_N`] frames, one FFT per frame.
struct BandAnalyzer {
    bins: Vec<(usize, usize)>,
    win: Vec<f64>,
    w2: f64,
}

impl BandAnalyzer {
    fn new(fs: f64, bands: &[f64]) -> Self {
        let win: Vec<f64> = (0..FFT_N)
            .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f64 / FFT_N as f64).cos())
            .collect();
        let w2 = win.iter().map(|v| v * v).sum();
        Self {
            bins: bands.iter().map(|&fc| band_bins(fs, fc, FFT_N)).collect(),
            win,
            w2,
        }
    }

    /// Mean-square per band of one frame (`FFT_N` samples). A stationary
    /// in-band sine of amplitude `A` reads `A²/2` (Parseval with window power
    /// normalisation).
    fn frame_ms(&self, frame: &[f64]) -> Vec<f64> {
        let buf: Vec<f64> = frame.iter().zip(&self.win).map(|(s, w)| s * w).collect();
        let spec = rfft(&buf, FFT_N);
        self.bins
            .iter()
            .map(|&(lo, hi)| {
                let p: f64 = spec[lo..=hi].iter().map(|c| c.norm_sqr()).sum();
                2.0 * p / (FFT_N as f64 * self.w2)
            })
            .collect()
    }

    /// Steady room noise per band: the median over frames (hop `hop`) of a
    /// silence recording, so a mouse click, a cough or a door during the
    /// recording does not count as the room's noise (a mean let one click
    /// right at the start make a quiet room "too loud"). A floor value if the
    /// recording is shorter than one frame.
    fn noise_ms(&self, x: &[f64], hop: usize) -> Vec<f64> {
        let n = self.bins.len();
        let mut per_band: Vec<Vec<f64>> = vec![Vec::new(); n];
        let mut start = 0;
        while start + FFT_N <= x.len() {
            for (b, m) in per_band
                .iter_mut()
                .zip(self.frame_ms(&x[start..start + FFT_N]))
            {
                b.push(m);
            }
            start += hop;
        }
        per_band
            .into_iter()
            .map(|mut b| {
                if b.is_empty() {
                    return 1e-12;
                }
                b.sort_by(f64::total_cmp);
                b[b.len() / 2].max(1e-14)
            })
            .collect()
    }
}

/// Streams captured samples into overlapping frames, skipping the warm-up.
struct FrameStream {
    buf: Vec<f64>,
    /// Stream index of `buf[0]`.
    start: usize,
    /// Stream index where the next frame starts.
    next: usize,
}

impl FrameStream {
    fn new(warmup: usize) -> Self {
        Self {
            buf: Vec::new(),
            start: 0,
            next: warmup,
        }
    }

    /// Add a chunk; calls `f(frame, end_index)` for every frame now complete.
    fn push(&mut self, chunk: &[f64], mut f: impl FnMut(&[f64], usize)) {
        self.buf.extend_from_slice(chunk);
        while self.next + FFT_N <= self.start + self.buf.len() {
            let from = self.next - self.start;
            f(&self.buf[from..from + FFT_N], self.next + FFT_N);
            self.next += HOP;
        }
        let drop_to = self.next.saturating_sub(self.start).min(self.buf.len());
        self.buf.drain(..drop_to);
        self.start += drop_to;
    }
}

/// Run the guidance loop. `on_update` is called after the noise floor and
/// after every analysis frame; it runs on the caller's (worker) thread.
pub fn run_level(
    backend: &dyn Backend,
    req: LevelRequest,
    on_update: &mut dyn FnMut(&LevelUpdate),
) -> Result<LevelOutcome, AudioError> {
    let fs = f64::from(req.sample_rate);
    let n = req.bands.len();
    let cal = |i: usize| req.cal_db.get(i).copied().unwrap_or(0.0);
    let to_spl = |ms: f64, i: usize| {
        spl_from_dbfs(
            linear_to_dbfs(ms.max(0.0).sqrt()),
            req.sensitivity_dbfs_at_94,
        ) - cal(i)
    };
    let analyzer = BandAnalyzer::new(fs, &req.bands);

    // 1. Noise floor, before anything plays.
    let mut rec = RecordRequest::seconds(req.noise_s, req.sample_rate);
    rec.input_channel = req.input_channel;
    rec.allow_rate_mismatch = req.allow_rate_mismatch;
    rec.needs_full_mic_volume = req.needs_full_mic_volume;
    rec.stop = req.stop.clone();
    let silence = backend.record(&req.input_device, rec)?;
    let noise_ms = analyzer.noise_ms(&silence.samples, NOISE_HOP);
    let noise_spl: Vec<f64> = noise_ms
        .iter()
        .enumerate()
        .map(|(i, &m)| to_spl(m, i))
        .collect();
    let digital = req.digital_dbfs.min(req.ceiling_dbfs);
    let mut update = LevelUpdate {
        bands: req.bands.clone(),
        noise_spl: noise_spl.clone(),
        level_spl: vec![None; n],
        t_s: req.noise_s,
        assessment: None,
        digital_dbfs: digital,
    };

    let noise_pairs: Vec<(f64, f64)> = req.bands.iter().copied().zip(noise_spl.clone()).collect();
    if room_too_loud(&noise_pairs, &req.targets) {
        update.assessment = Some(LevelAssessment {
            instruction: Instruction::RoomTooLoud,
            reading_spl: None,
            bands: Vec::new(),
            usable: false,
        });
        on_update(&update);
        return Ok(LevelOutcome {
            last: update,
            stopped: false,
            room_too_loud: true,
            noise_capture: silence,
        });
    }
    on_update(&update);
    if n == 0 || req.stop.is_stopped() {
        return Ok(LevelOutcome {
            last: update,
            stopped: req.stop.is_stopped(),
            room_too_loud: false,
            noise_capture: silence,
        });
    }

    // 2. One continuous loop; analyse the capture as it arrives.
    let signal = level_loop_for_bands(fs, digital, &req.bands);
    // Scale from "measured band power with this loop" to "band power of a
    // sine at the digital peak level".
    let sine_ms = dbfs_to_linear(digital - 3.010_299_956_639_812).powi(2);
    let to_sine: Vec<f64> = loop_band_ms(&signal, fs, &req.bands)
        .iter()
        .map(|&p| if p > 1e-20 { sine_ms / p } else { 0.0 })
        .collect();

    let mut judge = LevelJudge::new(req.targets);
    let mut smooth: Option<Vec<f64>> = None;
    let mut frames = FrameStream::new((WARMUP_S * fs) as usize);
    let mut updates = 0usize;
    let mut stream_req = LoopStreamRequest::new(signal, req.sample_rate);
    stream_req.output_channel = req.output_channel;
    stream_req.output_channels = req.output_channels.clone();
    stream_req.input_channel = req.input_channel;
    stream_req.ceiling_dbfs = req.ceiling_dbfs;
    stream_req.allow_rate_mismatch = req.allow_rate_mismatch;
    stream_req.needs_full_mic_volume = req.needs_full_mic_volume;
    stream_req.stop = req.stop.clone();

    let stop = req.stop.clone();
    backend.play_loop(
        &req.output_device,
        &req.input_device,
        stream_req,
        &mut |chunk| {
            frames.push(chunk, |frame, end| {
                if stop.is_stopped() {
                    return;
                }
                let ms = analyzer.frame_ms(frame);
                let sm = match &mut smooth {
                    Some(sm) => {
                        for (s, m) in sm.iter_mut().zip(&ms) {
                            *s += SMOOTH * (m - *s);
                        }
                        sm
                    }
                    none => none.insert(ms),
                };
                for i in 0..n {
                    let sig = (sm[i] - noise_ms[i]).max(0.0);
                    update.level_spl[i] = Some(to_spl(sig * to_sine[i] + noise_ms[i], i));
                }
                let readings: Vec<BandReading> = (0..n)
                    .map(|k| BandReading {
                        center_hz: req.bands[k],
                        level_spl: update.level_spl[k].unwrap_or(f64::NEG_INFINITY),
                        noise_spl: noise_spl[k],
                    })
                    .collect();
                update.assessment = Some(judge.assess(&readings));
                update.t_s = req.noise_s + end as f64 / fs;
                on_update(&update);
                updates += 1;
                if req.max_updates.is_some_and(|m| updates >= m) {
                    stop.stop();
                }
            });
        },
    )?;
    Ok(LevelOutcome {
        last: update,
        stopped: req.stop.is_stopped(),
        room_too_loud: false,
        noise_capture: silence,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FakeBackend;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// Deterministic white noise at linear RMS `rms`.
    fn white(len: usize, rms: f64) -> Vec<f64> {
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        (0..len)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                ((s >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0) * rms * 3f64.sqrt()
            })
            .collect()
    }

    fn knob_backend(gain: Arc<AtomicU64>, plays: Arc<AtomicUsize>, noise_rms: f64) -> FakeBackend {
        let mut be = FakeBackend::with_closure(move |played| {
            plays.fetch_add(1, Ordering::SeqCst);
            let g = f64::from_bits(gain.load(Ordering::SeqCst));
            let mut out = vec![0.0; played.len() + 240]; // 5 ms latency
            for (k, &s) in played.iter().enumerate() {
                out[k + 240] = s * g;
            }
            out
        });
        be.ambient = white(48_000, noise_rms);
        be.loop_speedup = 0.0;
        be
    }

    #[test]
    fn loop_is_pink_peak_limited_and_continuous_at_the_wrap() {
        let fs = 48_000.0;
        let x = level_loop(fs, -11.0);
        assert_eq!(x.len(), LOOP_N);
        let peak = x.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        assert!((linear_to_dbfs(peak) + 11.0).abs() < 0.01);
        // The step across the wrap (last -> first) is no bigger than the
        // largest step inside the loop: no click at the seam.
        let interior = x
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0, f64::max);
        let seam = (x[0] - x[LOOP_N - 1]).abs();
        assert!(seam <= interior, "seam {seam} > interior {interior}");
        let ms = loop_band_ms(&x, fs, &band_centers(50.0, 20_000.0));
        // Pink: equal power per octave band (within 1.5 dB; edge bins differ).
        let db: Vec<f64> = ms.iter().map(|m| 10.0 * m.log10()).collect();
        let (lo, hi) = db
            .iter()
            .fold((f64::MAX, f64::MIN), |(l, h), v| (l.min(*v), h.max(*v)));
        assert!(hi - lo < 3.0, "octave bands spread {lo}..{hi}: {db:?}");
    }

    #[test]
    fn stereo_level_checks_the_sub_octave_at_the_same_peak() {
        let fs = 48_000.0;
        let bands = band_centers(20.0, 20_000.0);
        let signal = level_loop_for_bands(fs, -15.0, &bands);
        let peak = signal.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        assert!((linear_to_dbfs(peak) + 15.0).abs() < 0.01);
        let powers = loop_band_ms(&signal, fs, &bands);
        assert!((10.0 * (powers[0] / powers[1]).log10()).abs() < 0.1);
        assert_eq!(
            level_loop_for_bands(fs, -15.0, &bands[1..]),
            level_loop(fs, -15.0)
        );
    }

    /// The old 8192-sample loop repeated every 170 ms and was heard as a
    /// pulsing. Circular autocorrelation of the loop (it repeats seamlessly):
    /// nothing at any lag between 100 ms and 2 s, and no repeat shorter than
    /// 5 s at all.
    #[test]
    fn loop_has_no_repetition_under_two_seconds() {
        let fs = 48_000.0;
        let x = level_loop(fs, -11.0);
        assert!(x.len() as f64 / fs >= 5.0);
        let spec = rfft(&x, x.len());
        let power: Vec<Complex64> = spec
            .iter()
            .map(|c| Complex64::new(c.norm_sqr(), 0.0))
            .collect();
        let ac = irfft(&power, x.len());
        let r0 = ac[0];
        let from = (0.1 * fs) as usize;
        let to = (2.0 * fs) as usize;
        let worst = ac[from..to]
            .iter()
            .fold(0.0f64, |m, v| m.max((v / r0).abs()));
        assert!(worst < 0.15, "autocorrelation {worst} at a lag of 0.1..2 s");
        // The old loop, for contrast, repeats exactly.
        let old: Vec<f64> = x[..FFT_N].to_vec();
        let both: Vec<f64> = old.iter().chain(&old).copied().collect();
        let n = both.len();
        let sp = rfft(&both, n);
        let pw: Vec<Complex64> = sp
            .iter()
            .map(|c| Complex64::new(c.norm_sqr(), 0.0))
            .collect();
        let a = irfft(&pw, n);
        assert!(a[FFT_N] / a[0] > 0.4, "the check can see a repeat");
    }

    /// The person turns their knob mid-run (the fake's gain changes): the
    /// instruction goes TurnUp -> Good.
    #[test]
    fn fake_knob_turn_goes_turn_up_then_good() {
        let gain = Arc::new(AtomicU64::new(0.01f64.to_bits())); // ~58 dB SPL per band
        let plays = Arc::new(AtomicUsize::new(0));
        let be = knob_backend(Arc::clone(&gain), Arc::clone(&plays), 1e-4);
        let mut req = LevelRequest::new("o", "i");
        req.max_updates = Some(400);
        let stop = req.stop.clone();
        let mut seen: Vec<Instruction> = Vec::new();
        let out = run_level(&be, req, &mut |u| {
            if let Some(a) = &u.assessment {
                let first = seen.is_empty();
                seen.push(a.instruction.clone());
                if first {
                    // 98 + 20·log10(g) dB SPL per band; 70 dB needs g ≈ 0.04.
                    gain.store(0.04f64.to_bits(), Ordering::SeqCst);
                }
                if a.instruction == Instruction::Good {
                    stop.stop();
                }
            }
        })
        .unwrap();
        assert!(
            matches!(seen.first(), Some(Instruction::TurnUp { by_db }) if (*by_db - 12.0).abs() < 1.5),
            "{:?}",
            seen.first()
        );
        assert_eq!(seen.last(), Some(&Instruction::Good));
        assert!(out.stopped);
        let reading = out.last.assessment.unwrap().reading_spl.unwrap();
        assert!((reading - 70.0).abs() < 1.5, "{reading}");
        assert_eq!(out.last.digital_dbfs, LEVEL_DIGITAL_DBFS);
    }

    /// Timing on the sample clock: first reading within 1.5 s of the start of
    /// the noise recording, at least 8 readings per second, none more than
    /// 125 ms apart.
    #[test]
    fn readings_start_fast_and_arrive_at_least_eight_per_second() {
        let gain = Arc::new(AtomicU64::new(0.04f64.to_bits()));
        let plays = Arc::new(AtomicUsize::new(0));
        let be = knob_backend(gain, plays, 1e-4);
        let mut req = LevelRequest::new("o", "i");
        req.max_updates = Some(60);
        let mut times: Vec<f64> = Vec::new();
        run_level(&be, req, &mut |u| {
            if u.level_spl.iter().all(Option::is_some) {
                times.push(u.t_s);
            }
        })
        .unwrap();
        assert!(times.len() >= 60, "{}", times.len());
        assert!(times[0] <= 1.5, "first reading at {} s", times[0]);
        let span = times.last().unwrap() - times[0];
        let rate = (times.len() - 1) as f64 / span;
        assert!(rate >= 8.0, "{rate} readings/s");
        let worst = times.windows(2).map(|w| w[1] - w[0]).fold(0.0, f64::max);
        assert!(worst <= 0.125, "largest gap {worst} s");
    }

    /// The noise plays on every requested channel, at the same level.
    #[test]
    fn noise_plays_on_every_measured_channel_at_equal_level() {
        let gain = Arc::new(AtomicU64::new(0.04f64.to_bits()));
        let be = knob_backend(gain, Arc::new(AtomicUsize::new(0)), 1e-4);
        let mut req = LevelRequest::new("o", "i");
        req.output_channels = vec![0, 1];
        req.max_updates = Some(3);
        run_level(&be, req, &mut |_| {}).unwrap();
        let peaks = be.loop_peaks.lock().unwrap().clone();
        let chans: Vec<usize> = peaks.iter().map(|p| p.0).collect();
        assert_eq!(chans, vec![0, 1]);
        assert!(peaks[0].1 > 0.1, "{peaks:?}");
        assert_eq!(peaks[0].1, peaks[1].1, "levels differ: {peaks:?}");
    }

    #[test]
    fn loud_room_stops_before_playing_anything() {
        let gain = Arc::new(AtomicU64::new(0.04f64.to_bits()));
        let plays = Arc::new(AtomicUsize::new(0));
        // White noise at -40 dBFS RMS: ~62 dB SPL broadband, ~50+ per octave.
        let be = knob_backend(gain, Arc::clone(&plays), 0.01);
        let mut req = LevelRequest::new("o", "i");
        req.max_updates = Some(5);
        let out = run_level(&be, req, &mut |_| {}).unwrap();
        assert!(out.room_too_loud);
        assert_eq!(plays.load(Ordering::SeqCst), 0);
        assert_eq!(
            out.last.assessment.unwrap().instruction,
            Instruction::RoomTooLoud
        );
    }

    /// A mouse click (a short loud burst) at the start of the noise
    /// recording does not make a quiet room "too loud".
    #[test]
    fn click_at_start_of_noise_recording_is_ignored() {
        let gain = Arc::new(AtomicU64::new(0.04f64.to_bits()));
        let plays = Arc::new(AtomicUsize::new(0));
        let mut be = knob_backend(gain, plays, 1e-4);
        for (i, s) in be.ambient.iter_mut().take(2_400).enumerate() {
            *s += 0.3 * (i as f64 * 0.37).sin() * (-(i as f64) / 600.0).exp();
        }
        let mut req = LevelRequest::new("o", "i");
        req.max_updates = Some(1);
        let out = run_level(&be, req, &mut |_| {}).unwrap();
        assert!(!out.room_too_loud, "{:?}", out.last.noise_spl);
    }

    #[test]
    fn stop_handle_ends_loop() {
        let gain = Arc::new(AtomicU64::new(0.04f64.to_bits()));
        let plays = Arc::new(AtomicUsize::new(0));
        let be = knob_backend(gain, plays, 1e-4);
        let req = LevelRequest::new("o", "i");
        let stop = req.stop.clone();
        let mut count = 0;
        let out = run_level(&be, req, &mut |u| {
            if u.level_spl[0].is_some() {
                count += 1;
                if count == 3 {
                    stop.stop();
                }
            }
        })
        .unwrap();
        assert!(out.stopped);
        assert_eq!(count, 3, "no updates after stop");
    }

    /// Per-band logic survives the new signal: a speaker with no bass (first
    /// difference: -40 dB at 63 Hz, rising with frequency) has its low bands
    /// out of range, the loudest band is marked, and the loudest band is
    /// what the judge protects.
    #[test]
    fn weak_bass_is_out_of_range_and_loudest_band_is_marked() {
        let prev = Mutex::new(0.0f64);
        let mut be = FakeBackend::with_closure(move |played| {
            let mut p = prev.lock().unwrap();
            let out: Vec<f64> = played
                .iter()
                .map(|&s| {
                    let y = (s - *p) * 0.05;
                    *p = s;
                    y
                })
                .collect();
            out
        });
        be.ambient = white(48_000, 1e-4);
        be.loop_speedup = 0.0;
        let mut req = LevelRequest::new("o", "i");
        req.max_updates = Some(12);
        let out = run_level(&be, req, &mut |_| {}).unwrap();
        let a = out.last.assessment.unwrap();
        assert!(
            !a.bands[0].in_range,
            "63 Hz should be out of range: {:?}",
            a.bands[0]
        );
        assert!(a.bands.iter().filter(|b| b.loudest).count() == 1);
        assert!(a.bands.iter().skip(5).all(|b| b.in_range));
    }
}
