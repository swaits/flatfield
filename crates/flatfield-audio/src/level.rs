//! Level-step guidance loop (SPEC §4 step 4).
//!
//! The app never changes system volume. This loop records the room's noise
//! first, then plays short band-limited test signals (an up-and-down log
//! sweep across each octave band) in a repeating cycle at one fixed digital
//! level just under the hard output ceiling, so the person's own volume
//! control is the only variable. After each band it reports live readings and
//! an [`Instruction`] from [`LevelJudge`]. It honours the [`StopHandle`] and
//! returns the last reading, which is the level setting to return to for
//! Verify.
//!
//! The backend API is one play/record call per band slot, so updates arrive
//! about 3–4 times per second. Latency up to the slot's tail is tolerated: the
//! band level is the loudest analysis window in the capture.

use crate::{AudioError, Backend, PlayRecordRequest, RecordRequest, StopHandle, linear_to_dbfs};
use crate::{dbfs_to_linear, safety::DEFAULT_CEILING_DBFS, spl_from_dbfs};
use flatfield_dsp::fft::rfft;
pub use flatfield_dsp::level::{
    BandReading, BandStatus, Instruction, LevelAssessment, LevelJudge, LevelTargets, band_centers,
    room_too_loud,
};
use std::f64::consts::{PI, SQRT_2};

/// Fixed digital peak level of the test signal: 1 dB under the -10 dBFS
/// ceiling. Measure uses the same peak level so the sweep plays as loud, at
/// every frequency, as the band signal did.
pub const LEVEL_DIGITAL_DBFS: f64 = -11.0;
/// Nominal UMIK sensitivity when no cal file gives one: -18 dBFS RMS at 94 dB SPL.
pub const NOMINAL_SENSITIVITY_DBFS: f64 = -18.0;
/// Length of one band's test signal (s).
pub const SLOT_S: f64 = 0.16;
/// Capture tail after each slot (s); covers output+input latency.
pub const SLOT_TAIL_S: f64 = 0.10;
/// Analysis window (samples) and hop.
const WIN: usize = 4096;
const HOP: usize = 1024;
/// Raised-cosine fade at both ends of each slot (s).
const FADE_S: f64 = 0.008;

/// Inputs for [`run_level`].
#[derive(Clone, Debug)]
pub struct LevelRequest {
    pub output_device: String,
    pub input_device: String,
    pub output_channel: usize,
    pub input_channel: usize,
    pub sample_rate: u32,
    /// Peak digital level of the test signal (clamped to `ceiling_dbfs`).
    pub digital_dbfs: f64,
    pub ceiling_dbfs: f64,
    pub allow_rate_mismatch: bool,
    /// Octave-band centres to cycle through (see [`band_centers`]).
    pub bands: Vec<f64>,
    pub targets: LevelTargets,
    /// Mic sensitivity: dBFS RMS at 94 dB SPL.
    pub sensitivity_dbfs_at_94: f64,
    /// Mic calibration deviation per band (dB, subtracted), same order as `bands`.
    pub cal_db: Vec<f64>,
    /// Silence recorded first for the noise floor (s).
    pub noise_s: f64,
    /// Stop after this many band slots (tests, CLI). `None` = until stopped.
    pub max_slots: Option<usize>,
    pub stop: StopHandle,
}

