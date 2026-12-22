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
use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::deconv::{FullIr, Ir};
use flatfield_dsp::onset::{DEFAULT_THRESHOLD_DB, arrival_s};
use flatfield_dsp::sweep::{Sweep, SweepParams};
use flatfield_dsp::timing::{self, RefParams, StimulusPlan, TimingConfig, TimingError};

/// Top of the close-mic bass sweep, Hz. The close-mic reading is joined onto the ear
/// reading at 1 kHz at most, over the octave above the join (`join_close_mic` in the
/// app), so 2 kHz is the highest it is ever used; 1/3 octave more keeps the sweep's
/// upper edge out of the smoothing there.
pub const CLOSE_MIC_F2_HZ: f64 = 2_500.0;

/// Length of the close-mic bass sweep, samples (3.97 s at 48 kHz). A log sweep's signal
/// over the room's noise at a frequency is set by the time it spends per octave, so it
/// keeps the full sweep's (2^18 samples over 10.97 octaves, 23 906 per octave) over its
/// own 7.97 octaves: nothing of the bass is given up for speed (owner 2026-12-07: "We can
/// NEVER leave any performance on the table"). Its second harmonic lands 0.50 s ahead of
/// the sound, clear of the 0.1 s the bass window opens early.
pub const CLOSE_MIC_SWEEP_LEN: usize = 190_464;

/// Sweep preset for a measurement run (SPEC §5.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SweepPreset {
    /// Laptop / nearfield sweep: 50 Hz–20 kHz, 2^18 samples.
    #[default]
    Laptop,
    /// Room sweep: 15 Hz–20 kHz, 2^18 samples.
    Room,
    /// Close-mic bass sweep, the mic ~2 cm from a speaker: the full sweep's low start
    /// to [`CLOSE_MIC_F2_HZ`], [`CLOSE_MIC_SWEEP_LEN`] samples.
    CloseMic,
}

impl SweepPreset {
    /// Build [`SweepParams`] for this preset at `fs` Hz and linear peak `amplitude`.
    #[must_use]
    pub fn params(self, fs: f64, amplitude: f64) -> SweepParams {
        let mut p = match self {
            Self::Laptop => SweepParams::laptop(fs),
            Self::Room => SweepParams::room(fs),
            Self::CloseMic => SweepParams {
                f2: CLOSE_MIC_F2_HZ,
                len: CLOSE_MIC_SWEEP_LEN,
                ..SweepParams::laptop(fs)
            },
        };
        p.amplitude = amplitude;
        p
    }
}

/// Default decay tail inside the [`StimulusPlan`] between sweep end and the
/// end timing reference (seconds). Must cover the linear IR window
/// (`ir_len - ir_pre` samples: 1.115 s at 48 kHz, 1.214 s at 44.1 kHz) and the
/// 10 ms before the end reference where the analysis gate closes. Anything
/// longer is silence the person sits through after every sweep.
pub const DEFAULT_PLAN_TAIL_S: f64 = 1.25;

/// Capture past the end of the stimulus: the largest sound-card latency the
/// analysis searches (`TimingConfig::max_latency_s`), plus this margin
/// (seconds). The stimulus ends 50 ms after the end timing reference, so the
/// reference is recorded whole at any latency the search can find.
const BATCH_TAIL_MARGIN_S: f64 = 0.1;

/// Samples captured after the stimulus ends, for a single take and for a batch
/// (see [`play_takes`]): the latency the tail must cover
/// ([`MeasureRequest::tail_latency_s`], or the whole search window) plus a margin.
#[must_use]
pub fn batch_tail_samples(req: &MeasureRequest) -> usize {
    let lat = req.tail_latency_s.map_or(req.timing.max_latency_s, |l| {
        l.min(req.timing.max_latency_s)
    });
    ((lat + BATCH_TAIL_MARGIN_S) * f64::from(req.sample_rate)).round() as usize
}

