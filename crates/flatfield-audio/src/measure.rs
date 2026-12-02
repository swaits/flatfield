//! Shared single-channel measurement pipeline (SPEC §5.1–§5.4, §11).
//!
//! Used by both `flatfield-app` and `flatfield-cli measure`:
//! 1. Clamps the requested playback level to the hard safety ceiling.
//! 2. Builds a [`StimulusPlan`] (`[lead][ref][gap][sweep][tail][ref][post]`)
//!    for the requested [`SweepPreset`] and sample rate.
//! 3. Plays and records through a [`Backend`].
//! 4. Detects start/end timing references, estimates clock drift and resamples
//!    when `|drift| > 10 ppm` (per [`TimingConfig`]).
//! 5. Deconvolves and returns the linear IR, arrival relative to the timing
//!    reference, drift ppm, SNR estimate, capture peak dBFS, and the raw
//!    capture for later session autosave.

use crate::backend::CaptureProgress;
use crate::safety::DEFAULT_CEILING_DBFS;
use crate::{
    AudioError, Backend, Capture, PlayRecordRequest, StopHandle, dbfs_to_linear, linear_to_dbfs,
    measure_meters,
};
use flatfield_dsp::deconv::{FullIr, Ir};
use flatfield_dsp::onset::{DEFAULT_THRESHOLD_DB, arrival_s};
use flatfield_dsp::sweep::{Sweep, SweepParams};
use flatfield_dsp::timing::{self, RefParams, StimulusPlan, TimingConfig, TimingError};

/// Sweep preset for a measurement run (SPEC §5.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SweepPreset {
    /// Laptop / nearfield sweep: 50 Hz–20 kHz, 2^18 samples.
    #[default]
    Laptop,
    /// Room sweep: 15 Hz–20 kHz, 2^18 samples.
    Room,
}

impl SweepPreset {
    /// Build [`SweepParams`] for this preset at `fs` Hz and linear peak `amplitude`.
    #[must_use]
    pub fn params(self, fs: f64, amplitude: f64) -> SweepParams {
        let mut p = match self {
            Self::Laptop => SweepParams::laptop(fs),
            Self::Room => SweepParams::room(fs),
        };
        p.amplitude = amplitude;
        p
    }
}

/// Default decay tail inside the [`StimulusPlan`] between sweep end and the
/// end timing reference (seconds). Must cover the linear IR window (`ir_len - ir_pre`).
pub const DEFAULT_PLAN_TAIL_S: f64 = 1.5;

/// Default playback level (dBFS) for measurements.
pub const DEFAULT_LEVEL_DBFS: f64 = -30.0;

/// Inputs for a single-channel measurement run.
#[derive(Clone, Debug)]
pub struct MeasureRequest {
    pub output_device: String,
    pub input_device: String,
    /// Zero-based output channel for the sweep.
    pub output_channel: usize,
    /// Zero-based output channel for the acoustic timing reference.
    /// For single-channel measurements, set equal to `output_channel`.
    pub ref_channel: usize,
    /// Zero-based input channel to capture.
    pub input_channel: usize,
    /// Requested playback level in dBFS (clamped to `ceiling_dbfs`).
    pub level_dbfs: f64,
    /// Hard peak output ceiling in dBFS (SPEC §11).
    pub ceiling_dbfs: f64,
    /// Target sample rate in Hz (default 48,000).
    pub sample_rate: u32,
    pub preset: SweepPreset,
    /// Allow mismatched negotiated input/output sample rates.
    pub allow_rate_mismatch: bool,
    /// Tail duration (seconds) between sweep end and end timing reference.
    pub tail_s: f64,
    pub timing: TimingConfig,
    /// Stop handle shared with UI/CLI panic-stop controls.
    pub stop: StopHandle,
}

impl MeasureRequest {
    /// Build a request with safe defaults (`-30 dBFS` level, `-10 dBFS` ceiling,
    /// 48 kHz, laptop preset, channel 0).
    #[must_use]
    pub fn new(output_device: impl Into<String>, input_device: impl Into<String>) -> Self {
        Self {
            output_device: output_device.into(),
            input_device: input_device.into(),
            output_channel: 0,
            ref_channel: 0,
            input_channel: 0,
            level_dbfs: DEFAULT_LEVEL_DBFS,
            ceiling_dbfs: DEFAULT_CEILING_DBFS,
            sample_rate: 48_000,
            preset: SweepPreset::Laptop,
            allow_rate_mismatch: false,
            tail_s: DEFAULT_PLAN_TAIL_S,
            timing: TimingConfig::default(),
            stop: StopHandle::new(),
        }
    }
}