impl LevelRequest {
    #[must_use]
    pub fn new(output_device: impl Into<String>, input_device: impl Into<String>) -> Self {
        Self {
            output_device: output_device.into(),
            input_device: input_device.into(),
            output_channel: 0,
            input_channel: 0,
            sample_rate: 48_000,
            digital_dbfs: LEVEL_DIGITAL_DBFS,
            ceiling_dbfs: DEFAULT_CEILING_DBFS,
            allow_rate_mismatch: false,
            bands: band_centers(50.0, 20_000.0),
            targets: LevelTargets::nearfield(),
            sensitivity_dbfs_at_94: NOMINAL_SENSITIVITY_DBFS,
            cal_db: Vec::new(),
            noise_s: 1.0,
            max_slots: None,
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
    /// Latest level per band while it played, dB SPL (`None` until read).
    pub level_spl: Vec<Option<f64>>,
    /// Band that just played.
    pub last_band: Option<usize>,
    /// Decision, once every band has been read at least once (or
    /// immediately for [`Instruction::RoomTooLoud`] before playing).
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
}

/// One band's test signal: a phase-continuous log sweep from `fc/√2` up to
/// `fc·√2` and back, `len` samples, linear `peak` amplitude, with
/// raised-cosine fades so slot edges do not click.
#[must_use]
pub fn band_signal(fc: f64, fs: f64, len: usize, peak: f64) -> Vec<f64> {
    let (lo, hi) = (fc / SQRT_2, fc * SQRT_2);
    let half = (len / 2).max(1) as f64;
    let fade = ((FADE_S * fs) as usize).min(len / 4).max(1);
    let mut phase = 0.0f64;
    (0..len)
        .map(|i| {
            let x = i as f64 / half;
            let pos = if x <= 1.0 { x } else { 2.0 - x };
            let f = lo * (hi / lo).powf(pos);
            phase += 2.0 * PI * f / fs;
            let edge = i.min(len - 1 - i);
            let g = if edge < fade {
                0.5 - 0.5 * (PI * edge as f64 / fade as f64).cos()
            } else {
                1.0
            };
            peak * g * phase.sin()
        })
        .collect()
}

/// Mean-square of `x` inside the octave band around `fc`, from each Hann
/// window of [`WIN`] samples (hop [`HOP`]). Parseval with window power
/// normalisation, so a stationary in-band sine of amplitude `A` reads `A²/2`.
fn band_ms_windows(x: &[f64], fs: f64, fc: f64) -> Vec<f64> {
    if x.len() < WIN {
        return Vec::new();
    }
    let w: Vec<f64> = (0..WIN)
        .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f64 / WIN as f64).cos())
        .collect();
    let w2: f64 = w.iter().map(|v| v * v).sum();
    let bin = fs / WIN as f64;
    let k_lo = ((fc / SQRT_2) / bin).ceil().max(1.0) as usize;
    let k_hi = ((fc * SQRT_2) / bin).floor().min((WIN / 2 - 1) as f64) as usize;
    let mut buf = vec![0.0; WIN];
    let mut out = Vec::with_capacity((x.len() - WIN) / HOP + 1);
    let mut start = 0;
    while start + WIN <= x.len() {
        for (b, (s, wv)) in buf.iter_mut().zip(x[start..start + WIN].iter().zip(&w)) {
            *b = s * wv;
        }
        let spec = rfft(&buf, WIN);
        let p: f64 = spec[k_lo..=k_hi.max(k_lo)]
            .iter()
            .map(|c| c.norm_sqr())
            .sum();
        out.push(2.0 * p / (WIN as f64 * w2));
        start += HOP;
    }
    out
}

/// Band level of a capture while a band plays: the loudest window (dBFS RMS).
#[must_use]
pub fn band_level_dbfs(x: &[f64], fs: f64, fc: f64) -> f64 {
    let m = band_ms_windows(x, fs, fc)
        .into_iter()
        .fold(0.0f64, f64::max);
    linear_to_dbfs(m.sqrt())
}

/// Band noise of a silence recording: the mean over windows (dBFS RMS).
#[must_use]
pub fn band_noise_dbfs(x: &[f64], fs: f64, fc: f64) -> f64 {
    let v = band_ms_windows(x, fs, fc);
    if v.is_empty() {
        return -120.0;
    }
    linear_to_dbfs((v.iter().sum::<f64>() / v.len() as f64).sqrt())
}