/// Samples to capture after a stimulus of `stimulus_len` samples:
/// [`batch_tail_samples`] for the latency, plus what a fast mic clock adds over the whole
/// stimulus at the most drift the analysis searches
/// ([`TimingConfig::max_drift_ppm`], 1000 ppm). A mic clock `d` fast records
/// `stimulus_len · d` more samples while the stimulus plays, so the last end reference
/// arrives that much later; the tail is sized for it, so drift alone never ends a capture
/// early, however many sweeps share the stream (1000 ppm of a 40 s stream is 40 ms).
#[must_use]
pub fn capture_tail_samples(req: &MeasureRequest, stimulus_len: usize) -> usize {
    let drift = stimulus_len as f64 * req.timing.max_drift_ppm.max(0.0) * 1e-6;
    batch_tail_samples(req) + drift.ceil() as usize
}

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
    /// The calibrated loudness of the microphone is relied on, so its system volume
    /// must be at 100 % (see [`crate::PlayRecordRequest::needs_full_mic_volume`]).
    pub needs_full_mic_volume: bool,
    /// Tail duration (seconds) between sweep end and end timing reference.
    pub tail_s: f64,
    pub timing: TimingConfig,
    /// Stop handle shared with UI/CLI panic-stop controls.
    pub stop: StopHandle,
    /// Play the sweep through this correction (Refine, SPEC §4 step 6b). `None` (the
    /// default) plays the plain sweep, exactly as Measure always has.
    pub sweep_filter: Option<SweepFilter>,
    /// Sound-card latency the capture tail must cover, seconds (see
    /// [`batch_tail_samples`]). `None` (the default) covers the whole search window
    /// (`timing.max_latency_s`, 2 s); a spot sets it from the latency its earlier
    /// sweeps measured, so the person does not sit through 2 s of silence per stream.
    /// A latency beyond it loses only the stream's last end reference
    /// ([`TimingError::CaptureTooShort`]), never a wrong result.
    pub tail_latency_s: Option<f64>,
}

/// A correction the sweep is played through (SPEC §4 step 6b): the exact filters and
/// gain (preamp plus channel trim) an export writes. Only the sweep is filtered; the
/// timing references play as always, and the result's IR is that of the speaker heard
/// through the correction.
#[derive(Clone, Debug, PartialEq)]
pub struct SweepFilter {
    pub filters: Vec<FilterSpec>,
    /// Preamp plus channel trim, dB (≤ 0 for a clip-safe correction).
    pub gain_db: f64,
}

impl SweepFilter {
    /// Filter `x` (in place) at sample rate `fs`.
    pub fn apply(&self, fs: f64, x: &mut [f64]) {
        Cascade::from_specs(&self.filters, fs).process(x);
        let g = dbfs_to_linear(self.gain_db);
        for v in x.iter_mut() {
            *v *= g;
        }
    }
}

/// Filter the sweep and its decay gap (`[plan.sweep_pos, plan.end_ref_pos)`) of a
/// rendered `stimulus` through `f`. If the filtered sweep would peak above `max_peak`
/// (the plain sweep's peak), it is scaled down to it. Returns that scale (≤ 1) so the
/// measured IR can be scaled back.
fn filter_sweep(
    stimulus: &mut [f64],
    plan: &StimulusPlan,
    f: &SweepFilter,
    fs: f64,
    max_peak: f64,
) -> f64 {
    let seg = &mut stimulus[plan.sweep_pos..plan.end_ref_pos];
    f.apply(fs, seg);
    let peak = seg.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    if peak > max_peak && peak > 0.0 {
        // A hair under, so rounding can never leave it a bit above the plain peak.
        let k = max_peak / peak * (1.0 - 1e-9);
        for v in seg.iter_mut() {
            *v *= k;
        }
        k
    } else {
        1.0
    }
}