/// Complete output of a measurement run.
#[derive(Clone, Debug)]
pub struct MeasureResult {
    /// Windowed linear IR with time zero at the start timing-reference arrival.
    pub ir: Ir,
    /// Full deconvolution before windowing.
    pub full: FullIr,
    /// Onset arrival time relative to the timing reference, in seconds.
    pub arrival_s: f64,
    /// OS latency plus reference acoustic path delay, in seconds.
    pub latency_s: f64,
    /// Estimated mic-vs-playback clock drift in ppm (positive = mic fast).
    pub drift_ppm: f64,
    /// True if `|drift_ppm|` exceeded the threshold and the capture was resampled.
    pub drift_corrected: bool,
    /// Estimated in-band IR SNR in dB.
    pub snr_db: f64,
    /// Raw capture peak in dBFS.
    pub peak_dbfs: f64,
    /// True if raw capture samples approached full scale.
    pub clipping: bool,
    /// Actual negotiated input sample rate (Hz).
    pub input_sample_rate: u32,
    /// Actual negotiated output sample rate (Hz).
    pub output_sample_rate: u32,
    /// Effective playback level in dBFS after ceiling clamping.
    pub effective_level_dbfs: f64,
    /// True if `level_dbfs` exceeded `ceiling_dbfs` and was clamped.
    pub level_clamped: bool,
    /// Raw capture (retained for session autosave / WAV export).
    pub capture: Capture,
}

/// Errors from the shared measurement pipeline.
#[derive(Clone, Debug, PartialEq)]
pub enum MeasureError {
    Audio(AudioError),
    Timing(TimingError),
    /// Measurement was halted by the user via [`StopHandle`].
    Stopped,
    /// Single-channel playback backend currently requires `ref_channel == output_channel`.
    UnsupportedRefChannel {
        ref_channel: usize,
        output_channel: usize,
    },
}

impl MeasureError {
    /// Plain-language message suitable for showing directly in the UI.
    #[must_use]
    pub fn plain_message(&self) -> String {
        match self {
            Self::Stopped => "Measurement stopped.".to_string(),
            Self::UnsupportedRefChannel {
                ref_channel,
                output_channel,
            } => format!(
                "Reference channel ({ref_channel}) must match the output channel ({output_channel}) for single-channel measurement."
            ),
            Self::Audio(err) => match err {
                AudioError::DeviceNotFound(name) => {
                    format!("Audio device isn't plugged in or available: {name}.")
                }
                AudioError::AmbiguousDevice(name) => {
                    format!("Several devices match \"{name}\". Pick the exact device.")
                }
                AudioError::SampleRateMismatch {
                    requested,
                    input,
                    output,
                } => {
                    if input != output {
                        format!(
                            "Sample rates differ: input is {input} Hz and output is {output} Hz (expected {requested} Hz)."
                        )
                    } else {
                        format!(
                            "Sample rate mismatch: device uses {input} Hz instead of {requested} Hz."
                        )
                    }
                }
                AudioError::ChannelOutOfRange { channel, channels } => format!(
                    "Selected output channel {} isn't available (device has {channels}).",
                    channel + 1
                ),
                AudioError::Backend(msg) => format!("Audio device error: {msg}"),
                AudioError::NotDirect(msg) => msg.clone(),
            },
            Self::Timing(TimingError::RefNotFound) => {
                "Couldn't hear the timing chirp. Check that the speaker isn't muted and the mic is connected."
                    .to_string()
            }
            Self::Timing(TimingError::CaptureTooShort) => {
                "Recording ended before the sweep finished.".to_string()
            }
        }
    }
}

impl std::fmt::Display for MeasureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Audio(e) => write!(f, "{e}"),
            Self::Timing(e) => write!(f, "{e}"),
            Self::Stopped => write!(f, "measurement stopped by user"),
            Self::UnsupportedRefChannel {
                ref_channel,
                output_channel,
            } => write!(
                f,
                "reference channel {ref_channel} does not match output channel {output_channel}"
            ),
        }
    }
}

impl std::error::Error for MeasureError {}

impl From<AudioError> for MeasureError {
    fn from(e: AudioError) -> Self {
        Self::Audio(e)
    }
}

impl From<TimingError> for MeasureError {
    fn from(e: TimingError) -> Self {
        Self::Timing(e)
    }
}

/// Run a full single-channel measurement using `backend`.
pub fn measure(backend: &dyn Backend, req: MeasureRequest) -> Result<MeasureResult, MeasureError> {
    measure_take(backend, req, &[], None)
}