/// Run the guidance loop. `on_update` is called after the noise floor and
/// after every band slot; it runs on the caller's (worker) thread.
pub fn run_level(
    backend: &dyn Backend,
    req: LevelRequest,
    on_update: &mut dyn FnMut(&LevelUpdate),
) -> Result<LevelOutcome, AudioError> {
    let fs = req.sample_rate as f64;
    let n = req.bands.len();
    let cal = |i: usize| req.cal_db.get(i).copied().unwrap_or(0.0);
    let to_spl = |dbfs: f64, i: usize| spl_from_dbfs(dbfs, req.sensitivity_dbfs_at_94) - cal(i);

    // 1. Noise floor, before anything plays.
    let mut rec = RecordRequest::seconds(req.noise_s, req.sample_rate);
    rec.input_channel = req.input_channel;
    rec.allow_rate_mismatch = req.allow_rate_mismatch;
    rec.stop = req.stop.clone();
    let silence = backend.record(&req.input_device, rec)?;
    let noise_spl: Vec<f64> = req
        .bands
        .iter()
        .enumerate()
        .map(|(i, &fc)| to_spl(band_noise_dbfs(&silence.samples, fs, fc), i))
        .collect();
    let digital = req.digital_dbfs.min(req.ceiling_dbfs);
    let mut update = LevelUpdate {
        bands: req.bands.clone(),
        noise_spl: noise_spl.clone(),
        level_spl: vec![None; n],
        last_band: None,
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
        });
    }
    on_update(&update);
    if n == 0 {
        return Ok(LevelOutcome {
            last: update,
            stopped: req.stop.is_stopped(),
            room_too_loud: false,
        });
    }

    // 2. Cycle through the bands until stopped.
    let slot_len = (SLOT_S * fs) as usize;
    let signals: Vec<Vec<f64>> = req
        .bands
        .iter()
        .map(|&fc| band_signal(fc, fs, slot_len, dbfs_to_linear(digital)))
        .collect();
    let mut judge = LevelJudge::new(req.targets);
    let mut slot = 0usize;
    loop {
        if req.stop.is_stopped() || req.max_slots.is_some_and(|m| slot >= m) {
            break;
        }
        let i = slot % n;
        let mut pr = PlayRecordRequest::new(signals[i].clone(), req.sample_rate);
        pr.output_channel = req.output_channel;
        pr.input_channel = req.input_channel;
        pr.pre_roll_samples = (0.01 * fs) as usize;
        pr.tail_samples = (SLOT_TAIL_S * fs) as usize;
        pr.ceiling_dbfs = req.ceiling_dbfs;
        pr.allow_rate_mismatch = req.allow_rate_mismatch;
        pr.stop = req.stop.clone();
        let cap = backend.play_record(&req.output_device, &req.input_device, pr)?;
        if cap.stopped || req.stop.is_stopped() {
            break;
        }
        update.level_spl[i] = Some(to_spl(band_level_dbfs(&cap.samples, fs, req.bands[i]), i));
        update.last_band = Some(i);
        if update.level_spl.iter().all(Option::is_some) {
            let readings: Vec<BandReading> = (0..n)
                .map(|k| BandReading {
                    center_hz: req.bands[k],
                    level_spl: update.level_spl[k].unwrap_or(f64::NEG_INFINITY),
                    noise_spl: noise_spl[k],
                })
                .collect();
            update.assessment = Some(judge.assess(&readings));
        }
        on_update(&update);
        slot += 1;
    }
    Ok(LevelOutcome {
        last: update,
        stopped: req.stop.is_stopped(),
        room_too_loud: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FakeBackend;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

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
        be
    }

    #[test]
    fn band_signal_peak_and_band_level_agree() {
        let fs = 48_000.0;
        let x = band_signal(1_000.0, fs, (SLOT_S * fs) as usize, dbfs_to_linear(-11.0));
        let peak = x.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        assert!((linear_to_dbfs(peak) + 11.0).abs() < 0.05);
        // A sine at -11 dBFS peak reads -14 dBFS RMS in its own band...
        assert!((band_level_dbfs(&x, fs, 1_000.0) + 14.0).abs() < 0.6);
        // ...and far less in a band two octaves away.
        assert!(band_level_dbfs(&x, fs, 4_000.0) < -40.0);
    }

    /// The person turns their knob mid-run (the fake's gain changes): the
    /// instruction goes TurnUp → Good.
    #[test]
    fn fake_knob_turn_goes_turn_up_then_good() {
        let gain = Arc::new(AtomicU64::new(0.01f64.to_bits())); // ~58 dB SPL per band
        let plays = Arc::new(AtomicUsize::new(0));
        let be = knob_backend(Arc::clone(&gain), Arc::clone(&plays), 1e-4);
        let mut req = LevelRequest::new("o", "i");
        req.max_slots = Some(60);
        let stop = req.stop.clone();
        let mut seen = Vec::new();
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
            "{seen:?}"
        );
        assert_eq!(seen.last(), Some(&Instruction::Good), "{seen:?}");
        assert!(out.stopped);
        let reading = out.last.assessment.unwrap().reading_spl.unwrap();
        assert!((reading - 70.0).abs() < 1.5, "{reading}");
        assert_eq!(out.last.digital_dbfs, LEVEL_DIGITAL_DBFS);
    }

    #[test]
    fn loud_room_stops_before_playing_anything() {
        let gain = Arc::new(AtomicU64::new(0.04f64.to_bits()));
        let plays = Arc::new(AtomicUsize::new(0));
        // White noise at -40 dBFS RMS: ~62 dB SPL broadband, ~50+ per octave.
        let be = knob_backend(gain, Arc::clone(&plays), 0.01);
        let mut req = LevelRequest::new("o", "i");
        req.max_slots = Some(5);
        let out = run_level(&be, req, &mut |_| {}).unwrap();
        assert!(out.room_too_loud);
        assert_eq!(plays.load(Ordering::SeqCst), 0);
        assert_eq!(
            out.last.assessment.unwrap().instruction,
            Instruction::RoomTooLoud
        );
    }

    #[test]
    fn stop_handle_ends_loop() {
        let gain = Arc::new(AtomicU64::new(0.04f64.to_bits()));
        let plays = Arc::new(AtomicUsize::new(0));
        let be = knob_backend(gain, Arc::clone(&plays), 1e-4);
        let req = LevelRequest::new("o", "i");
        let stop = req.stop.clone();
        let out = run_level(&be, req, &mut |u| {
            if u.last_band == Some(2) {
                stop.stop();
            }
        })
        .unwrap();
        assert!(out.stopped);
        assert_eq!(plays.load(Ordering::SeqCst), 3);
    }
}