impl MeasureRequest {
    // The inverse sweep needs a positive amplitude. Refuse silence before
    // generating either the sweep or its timing references.
    pub(crate) fn playback_level(&self) -> Result<f64, AudioError> {
        let db = crate::safety::playback_dbfs(self.level_dbfs, self.ceiling_dbfs);
        if dbfs_to_linear(db) == 0.0 {
            return Err(AudioError::Backend("Invalid playback level.".into()));
        }
        Ok(db)
    }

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
            needs_full_mic_volume: false,
            tail_s: DEFAULT_PLAN_TAIL_S,
            timing: TimingConfig::default(),
            stop: StopHandle::new(),
            sweep_filter: None,
            tail_latency_s: None,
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
    /// The correction could not be calculated from the sweeps (the solve failed).
    SolveFailed,
    /// Single-channel playback backend currently requires `ref_channel == output_channel`.
    UnsupportedRefChannel {
        ref_channel: usize,
        output_channel: usize,
    },
    /// The volume changed since the Level step checked it, so measuring stopped.
    VolumeChanged(VolumeChange),
    /// One or more captured samples hit full scale (>= 0.999).
    Clipped,
    /// Close-mic measurement disagrees with the listening-spot curves (wrong speaker).
    WrongSpeaker {
        expected: String,
    },
}

/// How a sweep showed the volume had changed since the Level step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VolumeChange {
    /// Louder than the sweep before it, or than Level heard.
    Louder,
    /// Much quieter than the sweep before it: takes either side are not mixed.
    Quieter,
    /// The sweep itself was over the ear limit.
    TooLoud,
}