/// As [`measure`], with the same stimulus (timing references included) also played on
/// `also_output_channels` at once, and live capture progress reported to `progress`.
pub fn measure_take(
    backend: &dyn Backend,
    req: MeasureRequest,
    also_output_channels: &[usize],
    progress: Option<CaptureProgress>,
) -> Result<MeasureResult, MeasureError> {
    if req.ref_channel != req.output_channel {
        return Err(MeasureError::UnsupportedRefChannel {
            ref_channel: req.ref_channel,
            output_channel: req.output_channel,
        });
    }

    // SPEC §11: enforce the hard output ceiling on both sweep and timing refs.
    let effective_level_dbfs = req.level_dbfs.min(req.ceiling_dbfs);
    let level_clamped = effective_level_dbfs < req.level_dbfs;
    let amp = dbfs_to_linear(effective_level_dbfs);
    let fs = req.sample_rate as f64;

    let sweep = Sweep::new(req.preset.params(fs, amp));
    let mut ref_params = RefParams::default_at(fs);
    ref_params.amplitude = amp;
    let reference = ref_params.signal();

    let plan = StimulusPlan::new(1, 0, 0, &sweep, &ref_params, req.tail_s);
    let stimulus = plan
        .render(&sweep, &reference)
        .into_iter()
        .next()
        .unwrap_or_default();

    let mut play_req = PlayRecordRequest::new(stimulus, req.sample_rate);
    play_req.output_channel = req.output_channel;
    play_req.input_channel = req.input_channel;
    play_req.ceiling_dbfs = req.ceiling_dbfs;
    play_req.allow_rate_mismatch = req.allow_rate_mismatch;
    play_req.stop = req.stop.clone();
    play_req.also_output_channels = also_output_channels.to_vec();
    play_req.progress = progress;

    let cap = backend.play_record(&req.output_device, &req.input_device, play_req)?;
    if cap.stopped {
        return Err(MeasureError::Stopped);
    }

    let meters = measure_meters(&cap.samples);
    let analysis = timing::analyze(
        cap.trimmed_to_playback(),
        &plan,
        &sweep,
        &reference,
        &req.timing,
    )?;
    let arrival = arrival_s(
        &analysis.ir.samples,
        analysis.ir.fs,
        analysis.ir.t0,
        DEFAULT_THRESHOLD_DB,
    );
    let snr_db = snr_estimate_db(&analysis.ir.samples);

    Ok(MeasureResult {
        ir: analysis.ir,
        full: analysis.full,
        arrival_s: arrival,
        latency_s: analysis.latency_s,
        drift_ppm: analysis.drift_ppm,
        drift_corrected: analysis.drift_corrected,
        snr_db,
        peak_dbfs: meters.peak_dbfs,
        clipping: meters.clipping,
        input_sample_rate: cap.input_sample_rate,
        output_sample_rate: cap.output_sample_rate,
        effective_level_dbfs,
        level_clamped,
        capture: cap,
    })
}

