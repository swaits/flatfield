//! Flatfield audio I/O (SPEC §5.4): cpal device enumeration, synchronized
//! play/record with lock-free ring buffers, output safety (SPEC §11), and the
//! level-step helpers (SPEC §4 step 4).
//!
//! Threading (SPEC §9): audio callbacks run on cpal's own threads and never
//! allocate or lock — they only move `f32` samples through preallocated
//! SPSC ring buffers ([`rtrb`]) and read atomics. A controller thread (the
//! caller of [`Backend::play_record`] / [`Backend::record`]) feeds the
//! playback ring and drains the capture ring into a preallocated `Vec<f64>`.
//! Capture starts before playback and runs past the stimulus end plus a
//! configurable tail.
//!
//! Everything above the device boundary is `f64`; `f32` only at the device.

#[cfg(target_os = "linux")]
mod alsa_stream;
pub mod backend;
pub mod cpal_backend;
pub mod device;
pub mod fake;
pub mod level;
#[cfg(any(target_os = "macos", test))]
mod mac_rate;
pub mod measure;
pub mod pipewire;
pub mod safety;
pub mod signal;
pub mod spot;

pub use backend::{
    Backend, Capture, CaptureProgress, Exclusive, LoopStreamRequest, PlayRecordRequest,
    RecordRequest,
};
pub use cpal_backend::CpalBackend;
pub use device::{DeviceInfo, StreamConfigDesc, enumerate_devices, is_measurement_mic};
pub use fake::FakeBackend;
pub use level::{
    Instruction, LEVEL_DIGITAL_DBFS, LevelAssessment, LevelOutcome, LevelRequest, LevelTargets,
    LevelUpdate, NOMINAL_SENSITIVITY_DBFS, run_level,
};
pub use measure::{
    DEFAULT_LEVEL_DBFS, DEFAULT_PLAN_TAIL_S, MeasureError, MeasureRequest, MeasureResult,
    SweepFilter, SweepPreset, VolumeChange, measure, measure_take, snr_estimate_db,
};
pub use safety::{DEFAULT_CEILING_DBFS, SafetyProcessor, StopHandle};
pub use signal::{
    LevelRamp, Meters, NoiseFloor, PinkNoise, RampDecision, measure_meters, noise_floor,
    spl_from_dbfs,
};

/// Crate name, used as a trivial smoke value.
pub const NAME: &str = "flatfield-audio";

/// Watch for USB changes without opening streams or probing formats on every poll.
#[cfg(not(target_os = "linux"))]
pub fn endpoint_names() -> Option<Vec<String>> {
    use cpal::traits::{DeviceTrait, HostTrait};
    let mut names: Vec<_> = cpal::default_host()
        .devices()
        .ok()?
        .filter_map(|device| device.name().ok())
        .collect();
    names.sort_unstable();
    Some(names)
}

/// Errors from audio device access and measurement runs.
#[derive(Clone, Debug, PartialEq)]
pub enum AudioError {
    /// No device with this name (exact or unique substring) was found.
    DeviceNotFound(String),
    /// The name substring matched more than one device.
    AmbiguousDevice(String),
    /// Actual negotiated sample rate(s) differ from the requested rate and
    /// the caller did not allow a mismatch.
    SampleRateMismatch {
        requested: u32,
        input: u32,
        output: u32,
    },
    /// Requested output channel index is not available on the device.
    ChannelOutOfRange { channel: usize, channels: usize },
    /// The underlying host/stream reported an error.
    Backend(String),
    /// Our sound does not go straight to the chosen hardware (e.g. it runs
    /// through EasyEffects), or that could not be checked. Holds the plain
    /// message for the person; nothing was measured.
    NotDirect(String),
}

impl std::fmt::Display for AudioError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DeviceNotFound(n) => write!(f, "audio device not found: {n}"),
            Self::AmbiguousDevice(n) => write!(f, "device name matches several devices: {n}"),
            Self::SampleRateMismatch {
                requested,
                input,
                output,
            } => write!(
                f,
                "sample rate mismatch: requested {requested} Hz, negotiated input {input} Hz / output {output} Hz"
            ),
            Self::ChannelOutOfRange { channel, channels } => {
                write!(f, "channel {channel} out of range (device has {channels})")
            }
            Self::Backend(m) => write!(f, "audio backend error: {m}"),
            Self::NotDirect(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for AudioError {}

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, AudioError>;

/// Convert dBFS to a linear amplitude (1.0 = full scale).
pub fn dbfs_to_linear(dbfs: f64) -> f64 {
    10f64.powf(dbfs / 20.0)
}

/// Convert a linear amplitude to dBFS. Zero maps to -120 dBFS (finite floor
/// for display purposes).
pub fn linear_to_dbfs(x: f64) -> f64 {
    if x <= 0.0 { -120.0 } else { 20.0 * x.log10() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_set() {
        assert_eq!(NAME, "flatfield-audio");
    }

    #[test]
    fn db_conversions() {
        assert!((dbfs_to_linear(-6.0206) - 0.5).abs() < 1e-3);
        assert!((linear_to_dbfs(1.0)).abs() < 1e-12);
        assert_eq!(linear_to_dbfs(0.0), -120.0);
    }
}