impl MeasureError {
    /// Plain-language message suitable for showing directly in the UI.
    #[must_use]
    pub fn plain_message(&self) -> String {
        match self {
            Self::Stopped => "Measurement stopped.".to_string(),
            Self::SolveFailed => "The correction could not be calculated.".to_string(),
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
            Self::Timing(TimingError::NoSound) => {
                "No sound heard. Check that the speaker isn't muted and the mic is connected."
                    .to_string()
            }
            Self::Clipped => "That sweep was too loud for the microphone.".to_string(),
            Self::WrongSpeaker { expected } => format!(
                "This recording doesn't match the {expected} speaker. Make sure the microphone is close to the {expected} speaker."
            ),
            Self::VolumeChanged(VolumeChange::Louder) => {
                "The sound got louder since the volume was checked, so measuring stopped. \
                 Check the volume again here."
                    .to_string()
            }
            Self::VolumeChanged(VolumeChange::Quieter) => {
                "The sound got quieter since the volume was checked, so measuring stopped. \
                 Check the volume again here."
                    .to_string()
            }
            Self::VolumeChanged(VolumeChange::TooLoud) => {
                "That sweep was too loud for your ears, so measuring stopped. Turn the \
                 volume down, then check it again here."
                    .to_string()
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
            Self::SolveFailed => write!(f, "the correction could not be calculated"),
            Self::VolumeChanged(c) => write!(f, "the volume changed since Level: {c:?}"),
            Self::UnsupportedRefChannel {
                ref_channel,
                output_channel,
            } => write!(
                f,
                "reference channel {ref_channel} does not match output channel {output_channel}"
            ),
            Self::Clipped => write!(f, "capture clipped"),
            Self::WrongSpeaker { expected } => {
                write!(f, "close-mic take does not match {expected} speaker")
            }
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
    let effective_level_dbfs = req.playback_level()?;
    let level_clamped = effective_level_dbfs < req.level_dbfs;
    let amp = dbfs_to_linear(effective_level_dbfs);
    let fs = req.sample_rate as f64;

    let sweep = Sweep::new(req.preset.params(fs, amp));
    let mut ref_params = RefParams::default_at(fs);
    ref_params.amplitude = amp;
    let reference = ref_params.signal();

    let plan = StimulusPlan::new(1, 0, 0, &sweep, &ref_params, req.tail_s);
    let mut stimulus = plan
        .render(&sweep, &reference)
        .into_iter()
        .next()
        .unwrap_or_default();
    // Refine: the sweep through the correction, never louder than the plain sweep.
    let sweep_scale = match &req.sweep_filter {
        Some(f) => filter_sweep(&mut stimulus, &plan, f, fs, amp),
        None => 1.0,
    };

    let mut play_req = PlayRecordRequest::new(stimulus, req.sample_rate);
    play_req.output_channel = req.output_channel;
    play_req.input_channel = req.input_channel;
    play_req.ceiling_dbfs = req.ceiling_dbfs;
    play_req.allow_rate_mismatch = req.allow_rate_mismatch;
    play_req.needs_full_mic_volume = req.needs_full_mic_volume;
    play_req.stop = req.stop.clone();
    play_req.also_output_channels = also_output_channels.to_vec();
    play_req.progress = progress;
    play_req.tail_samples = capture_tail_samples(&req, play_req.stimulus.len());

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
    Ok(finish_take(
        analysis,
        meters,
        sweep_scale,
        effective_level_dbfs,
        level_clamped,
        cap,
    ))
}

/// Turn one take's deconvolution into a [`MeasureResult`]: undo the Refine
/// clip-safety scale, onset arrival, and the SNR estimate. `capture` and
/// `meters` are the caller's (single take or one slice of a batch); its
/// negotiated rates and samples are the take's own.
fn finish_take(
    mut analysis: timing::ChannelMeasurement,
    meters: crate::signal::Meters,
    sweep_scale: f64,
    effective_level_dbfs: f64,
    level_clamped: bool,
    capture: Capture,
) -> MeasureResult {
    let (input_sample_rate, output_sample_rate) =
        (capture.input_sample_rate, capture.output_sample_rate);
    if sweep_scale < 1.0 {
        // Deconvolved against the plain sweep: undo the clip-safety scale so the IR is
        // the speaker heard through exactly the correction.
        for v in analysis
            .ir
            .samples
            .iter_mut()
            .chain(&mut analysis.full.data)
        {
            *v /= sweep_scale;
        }
    }
    let arrival = arrival_s(
        &analysis.ir.samples,
        analysis.ir.fs,
        analysis.ir.t0,
        DEFAULT_THRESHOLD_DB,
    );
    let snr_db = snr_estimate_db(&analysis.ir.samples);
    MeasureResult {
        ir: analysis.ir,
        full: analysis.full,
        arrival_s: arrival,
        latency_s: analysis.latency_s,
        drift_ppm: analysis.drift_ppm,
        drift_corrected: analysis.drift_corrected,
        snr_db,
        peak_dbfs: meters.peak_dbfs,
        clipping: meters.clipping,
        input_sample_rate,
        output_sample_rate,
        effective_level_dbfs,
        level_clamped,
        capture,
    }
}

/// `plan` shifted `by` samples into a longer stream (each sweep of a batch has
/// the single-take shape, at its own offset).
fn shift_plan(p: &StimulusPlan, by: usize) -> StimulusPlan {
    StimulusPlan {
        n_channels: p.n_channels,
        ref_channel: p.ref_channel,
        channel: p.channel,
        ref_pos: p.ref_pos + by,
        sweep_pos: p.sweep_pos + by,
        end_ref_pos: p.end_ref_pos + by,
        len: p.len + by,
        ref_len: p.ref_len,
        sweep_len: p.sweep_len,
    }
}

/// One batched play-and-record of `n` sweeps of the same target, ready to be
/// analysed per sweep by [`analyze_batch`]. The stimulus is the single-take
/// shape chained end to end:
///
/// ```text
/// [lead][REF][gap][sweep][decay][REF][gap][sweep][decay]…[REF][post]
/// ```
///
/// so the reference after sweep `k` is the reference before sweep `k+1`: every
/// sweep keeps its own reference pair (drift estimation needs exactly the
/// same spacing as a single take), and one stream open — with its device
/// setup, route check and dropout watch — covers them all. Between sweeps the
/// room hears only what the analysis needs: the decay tail the IR window
/// uses, then the shared chirp and the gap that lets its ringing die out
/// before the next sweep.
#[derive(Clone, Debug)]
pub struct BatchCapture {
    /// The whole run's capture: pre-roll, every sweep, tail.
    pub cap: Capture,
    /// Each sweep's slice has this plan's shape, starting at
    /// `cap.playback_start + k * per.ref_spacing()` for sweep `k`.
    pub per: StimulusPlan,
    /// Capture tail the request asked for beyond the last sweep (samples).
    pub tail_samples: usize,
    pub sweep: Sweep,
    pub reference: Vec<f64>,
    /// Clip-safety scale per sweep (Refine; 1.0 for plain sweeps).
    pub sweep_scales: Vec<f64>,
}

/// Play `n` sweeps of one target in a single play-and-record (see
/// [`BatchCapture`]). Same request rules and safety processing as
/// [`measure_take`].
pub fn play_takes(
    backend: &dyn Backend,
    req: MeasureRequest,
    also_output_channels: &[usize],
    n: usize,
    progress: Option<CaptureProgress>,
) -> Result<BatchCapture, MeasureError> {
    if n == 0 {
        return Err(MeasureError::Audio(AudioError::Backend(
            "no sweeps requested".into(),
        )));
    }
    if req.ref_channel != req.output_channel {
        return Err(MeasureError::UnsupportedRefChannel {
            ref_channel: req.ref_channel,
            output_channel: req.output_channel,
        });
    }

    // SPEC §11: enforce the hard output ceiling on both sweep and timing refs.
    let effective_level_dbfs = req.playback_level()?;
    let amp = dbfs_to_linear(effective_level_dbfs);
    let fs = f64::from(req.sample_rate);

    let sweep = Sweep::new(req.preset.params(fs, amp));
    let mut ref_params = RefParams::default_at(fs);
    ref_params.amplitude = amp;
    let reference = ref_params.signal();

    let per = StimulusPlan::new(1, 0, 0, &sweep, &ref_params, req.tail_s);
    let spacing = per.ref_spacing();
    let total = per.len + (n - 1) * spacing;
    let mut stimulus = vec![0.0f64; total];
    for k in 0..=n {
        let at = per.ref_pos + k * spacing;
        for (i, &v) in reference.iter().enumerate() {
            stimulus[at + i] += v;
        }
    }
    let mut sweep_scales = Vec::with_capacity(n);
    for k in 0..n {
        let at = per.sweep_pos + k * spacing;
        for (i, &v) in sweep.signal.iter().enumerate() {
            stimulus[at + i] += v;
        }
        // Refine: each sweep through the correction, never louder than the
        // plain sweep (same rule as a single take; the shared chirps and the
        // next sweep are outside the filtered segment).
        sweep_scales.push(match &req.sweep_filter {
            Some(f) => filter_sweep(&mut stimulus, &shift_plan(&per, k * spacing), f, fs, amp),
            None => 1.0,
        });
    }

    let mut play_req = PlayRecordRequest::new(stimulus, req.sample_rate);
    play_req.output_channel = req.output_channel;
    play_req.input_channel = req.input_channel;
    play_req.ceiling_dbfs = req.ceiling_dbfs;
    play_req.allow_rate_mismatch = req.allow_rate_mismatch;
    play_req.needs_full_mic_volume = req.needs_full_mic_volume;
    play_req.stop = req.stop.clone();
    play_req.also_output_channels = also_output_channels.to_vec();
    play_req.progress = progress;
    play_req.tail_samples = capture_tail_samples(&req, play_req.stimulus.len());
    let tail_samples = play_req.tail_samples;

    let cap = backend.play_record(&req.output_device, &req.input_device, play_req)?;
    if cap.stopped {
        return Err(MeasureError::Stopped);
    }
    Ok(BatchCapture {
        tail_samples,
        cap,
        per,
        sweep,
        reference,
        sweep_scales,
    })
}

/// Analyse every sweep of a [`BatchCapture`], one result each, in playback
/// order. The sweeps are analysed side by side (nothing is playing by then, so
/// this only shortens the silence before the next speaker). A sweep that cannot
/// be analysed is an error in its own place and leaves the others intact.
///
/// The sweeps share one stream, so one latency: a sweep whose start reference is not
/// found over the whole latency window (a loud noise in that window can outshine it) is
/// searched again where the nearest found sweep put its reference, so the noise spoils
/// only that sweep (and the verdicts re-take it) instead of the measurement.
pub fn analyze_batch(
    b: &BatchCapture,
    req: &MeasureRequest,
) -> Vec<Result<MeasureResult, MeasureError>> {
    let mut out: Vec<Result<(MeasureResult, f64, f64), MeasureError>> = std::thread::scope(|s| {
        let jobs: Vec<_> = (0..b.sweep_scales.len())
            .map(|k| s.spawn(move || analyze_sweep(b, req, k, None)))
            .collect();
        jobs.into_iter()
            .map(|j| j.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
            .collect()
    });
    let found: Vec<(usize, f64, f64)> = out
        .iter()
        .enumerate()
        .filter_map(|(k, r)| r.as_ref().ok().map(|(_, a0, peak)| (k, *a0, *peak)))
        .collect();
    let per_spacing_drift = (b.per.ref_spacing() as f64 * req.timing.max_drift_ppm * 1e-6).ceil();
    for (k, r) in out.iter_mut().enumerate() {
        // A noise that outshines the start reference late in the window can also put
        // the (wrong) end reference past the capture: CaptureTooShort, same remedy.
        if !matches!(
            r,
            Err(MeasureError::Timing(
                TimingError::RefNotFound | TimingError::CaptureTooShort
            ))
        ) {
            continue;
        }
        if let Some(&(j, a0, peak)) = found.iter().min_by_key(|(j, _, _)| j.abs_diff(k)) {
            let slack = (per_spacing_drift * j.abs_diff(k) as f64) as usize + 16;
            if let Ok(near) = analyze_sweep(b, req, k, Some((a0, slack, peak))) {
                *r = Ok(near);
            }
        }
    }
    out.into_iter().map(|r| r.map(|(m, _, _)| m)).collect()
}

/// Sweep `k` of a batch. Its slice starts where its own stimulus nominally
/// began, so it has the shape of a single take's capture: the same reference
/// search windows, the same drift estimate over the same reference spacing, the
/// same gate before deconvolution. The slice runs one capture tail past its own
/// stimulus, which for earlier sweeps reaches into the next sweep's opening;
/// the gate zeroes that before deconvolution.
///
/// The stored capture is that slice with the pre-roll's length of audio in
/// front, so that reopening a session analyses exactly the same samples. Meters
/// stop at the next sweep's nominal start, so a take's levels are its own.
///
/// With `near = (arrival, slack, peak)` the start reference is searched only there
/// ([`timing::analyze_near`]). Returns the take with its start-reference arrival (in
/// the slice) and matched-filter peak.
fn analyze_sweep(
    b: &BatchCapture,
    req: &MeasureRequest,
    k: usize,
    near: Option<(f64, usize, f64)>,
) -> Result<(MeasureResult, f64, f64), MeasureError> {
    let effective_level_dbfs = req.playback_level()?;
    let level_clamped = effective_level_dbfs < req.level_dbfs;
    let samples = &b.cap.samples;
    let spacing = b.per.ref_spacing();
    let origin = (b.cap.playback_start + k * spacing).min(samples.len());
    let end = (origin + b.per.len + b.tail_samples).min(samples.len());
    let pre = b.cap.playback_start.min(origin);
    let own_start = if k == 0 { 0 } else { origin };
    let own_end = if k + 1 < b.sweep_scales.len() {
        (origin + b.per.sweep_pos + spacing).min(end)
    } else {
        end
    };
    let meters = measure_meters(&samples[own_start..own_end]);
    let slice = &samples[origin..end];
    let analysis = match near {
        None => timing::analyze(slice, &b.per, &b.sweep, &b.reference, &req.timing),
        Some(near) => {
            timing::analyze_near(slice, &b.per, &b.sweep, &b.reference, &req.timing, near)
        }
    }?;
    let (a0, peak) = (analysis.ref_arrivals.0, analysis.ref_peak);
    let capture = Capture {
        samples: samples[origin - pre..end].to_vec(),
        input_sample_rate: b.cap.input_sample_rate,
        output_sample_rate: b.cap.output_sample_rate,
        playback_start: pre,
        stopped: false,
    };
    Ok((
        finish_take(
            analysis,
            meters,
            b.sweep_scales[k],
            effective_level_dbfs,
            level_clamped,
            capture,
        ),
        a0,
        peak,
    ))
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

    /// A sound server can add whole buffers of delay: 0.62–0.66 s was measured on a
    /// laptop. The capture tail must still hold the end timing reference, for a
    /// single take and for every sweep of a batch.
    #[test]
    fn long_latency_is_measured_single_and_batched() {
        for lat in [0.66, 1.5] {
            let be = FakeBackend::with_closure(move |played| {
                let mut sys = SimSystem::flat(48_000.0);
                sys.gain = 0.5;
                sys.latency_s = lat;
                sys.snr_db = Some(60.0);
                sys.run(played, 3 * 48_000)
            });
            let req = MeasureRequest::new("Fake Output", "Fake UMIK-1");
            let one = measure(&be, req.clone()).expect("single take");
            assert!(
                (one.latency_s - lat).abs() < 1.0 / 48_000.0,
                "single take at {lat} s: latency {}",
                one.latency_s
            );
            let batch = play_takes(&be, req.clone(), &[], 3, None).expect("batch");
            for (k, r) in analyze_batch(&batch, &req).into_iter().enumerate() {
                let r = r.unwrap_or_else(|e| panic!("sweep {k} at {lat} s: {e}"));
                assert!(
                    (r.latency_s - lat).abs() < 1.0 / 48_000.0,
                    "sweep {k} at {lat} s: latency {}",
                    r.latency_s
                );
            }
        }
    }

    /// A loud noise 2 s into a batch's second sweep falls inside that sweep's reference
    /// search window and outshines its reference. The sweep is still found (at the
    /// latency its stream siblings share), so the noise spoils one sweep, not the run.
    #[test]
    fn noise_in_a_sweeps_search_window_spoils_only_that_sweep() {
        let be = FakeBackend::with_closure(|played| {
            let mut sys = SimSystem::flat(48_000.0);
            sys.gain = 0.5;
            sys.latency_s = 0.01;
            sys.snr_db = Some(60.0);
            let mut y = sys.run(played, 48_000);
            let mut rng = flatfield_dsp::sim::Rng::new(99);
            let at = 2 * 48_000 + played.len() / 3;
            for v in &mut y[at..at + 9_600] {
                *v += 0.3 * rng.gaussian();
            }
            y
        });
        // With the whole-window tail the noise's false end reference is recorded (and
        // refused: RefNotFound); with a tail fitted to the latency it falls past the
        // capture (CaptureTooShort). Either way the sweep is found near its siblings.
        for tail_latency_s in [None, Some(0.25)] {
            let mut req = MeasureRequest::new("Fake Output", "Fake UMIK-1");
            req.tail_latency_s = tail_latency_s;
            let batch = play_takes(&be, req.clone(), &[], 3, None).expect("batch");
            for (k, r) in analyze_batch(&batch, &req).into_iter().enumerate() {
                let r = r.unwrap_or_else(|e| panic!("sweep {k} ({tail_latency_s:?}): {e}"));
                assert!(
                    (r.latency_s - 0.01).abs() < 1.0 / 48_000.0,
                    "sweep {k}: latency {}",
                    r.latency_s
                );
            }
        }
    }

    #[test]
    fn measure_small_drift_is_also_corrected() {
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
        assert!(res.drift_corrected);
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

    /// Delegates to a gain/delay fake and keeps the peak of every stimulus it is asked
    /// to play.
    struct PeakSpy {
        inner: FakeBackend,
        peaks: std::sync::Mutex<Vec<f64>>,
    }

    impl Backend for PeakSpy {
        fn devices(&self) -> crate::Result<Vec<crate::DeviceInfo>> {
            self.inner.devices()
        }
        fn play_record(
            &self,
            o: &str,
            i: &str,
            req: PlayRecordRequest,
        ) -> crate::Result<crate::Capture> {
            let peak = req.stimulus.iter().fold(0.0f64, |m, v| m.max(v.abs()));
            self.peaks.lock().unwrap().push(peak);
            self.inner.play_record(o, i, req)
        }
        fn record(&self, i: &str, req: crate::RecordRequest) -> crate::Result<crate::Capture> {
            self.inner.record(i, req)
        }
    }

    fn spy() -> PeakSpy {
        PeakSpy {
            inner: FakeBackend::delay_gain(240, 0.5),
            peaks: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Strong boosts and cuts with the §7.2 preamp, and the same boosts with no preamp
    /// at all: the corrected sweep never plays louder than the plain one.
    #[test]
    fn corrected_sweep_never_peaks_above_the_plain_sweep() {
        let boosts = vec![
            FilterSpec::Peaking {
                f0: 120.0,
                q: 4.0,
                gain_db: 6.0,
            },
            FilterSpec::Peaking {
                f0: 3_000.0,
                q: 8.0,
                gain_db: 6.0,
            },
            FilterSpec::LowShelf {
                f0: 200.0,
                q: 0.7,
                gain_db: 4.0,
            },
            FilterSpec::Peaking {
                f0: 800.0,
                q: 2.0,
                gain_db: -12.0,
            },
        ];
        let be = spy();
        let plain =
            measure(&be, MeasureRequest::new("Fake Output", "Fake UMIK-1")).expect("plain sweep");
        let plain_peak = be.peaks.lock().unwrap()[0];
        for gain_db in [-6.5, 0.0] {
            let mut req = MeasureRequest::new("Fake Output", "Fake UMIK-1");
            req.sweep_filter = Some(SweepFilter {
                filters: boosts.clone(),
                gain_db,
            });
            measure(&be, req).expect("corrected sweep");
            let peak = *be.peaks.lock().unwrap().last().unwrap();
            eprintln!("preamp {gain_db} dB: corrected peak {peak:.6}, plain {plain_peak:.6}");
            assert!(peak <= plain_peak, "{peak} > plain {plain_peak}");
        }
        // The plain request still plays exactly the plain sweep.
        assert!((plain.effective_level_dbfs - DEFAULT_LEVEL_DBFS).abs() < 1e-12);
    }

    /// Through a linear system the corrected measurement is the plain one plus the
    /// correction, even when the clip-safety scale had to act (no preamp).
    #[test]
    fn corrected_sweep_measures_speaker_plus_correction() {
        let filters = vec![
            FilterSpec::Peaking {
                f0: 1_000.0,
                q: 1.5,
                gain_db: 5.0,
            },
            FilterSpec::Peaking {
                f0: 6_000.0,
                q: 3.0,
                gain_db: -6.0,
            },
        ];
        let grid = log_grid(100.0, 15_000.0, 24);
        let at = |res: &MeasureResult| response(&res.ir.samples, res.ir.fs, res.ir.t0, &grid);
        let be = spy();
        let plain = at(&measure(&be, MeasureRequest::new("Fake Output", "Fake UMIK-1")).unwrap());
        for gain_db in [-5.5, 0.0] {
            let f = SweepFilter {
                filters: filters.clone(),
                gain_db,
            };
            let mut req = MeasureRequest::new("Fake Output", "Fake UMIK-1");
            req.sweep_filter = Some(f.clone());
            let got = at(&measure(&be, req).unwrap());
            let corr = Cascade::from_specs(&f.filters, 48_000.0);
            let worst = grid
                .iter()
                .zip(got.iter().zip(&plain))
                .map(|(&fr, (g, p))| (db(*g) - db(*p) - (db(corr.response(fr)) + gain_db)).abs())
                .fold(0.0f64, f64::max);
            eprintln!("preamp {gain_db} dB: worst {worst:.4} dB");
            assert!(worst < 0.1, "preamp {gain_db}: worst {worst} dB");
        }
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