/// In-band SNR estimate: IR peak vs the quietest of 8 IR segments (excluding
/// the segment holding the peak), in dB.
#[must_use]
pub fn snr_estimate_db(ir: &[f64]) -> f64 {
    if ir.is_empty() {
        return 0.0;
    }
    let peak = ir.iter().fold(0.0f64, |m, s| m.max(s.abs()));
    let seg = (ir.len() / 8).max(1);
    let peak_seg = ir.iter().position(|s| s.abs() >= peak).unwrap_or(0) / seg;
    let mut noise = f64::INFINITY;
    for (i, chunk) in ir.chunks(seg).enumerate() {
        if i == peak_seg {
            continue;
        }
        let rms = (chunk.iter().map(|s| s * s).sum::<f64>() / chunk.len() as f64).sqrt();
        noise = noise.min(rms);
    }
    if !noise.is_finite() || noise <= 0.0 {
        return linear_to_dbfs(peak) + 120.0;
    }
    20.0 * (peak / noise).log10()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FakeBackend;
    use flatfield_dsp::response::{db, log_grid, response};
    use flatfield_dsp::sim::SimSystem;

    #[test]
    fn snr_estimate_on_impulse() {
        let mut ir = vec![0.001; 8000];
        ir[4500] = 1.0;
        let snr = snr_estimate_db(&ir);
        assert!(snr > 55.0 && snr < 65.0, "{snr}");
    }

    #[test]
    fn measure_delay_gain_recovers_gain_and_latency() {
        let delay_samples = 480; // 10 ms at 48 kHz
        let gain = 0.5; // -6.0206 dB
        let be = FakeBackend::delay_gain(delay_samples, gain);
        let req = MeasureRequest::new("Fake Output", "Fake UMIK-1");
        let res = measure(&be, req).expect("measurement succeeds");

        assert!(!res.drift_corrected);
        assert!(res.drift_ppm.abs() < 0.5, "drift={}", res.drift_ppm);
        assert!(
            (res.latency_s - 0.010).abs() < 0.05e-3,
            "latency={}",
            res.latency_s
        );
        // Same channel for ref & sweep -> arrival relative to ref is ~0 ms.
        assert!(res.arrival_s.abs() < 0.05e-3, "arrival={}", res.arrival_s);

        let grid = log_grid(60.0, 20_000.0, 24);
        let resp = response(&res.ir.samples, res.ir.fs, res.ir.t0, &grid);
        let expected_db = 20.0 * gain.log10();
        let worst_err = resp
            .iter()
            .map(|&c| (db(c) - expected_db).abs())
            .fold(0.0f64, f64::max);
        assert!(worst_err < 0.1, "worst gain error {worst_err} dB");
    }

    #[test]
    fn measure_with_drift_estimates_and_corrects() {
        let gain = 0.5;
        let true_drift_ppm = 75.0;
        let be = FakeBackend::with_closure(move |played| {
            let mut sys = SimSystem::flat(48_000.0);
            sys.gain = gain;
            sys.latency_s = 0.010;
            sys.drift_ppm = true_drift_ppm;
            sys.snr_db = Some(60.0);
            sys.run(played, 48_000)
        });
        let req = MeasureRequest::new("Fake Output", "Fake UMIK-1");
        let res = measure(&be, req).expect("measurement with drift succeeds");

        assert!(res.drift_corrected);
        assert!(
            (res.drift_ppm - true_drift_ppm).abs() < 2.0,
            "drift={} vs {}",
            res.drift_ppm,
            true_drift_ppm
        );

        let grid = log_grid(60.0, 20_000.0, 24);
        let resp = response(&res.ir.samples, res.ir.fs, res.ir.t0, &grid);
        let expected_db = 20.0 * gain.log10();
        let worst_err = resp
            .iter()
            .map(|&c| (db(c) - expected_db).abs())
            .fold(0.0f64, f64::max);
        assert!(worst_err < 0.1, "worst gain error {worst_err} dB");
    }

    #[test]
    fn measure_small_drift_below_threshold_not_resampled() {
        let true_drift_ppm = 5.0;
        let be = FakeBackend::with_closure(move |played| {
            let mut sys = SimSystem::flat(48_000.0);
            sys.gain = 0.5;
            sys.latency_s = 0.005;
            sys.drift_ppm = true_drift_ppm;
            sys.run(played, 48_000)
        });
        let req = MeasureRequest::new("Fake Output", "Fake UMIK-1");
        let res = measure(&be, req).expect("measurement succeeds");
        assert!(!res.drift_corrected);
        assert!(
            (res.drift_ppm - true_drift_ppm).abs() < 2.0,
            "drift={}",
            res.drift_ppm
        );
    }

    #[test]
    fn measure_clamps_level_to_ceiling() {
        let be = FakeBackend::delay_gain(100, 1.0);
        let mut req = MeasureRequest::new("Fake Output", "Fake UMIK-1");
        req.level_dbfs = 0.0; // above -10 dBFS ceiling
        let res = measure(&be, req).expect("measurement succeeds");
        assert!(res.level_clamped);
        assert_eq!(res.effective_level_dbfs, DEFAULT_CEILING_DBFS);
        assert!(res.peak_dbfs <= DEFAULT_CEILING_DBFS + 0.05);
    }

    #[test]
    fn measure_stop_returns_stopped_error() {
        let mut be = FakeBackend::delay_gain(0, 1.0);
        be.stop_after_samples = Some(5_000);
        let req = MeasureRequest::new("Fake Output", "Fake UMIK-1");
        let err = measure(&be, req).unwrap_err();
        assert_eq!(err, MeasureError::Stopped);
    }

    #[test]
    fn measure_rate_mismatch_surfaces_plain_error() {
        let be = FakeBackend::delay_gain(0, 1.0).with_rates(44_100, 48_000);
        let req = MeasureRequest::new("Fake Output", "Fake UMIK-1");
        let err = measure(&be, req).unwrap_err();
        assert!(matches!(
            err,
            MeasureError::Audio(AudioError::SampleRateMismatch { .. })
        ));
        assert!(err.plain_message().contains("Sample rates differ"));
    }
}
