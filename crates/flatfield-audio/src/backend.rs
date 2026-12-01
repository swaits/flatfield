//! The [`Backend`] trait: synchronized play/record and record-only,
//! abstracted so tests run against [`crate::FakeBackend`] and never open a
//! real output stream.

use crate::safety::DEFAULT_CEILING_DBFS;
use crate::{DeviceInfo, Result, StopHandle};

/// A synchronized play+record request.
#[derive(Clone, Debug)]
pub struct PlayRecordRequest {
    /// Mono stimulus, f64, at `sample_rate`. Played on `output_channel`;
    /// all other output channels are silent.
    pub stimulus: Vec<f64>,
    /// Zero-based output channel index.
    pub output_channel: usize,
    /// Zero-based input channel to capture (default 0).
    pub input_channel: usize,
    /// Requested sample rate for both devices (Hz).
    pub sample_rate: u32,
    /// Samples of capture-only lead-in before the stimulus starts.
    pub pre_roll_samples: usize,
    /// Extra capture samples after the stimulus ends (decay tail).
    pub tail_samples: usize,
    /// Hard output peak ceiling, dBFS (SPEC §11).
    pub ceiling_dbfs: f64,
    /// If false (default), error when either device's negotiated rate
    /// differs from `sample_rate` (or the two differ from each other).
    pub allow_rate_mismatch: bool,
    /// Panic stop: silences playback within one callback period.
    pub stop: StopHandle,
}

impl PlayRecordRequest {
    pub fn new(stimulus: Vec<f64>, sample_rate: u32) -> Self {
        Self {
            stimulus,
            output_channel: 0,
            input_channel: 0,
            sample_rate,
            pre_roll_samples: (sample_rate / 4) as usize,
            tail_samples: sample_rate as usize,
            ceiling_dbfs: DEFAULT_CEILING_DBFS,
            allow_rate_mismatch: false,
            stop: StopHandle::new(),
        }
    }
}

/// A record-only request (opens no output stream).
#[derive(Clone, Debug)]
pub struct RecordRequest {
    pub input_channel: usize,
    pub sample_rate: u32,
    /// Number of samples to capture.
    pub samples: usize,
    pub allow_rate_mismatch: bool,
    pub stop: StopHandle,
}

impl RecordRequest {
    pub fn seconds(seconds: f64, sample_rate: u32) -> Self {
        Self {
            input_channel: 0,
            sample_rate,
            samples: (seconds * sample_rate as f64) as usize,
            allow_rate_mismatch: false,
            stop: StopHandle::new(),
        }
    }
}

/// A continuous looped-playback request with live capture (level setting).
#[derive(Clone, Debug)]
pub struct LoopStreamRequest {
    /// Mono loop, f64, played seamlessly over and over from sample 0.
    pub loop_samples: Vec<f64>,
    pub output_channel: usize,
    pub input_channel: usize,
    pub sample_rate: u32,
    /// Hard output peak ceiling, dBFS (SPEC §11).
    pub ceiling_dbfs: f64,
    pub allow_rate_mismatch: bool,
    /// Ends the stream (after the safety fade-out).
    pub stop: StopHandle,
}

impl LoopStreamRequest {
    pub fn new(loop_samples: Vec<f64>, sample_rate: u32) -> Self {
        Self {
            loop_samples,
            output_channel: 0,
            input_channel: 0,
            sample_rate,
            ceiling_dbfs: DEFAULT_CEILING_DBFS,
            allow_rate_mismatch: false,
            stop: StopHandle::new(),
        }
    }
}

/// Result of a play/record or record-only run.
#[derive(Clone, Debug)]
pub struct Capture {
    /// Mono capture, f64, including pre-roll and tail.
    pub samples: Vec<f64>,
    /// Actual negotiated input sample rate (Hz).
    pub input_sample_rate: u32,
    /// Actual negotiated output sample rate (Hz); equals the input rate for
    /// record-only runs.
    pub output_sample_rate: u32,
    /// Capture index at which playback of stimulus sample 0 nominally
    /// began. On real hardware the DAC/mic latency adds an unknown offset
    /// on top of this; deconvolution windows must allow pre-arrival
    /// samples (as `flatfield_dsp::deconv::linear_ir` does).
    pub playback_start: usize,
    /// True if the run was ended via the stop handle.
    pub stopped: bool,
}

impl Capture {
    /// Capture trimmed so stimulus sample 0 sits at index 0 (nominal).
    pub fn trimmed_to_playback(&self) -> &[f64] {
        if self.playback_start < self.samples.len() {
            &self.samples[self.playback_start..]
        } else {
            &[]
        }
    }
}

/// Audio backend: real hardware ([`crate::CpalBackend`]) or fake
/// ([`crate::FakeBackend`]).
pub trait Backend: Send + Sync {
    fn devices(&self) -> Result<Vec<DeviceInfo>>;

    /// Play `req.stimulus` on `output_name` while recording from
    /// `input_name`. Capture starts before playback and runs past the
    /// stimulus end + tail.
    fn play_record(
        &self,
        output_name: &str,
        input_name: &str,
        req: PlayRecordRequest,
    ) -> Result<Capture>;

    /// Record only. Must not open any output stream.
    fn record(&self, input_name: &str, req: RecordRequest) -> Result<Capture>;

    /// Play `req.loop_samples` as a gapless loop (through the safety
    /// processor) while capturing. `on_chunk` receives each block of captured
    /// mono samples as it arrives, starting with the first sample captured
    /// when playback starts. Runs until `req.stop` is set and the output has
    /// faded to silence, or an error occurs.
    fn play_loop(
        &self,
        output_name: &str,
        input_name: &str,
        req: LoopStreamRequest,
        on_chunk: &mut dyn FnMut(&[f64]),
    ) -> Result<()> {
        let _ = (output_name, input_name, req, on_chunk);
        Err(crate::AudioError::Backend(
            "this backend cannot play a continuous loop".into(),
        ))
    }
}

/// Shared negotiated-rate check used by both backends.
pub(crate) fn check_rates(requested: u32, input: u32, output: u32, allow: bool) -> Result<()> {
    if !allow && (input != requested || output != requested) {
        return Err(crate::AudioError::SampleRateMismatch {
            requested,
            input,
            output,
        });
    }
    Ok(())
}
