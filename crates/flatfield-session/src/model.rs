//! Plain data model for a Flatfield measurement session (SPEC §5.5).
//!
//! Derived curves, impulse responses, spatial averages, and designed filters are
//! never stored as the source of truth: a session keeps raw microphone captures,
//! stimulus parameters (which regenerate the played signal bit-exactly), a copy
//! of the microphone calibration files, user decisions, export records, and
//! verification history.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use flatfield_cal::{Calibration, Orientation, StoredCal, orientation_hint};
use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::sweep::SweepParams;
use flatfield_dsp::timing::{GAP_S, LEAD_S, POST_S, RefParams};
use serde::{Deserialize, Serialize};

/// Current `.flatfield` manifest schema version understood by this build.
///
/// 2: a capture may carry `played_through` (a sweep played through a correction, which
/// must be divided out before use); a build that reads only version 1 would ignore it
/// and give wrong curves, so it refuses version 2. Version 1 files still open.
pub const CURRENT_SCHEMA_VERSION: u32 = 2;

/// Crate version recorded into newly created session manifests.
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Errors returned when saving, opening, recovering, or listing sessions.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// Session file was written by a newer Flatfield version than this build supports.
    #[error(
        "This session was saved by a newer version of Flatfield (format v{found}; this copy supports up to v{supported}). Update Flatfield to open it."
    )]
    UnsupportedSchemaVersion {
        found: u32,
        supported: u32,
        app_version: Option<String>,
    },

    /// Schema version 0 is never valid.
    #[error("This session file has an invalid format version (v{found}).")]
    InvalidSchemaVersion { found: u32 },

    /// Underlying filesystem I/O failure.
    #[error("Couldn't read or write the session file: {0}")]
    Io(#[from] std::io::Error),

    /// Zip container failure.
    #[error("This session file isn't a valid .flatfield archive: {0}")]
    Zip(#[from] zip::result::ZipError),

    /// JSON parse or serialization failure.
    #[error("This session file contains unreadable metadata: {0}")]
    Json(#[from] serde_json::Error),

    /// FLAC encoding, decoding, or integrity failure.
    #[error("Audio recording data in the session is damaged or unreadable: {0}")]
    Flac(String),

    /// Structural validation error (missing required entry, unsafe path, sample mismatch).
    #[error("{0}")]
    Corrupt(String),
}

impl SessionError {
    /// Plain-English message suitable for showing directly to the user in the UI.
    #[must_use]
    pub fn plain_message(&self) -> String {
        self.to_string()
    }
}

/// Tuning scenario chosen on the first wizard screen (SPEC §3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScenarioKind {
    #[default]
    Laptop,
    Stereo,
    Desktop,
    DesktopWorkstation,
    StereoRoom,
    HomeTheater,
    Car,
    Van,
}

impl ScenarioKind {
    /// Human-readable title shown on the Home screen and in summaries.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Laptop => "Laptop",
            Self::Stereo => "Stereo",
            Self::Desktop => "Desktop speakers",
            Self::DesktopWorkstation => "Desktop workstation",
            Self::StereoRoom => "Stereo room",
            Self::HomeTheater => "Home theater",
            Self::Car => "Car",
            Self::Van => "Van",
        }
    }
}

/// What setup does about a subwoofer for a [`ScenarioKind`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubwooferQuestion {
    /// "Is there a subwoofer?" is asked (stereo, legacy desk, stereo room, car, van).
    Ask,
    /// A subwoofer is assumed and stated, not asked (home theater).
    Assumed,
    /// Nothing to ask (laptop).
    Skip,
}

impl ScenarioKind {
    /// What setup does about a subwoofer for this kind.
    #[must_use]
    pub const fn subwoofer_question(self) -> SubwooferQuestion {
        match self {
            Self::Laptop => SubwooferQuestion::Skip,
            Self::HomeTheater => SubwooferQuestion::Assumed,
            Self::Stereo
            | Self::Desktop
            | Self::DesktopWorkstation
            | Self::StereoRoom
            | Self::Car
            | Self::Van => SubwooferQuestion::Ask,
        }
    }

    /// Whether the system has a subwoofer, given the stored `answer`. An unanswered
    /// question (an older session file) counts as no subwoofer.
    #[must_use]
    pub fn has_subwoofer(self, answer: Option<bool>) -> bool {
        match self.subwoofer_question() {
            SubwooferQuestion::Skip => false,
            SubwooferQuestion::Assumed => true,
            SubwooferQuestion::Ask => answer == Some(true),
        }
    }
}

/// One speaker output channel in the session's channel layout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelSpec {
    /// Zero-based output channel index on the playback device.
    pub index: usize,
    /// Stable short identifier (e.g. `"left"`, `"right"`, `"fl"`, `"sub1"`).
    pub id: String,
    /// Plain label shown to the user (e.g. `"Left"`, `"Right"`, `"Front Left"`).
    pub label: String,
}

/// Channel layout of the system being measured.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelLayout {
    /// Plain layout name (e.g. `"Stereo"`, `"5.1"`, `"7.1.4"`).
    pub name: String,
    /// Ordered channels measured individually.
    pub channels: Vec<ChannelSpec>,
}

impl ChannelLayout {
    /// Standard two-channel Left / Right layout used by Laptop, Desktop, and Stereo room.
    #[must_use]
    pub fn stereo() -> Self {
        Self {
            name: "Stereo".to_string(),
            channels: vec![
                ChannelSpec {
                    index: 0,
                    id: "left".to_string(),
                    label: "Left".to_string(),
                },
                ChannelSpec {
                    index: 1,
                    id: "right".to_string(),
                    label: "Right".to_string(),
                },
            ],
        }
    }
}

/// Audio device metadata recorded in `manifest.json` (SPEC §5.4, §5.5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRecord {
    /// Friendly name shown to the user (e.g. `"Built-in speakers"`,
    /// `"UMIK-2 measurement microphone"`). Optional in support exports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plain_name: Option<String>,
    /// Backend-specific device identifier (e.g. `"pipewire:NODE=..."`).
    /// Stripped when device names are omitted in support exports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub technical_id: Option<String>,
    /// Actual sample rate negotiated with the OS/hardware, in Hz.
    pub actual_sample_rate_hz: u32,
    /// Negotiated or available channel count, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u16>,
}

/// Playback and capture devices used during the session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDevices {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<DeviceRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<DeviceRecord>,
    /// Optional machine/laptop model identifier (e.g. Linux DMI product name, SPEC §3.1).
    /// Stripped alongside device names when exporting for support with device names off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_model_id: Option<String>,
}

/// Level-step setting noted so the user can return to the same volume for Verify (SPEC §4 step 4).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LevelRecord {
    /// Fixed digital peak level played during Level and Measure, dBFS.
    pub digital_dbfs: f64,
    /// Target listening level for the scenario, dB SPL.
    pub target_spl: f64,
    /// Final measured sine-equivalent reading when leaving Level, dB SPL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_spl: Option<f64>,
    /// Octave band centers analysed during Level, Hz.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub band_centers_hz: Vec<f64>,
    /// Steady room noise floor per band, dB SPL (summary numbers only, never audio).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub noise_floor_spl: Vec<f64>,
}

/// One listening spot in the scenario's measurement plan (SPEC §3, §4 step 5).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpotSpec {
    /// 1-based spot number (`1` -> `spot01`, matching `"Spot 1 of 8"`).
    pub index: usize,
    /// Plain description shown to the user (e.g. `"mic at your left ear, 10 cm back"`).
    pub label: String,
    /// Optional seat group name for multi-seat rooms/cars (e.g. `"Main seat"`, `"Driver"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<String>,
    /// Relative optimizer weight for this spot (default `1.0`).
    #[serde(default = "default_weight")]
    pub weight: f64,
    /// Optional relative offset `(out_cm, forward_cm, up_cm)` for diagrams and reflection geometry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_cm: Option<[f32; 3]>,
}

const fn default_weight() -> f64 {
    1.0
}

/// Orientation of a microphone calibration file (SPEC §4 step 2, §5.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationOrientation {
    #[serde(rename = "0deg")]
    #[default]
    ZeroDeg,
    #[serde(rename = "90deg")]
    NinetyDeg,
    Unknown,
}

impl From<Orientation> for CalibrationOrientation {
    fn from(o: Orientation) -> Self {
        match o {
            Orientation::ZeroDeg => Self::ZeroDeg,
            Orientation::NinetyDeg => Self::NinetyDeg,
            Orientation::Unknown => Self::Unknown,
        }
    }
}

/// Manifest metadata about the embedded calibration files in `calibration/`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationManifest {
    /// Microphone model name (e.g. `"UMIK-2"`).
    pub mic_model: String,
    /// Calibration serial (`SERNO:` from header), when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    /// Which orientation applies to this session's scenario (`0deg` nearfield, `90deg` room/HT).
    pub active_orientation: CalibrationOrientation,
    /// Original user-supplied file name for the 0° file (`calibration/cal-0deg.txt`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zero_deg_original_name: Option<String>,
    /// Original user-supplied file name for the 90° file (`calibration/cal-90deg.txt`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ninety_deg_original_name: Option<String>,
    /// Work folder only: the 0° file under `calibration/`, written under a new
    /// name each time so it changes together with this manifest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zero_deg_file: Option<String>,
    /// Work folder only: the 90° file under `calibration/`, as `zero_deg_file`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ninety_deg_file: Option<String>,
}

/// One raw calibration text file copied byte-for-byte into `calibration/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalibrationFile {
    /// Original file name as loaded by the user (e.g. `"8199999.txt"`).
    pub original_name: String,
    /// Unmodified file contents (UTF-8, BOM and CRLF preserved).
    pub raw_text: String,
}

/// Embedded copies of the microphone's 0° and/or 90° calibration files (`calibration/`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalibrationCopy {
    pub mic_model: String,
    pub serial: Option<String>,
    pub active_orientation: CalibrationOrientation,
    /// Stored as `calibration/cal-0deg.txt`.
    pub zero_deg: Option<CalibrationFile>,
    /// Stored as `calibration/cal-90deg.txt`.
    pub ninety_deg: Option<CalibrationFile>,
}

impl CalibrationCopy {
    /// Build a session calibration copy from a [`StoredCal`] entry in `flatfield-cal`.
    pub fn from_stored(stored: &StoredCal, active_ninety: bool) -> std::io::Result<Self> {
        let zero_deg = match &stored.zero_deg {
            Some(p) => Some(CalibrationFile {
                original_name: file_name_str(p, "cal-0deg.txt"),
                raw_text: std::fs::read_to_string(p)?,
            }),
            None => None,
        };
        let ninety_deg = match &stored.ninety_deg {
            Some(p) => Some(CalibrationFile {
                original_name: file_name_str(p, "cal-90deg.txt"),
                raw_text: std::fs::read_to_string(p)?,
            }),
            None => None,
        };
        Ok(Self {
            mic_model: stored.model.clone(),
            serial: Some(stored.serial.clone()),
            active_orientation: if active_ninety {
                CalibrationOrientation::NinetyDeg
            } else {
                CalibrationOrientation::ZeroDeg
            },
            zero_deg,
            ninety_deg,
        })
    }

    /// Build a session calibration copy from a single loaded calibration file.
    #[must_use]
    pub fn from_single(
        mic_model: impl Into<String>,
        file_name: impl Into<String>,
        cal: &Calibration,
        active_ninety: bool,
    ) -> Self {
        let file_name = file_name.into();
        let hint = orientation_hint(&file_name);
        let cf = CalibrationFile {
            original_name: file_name,
            raw_text: cal.raw_text.clone(),
        };
        let (zero_deg, ninety_deg) = match hint {
            Orientation::NinetyDeg => (None, Some(cf)),
            Orientation::ZeroDeg | Orientation::Unknown => (Some(cf), None),
        };
        Self {
            mic_model: mic_model.into(),
            serial: cal.serial.clone(),
            active_orientation: if active_ninety {
                CalibrationOrientation::NinetyDeg
            } else {
                CalibrationOrientation::ZeroDeg
            },
            zero_deg,
            ninety_deg,
        }
    }

    /// Parse the active calibration file (falling back to the other orientation if only one was loaded).
    pub fn active_calibration(&self) -> Result<Option<Calibration>, flatfield_cal::CalError> {
        let chosen = match self.active_orientation {
            CalibrationOrientation::NinetyDeg => {
                self.ninety_deg.as_ref().or(self.zero_deg.as_ref())
            }
            CalibrationOrientation::ZeroDeg | CalibrationOrientation::Unknown => {
                self.zero_deg.as_ref().or(self.ninety_deg.as_ref())
            }
        };
        chosen.map(|f| Calibration::parse(&f.raw_text)).transpose()
    }

    pub(crate) fn to_manifest(&self) -> CalibrationManifest {
        CalibrationManifest {
            mic_model: self.mic_model.clone(),
            serial: self.serial.clone(),
            active_orientation: self.active_orientation,
            zero_deg_original_name: self.zero_deg.as_ref().map(|f| f.original_name.clone()),
            ninety_deg_original_name: self.ninety_deg.as_ref().map(|f| f.original_name.clone()),
            zero_deg_file: None,
            ninety_deg_file: None,
        }
    }
}

fn file_name_str(p: &Path, fallback: &str) -> String {
    p.file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(fallback)
        .to_string()
}

/// Serializable exponential sine sweep parameters (`flatfield_dsp::sweep::SweepParams`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SweepSpec {
    pub f1_hz: f64,
    pub f2_hz: f64,
    pub len_samples: usize,
    pub sample_rate_hz: f64,
    pub fade_in_samples: usize,
    pub fade_out_samples: usize,
    pub amplitude: f64,
    /// Corner below which the sweep played quieter, Hz; 0 (and absent in files saved
    /// before it) = no taper.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub taper_hz: f64,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(x: &f64) -> bool {
    *x == 0.0
}

impl From<SweepParams> for SweepSpec {
    fn from(p: SweepParams) -> Self {
        Self {
            f1_hz: p.f1,
            f2_hz: p.f2,
            len_samples: p.len,
            sample_rate_hz: p.fs,
            fade_in_samples: p.fade_in,
            fade_out_samples: p.fade_out,
            amplitude: p.amplitude,
            taper_hz: p.taper_hz,
        }
    }
}

impl From<SweepSpec> for SweepParams {
    fn from(s: SweepSpec) -> Self {
        Self {
            f1: s.f1_hz,
            f2: s.f2_hz,
            len: s.len_samples,
            fs: s.sample_rate_hz,
            fade_in: s.fade_in_samples,
            fade_out: s.fade_out_samples,
            amplitude: s.amplitude,
            taper_hz: s.taper_hz,
        }
    }
}

/// Serializable acoustic timing-reference chirp parameters (`flatfield_dsp::timing::RefParams`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct RefSpec {
    pub f_lo_hz: f64,
    pub f_hi_hz: f64,
    pub len_samples: usize,
    pub sample_rate_hz: f64,
    pub amplitude: f64,
}

impl From<RefParams> for RefSpec {
    fn from(r: RefParams) -> Self {
        Self {
            f_lo_hz: r.f_lo,
            f_hi_hz: r.f_hi,
            len_samples: r.len,
            sample_rate_hz: r.fs,
            amplitude: r.amplitude,
        }
    }
}

impl From<RefSpec> for RefParams {
    fn from(s: RefSpec) -> Self {
        Self {
            f_lo: s.f_lo_hz,
            f_hi: s.f_hi_hz,
            len: s.len_samples,
            fs: s.sample_rate_hz,
            amplitude: s.amplitude,
        }
    }
}

/// Exact stimulus layout parameters (`[lead][ref][gap][sweep][tail][ref][post]`).
///
/// Stored instead of stimulus audio because [`flatfield_dsp::sweep::Sweep`] and
/// [`flatfield_dsp::timing::StimulusPlan`] regenerate bit-exactly from these values.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct StimulusParams {
    pub sweep: SweepSpec,
    pub timing_ref: RefSpec,
    pub lead_s: f64,
    pub gap_s: f64,
    pub tail_s: f64,
    pub post_s: f64,
    pub effective_level_dbfs: f64,
    pub ceiling_dbfs: f64,
}

impl StimulusParams {
    /// Standard stimulus layout for `sweep` and `timing_ref` with decay tail `tail_s` seconds.
    #[must_use]
    pub fn standard(
        sweep: SweepParams,
        timing_ref: RefParams,
        tail_s: f64,
        effective_level_dbfs: f64,
        ceiling_dbfs: f64,
    ) -> Self {
        Self {
            sweep: sweep.into(),
            timing_ref: timing_ref.into(),
            lead_s: LEAD_S,
            gap_s: GAP_S,
            tail_s,
            post_s: POST_S,
            effective_level_dbfs,
            ceiling_dbfs,
        }
    }
}

/// Timing, clock-drift, and signal-quality observations noted when a sweep was recorded.
///
/// Informational: on reopen, impulse responses and curves are always recomputed from
/// the raw capture and [`StimulusParams`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TimingObservation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_arrivals_samples: Option<(f64, f64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift_ppm: Option<f64>,
    #[serde(default)]
    pub drift_corrected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arrival_s: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snr_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peak_dbfs: Option<f64>,
    #[serde(default)]
    pub clipping: bool,
}

/// What kind of recording a capture file holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureKind {
    /// Single-speaker sweep (`spot03-left-take2.flac`).
    ChannelSweep,
    /// All-channels-together sweep (`spot03-together-take1.flac`).
    TogetherSweep,
    /// Ambient room silence recording (`noise-floor-take1.flac`), excluded by Share for support.
    NoiseFloor,
    /// Pre-filtered empirical refinement sweep (SPEC §4 step 6b).
    RefineSweep,
}

/// Metadata for one `.flac` recording inside `captures/` (or `verify/`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaptureEntry {
    /// File name inside its folder (e.g. `"spot03-left-take2.flac"`).
    pub file: String,
    pub kind: CaptureKind,
    /// 1-based spot index (`None` for a session-wide noise-floor capture).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spot_index: Option<usize>,
    /// Plain target name (`"Left"`, `"Right"`, `"All together"`, `"Noise floor"`).
    pub target_label: String,
    /// Zero-based output channel indices driven simultaneously (`[]` for `NoiseFloor`).
    #[serde(default)]
    pub channels_played: Vec<usize>,
    /// Zero-based output channel that played the timing reference (`None` for `NoiseFloor`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_channel: Option<usize>,
    /// Zero-based input channel recorded from the microphone.
    #[serde(default)]
    pub input_channel: usize,
    /// 1-based take number for this `(spot, target)`.
    pub take: usize,
    /// Actual negotiated input sample rate, Hz.
    pub input_sample_rate_hz: u32,
    /// Actual negotiated output sample rate, Hz (equals input rate for record-only captures).
    pub output_sample_rate_hz: u32,
    /// Nominal sample index where stimulus playback started (`Capture::playback_start`).
    #[serde(default)]
    pub playback_start_sample: usize,
    /// Stimulus parameters (`None` for `NoiseFloor`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stimulus: Option<StimulusParams>,
    /// Timing/drift/SNR observations at capture time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<TimingObservation>,
    /// True if live QA rejected this sweep (e.g. cough, door slam, sound-server dropout).
    #[serde(default)]
    pub spoiled: bool,
    /// Plain-English reason why the sweep was marked spoiled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spoiled_reason: Option<String>,
    /// ISO-8601 UTC timestamp when this capture was saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<String>,
    /// The correction the sweep was played through (`None`: the plain sweep), so
    /// reopening divides out exactly what was played (SPEC §4 step 5, §5.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub played_through: Option<PlayedCorrection>,
    /// On a speaker's last sweep at a spot: what the Measure loop's model added to the
    /// speaker's estimate there, dB per 1/3-octave band 20 Hz-20 kHz (`None`: nothing),
    /// so reopening solves from the curve the loop converged on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_adjust_db: Option<Vec<f64>>,
    /// A close-mic bass sweep (the mic about 2 cm in front of one speaker, no spot): its
    /// bass is joined onto every spot's ear-position reading of that speaker.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub close_mic: bool,
}

/// A correction a sweep was played through: filters in signal order, then a gain.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlayedCorrection {
    pub filters: Vec<PlayedFilter>,
    /// Gain after the filters, dB: preamp, channel trim and any clip-safety scale.
    pub gain_db: f64,
}

/// One filter of a [`PlayedCorrection`], as stored.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PlayedFilter {
    Peaking { f0: f64, q: f64, gain_db: f64 },
    LowShelf { f0: f64, q: f64, gain_db: f64 },
    HighShelf { f0: f64, q: f64, gain_db: f64 },
    Lowpass { f0: f64, q: f64 },
    Highpass { f0: f64, q: f64 },
    Allpass { f0: f64, q: f64 },
    Bandpass { f0: f64, q: f64 },
    Notch { f0: f64, q: f64 },
}

impl From<FilterSpec> for PlayedFilter {
    fn from(s: FilterSpec) -> Self {
        match s {
            FilterSpec::Peaking { f0, q, gain_db } => Self::Peaking { f0, q, gain_db },
            FilterSpec::LowShelf { f0, q, gain_db } => Self::LowShelf { f0, q, gain_db },
            FilterSpec::HighShelf { f0, q, gain_db } => Self::HighShelf { f0, q, gain_db },
            FilterSpec::Lowpass { f0, q } => Self::Lowpass { f0, q },
            FilterSpec::Highpass { f0, q } => Self::Highpass { f0, q },
            FilterSpec::Allpass { f0, q } => Self::Allpass { f0, q },
            FilterSpec::Bandpass { f0, q } => Self::Bandpass { f0, q },
            FilterSpec::Notch { f0, q } => Self::Notch { f0, q },
        }
    }
}

impl From<PlayedFilter> for FilterSpec {
    fn from(s: PlayedFilter) -> Self {
        match s {
            PlayedFilter::Peaking { f0, q, gain_db } => Self::Peaking { f0, q, gain_db },
            PlayedFilter::LowShelf { f0, q, gain_db } => Self::LowShelf { f0, q, gain_db },
            PlayedFilter::HighShelf { f0, q, gain_db } => Self::HighShelf { f0, q, gain_db },
            PlayedFilter::Lowpass { f0, q } => Self::Lowpass { f0, q },
            PlayedFilter::Highpass { f0, q } => Self::Highpass { f0, q },
            PlayedFilter::Allpass { f0, q } => Self::Allpass { f0, q },
            PlayedFilter::Bandpass { f0, q } => Self::Bandpass { f0, q },
            PlayedFilter::Notch { f0, q } => Self::Notch { f0, q },
        }
    }
}

impl CaptureEntry {
    /// Build a channel or together sweep capture entry with a readable file name.
    #[must_use]
    pub fn sweep(
        spot_index: usize,
        target_label: impl Into<String>,
        channels_played: Vec<usize>,
        take: usize,
        sample_rate_hz: u32,
        stimulus: StimulusParams,
    ) -> Self {
        let target_label = target_label.into();
        let kind = if channels_played.len() > 1 {
            CaptureKind::TogetherSweep
        } else {
            CaptureKind::ChannelSweep
        };
        let file = capture_filename(kind, Some(spot_index), &target_label, take);
        let ref_channel = channels_played.first().copied();
        Self {
            file,
            kind,
            spot_index: Some(spot_index),
            target_label,
            channels_played,
            ref_channel,
            input_channel: 0,
            take,
            input_sample_rate_hz: sample_rate_hz,
            output_sample_rate_hz: sample_rate_hz,
            playback_start_sample: 0,
            stimulus: Some(stimulus),
            timing: None,
            spoiled: false,
            spoiled_reason: None,
            recorded_at: Some(now_utc_iso8601()),
            played_through: None,
            model_adjust_db: None,
            close_mic: false,
        }
    }

    /// Build a noise-floor recording entry.
    #[must_use]
    pub fn noise_floor(spot_index: Option<usize>, take: usize, sample_rate_hz: u32) -> Self {
        let target_label = "Noise floor".to_string();
        let file = capture_filename(CaptureKind::NoiseFloor, spot_index, &target_label, take);
        Self {
            file,
            kind: CaptureKind::NoiseFloor,
            spot_index,
            target_label,
            channels_played: Vec::new(),
            ref_channel: None,
            input_channel: 0,
            take,
            input_sample_rate_hz: sample_rate_hz,
            output_sample_rate_hz: sample_rate_hz,
            playback_start_sample: 0,
            stimulus: None,
            timing: None,
            spoiled: false,
            spoiled_reason: None,
            recorded_at: Some(now_utc_iso8601()),
            played_through: None,
            model_adjust_db: None,
            close_mic: false,
        }
    }
}

/// One raw capture: its manifest metadata plus mono audio samples in `[-1.0, 1.0)`.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionCapture {
    pub entry: CaptureEntry,
    /// Mono 24-bit microphone samples represented as `f32` in `[-1.0, 1.0)`.
    pub samples: Vec<f32>,
}

impl SessionCapture {
    #[must_use]
    pub fn new(entry: CaptureEntry, samples: Vec<f32>) -> Self {
        Self { entry, samples }
    }

    /// Convert `f64` samples from `flatfield-audio` (`Capture::samples`) to `f32` on the
    /// 24-bit PCM grid (`k / 2^23`).
    #[must_use]
    pub fn from_f64_samples(entry: CaptureEntry, samples: &[f64]) -> Self {
        let quantized = samples
            .iter()
            .map(|&x| crate::flac_io::i24_to_f32(crate::flac_io::f64_to_i24(x)))
            .collect();
        Self {
            entry,
            samples: quantized,
        }
    }
}

/// Record of one export written from this session (`exports/<id>.json`, SPEC §5.5).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportRecord {
    /// File stem inside `exports/` (e.g. `"export-001"`).
    pub id: String,
    pub exported_at: String,
    /// Target identifier (e.g. `"pipewire"`, `"easyeffects"`, `"equalizer_apo"`).
    pub target: String,
    pub profile_version: String,
    pub analysis_engine_version: String,
    pub channel_mode: String,
    #[serde(default)]
    pub added_latency_ms: f64,
    /// Exact quantized filter/gain/delay parameters emitted for this target.
    #[serde(default)]
    pub emitted_parameters: serde_json::Value,
    /// Content hashes of any emitted FIR WAV files, keyed by file name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fir_hashes: BTreeMap<String, String>,
    /// File names written during the export.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files_written: Vec<String>,
}

/// On-disk JSON metadata for one verification pass (`verify/<id>.json`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct VerifyRunMeta {
    pub id: String,
    pub verified_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_id: Option<String>,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub summary: serde_json::Value,
    #[serde(default)]
    pub captures: Vec<CaptureEntry>,
}

/// One post-installation verification pass kept in `verify/` (SPEC §4 step 8, §5.5).
#[derive(Clone, Debug, PartialEq)]
pub struct VerifyRun {
    /// Identifier and file prefix inside `verify/` (e.g. `"verify-001"`).
    pub id: String,
    pub verified_at: String,
    pub export_id: Option<String>,
    pub notes: String,
    /// Optional summary numbers (before/after/predicted error).
    pub summary: serde_json::Value,
    /// Recordings captured with the exported correction active.
    pub captures: Vec<SessionCapture>,
}

/// Top-level `manifest.json` stored at the root of a `.flatfield` archive.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema_version: u32,
    pub app_version: String,
    pub created_at: String,
    pub updated_at: String,
    pub scenario: ScenarioKind,
    /// The answer to "Is there a subwoofer?" (`true` for home theater, which assumes
    /// one). `None`: never asked (laptop, or a file saved before the question existed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_subwoofer: Option<bool>,
    /// Physical subs playing through the stereo pair. Older files only record presence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subwoofer_count: Option<usize>,
    pub channel_layout: ChannelLayout,
    #[serde(default)]
    pub devices: SessionDevices,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<LevelRecord>,
    /// Earlier level readings. Only a fresh check may authorize playback.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub level_history: Vec<LevelRecord>,
    /// Saved sweeps of an unfinished spot. Never part of the measured curves.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unfinished: Vec<CaptureEntry>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) alternate_settings: bool,
    #[serde(default)]
    pub spots: Vec<SpotSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration: Option<CalibrationManifest>,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub captures: Vec<CaptureEntry>,
    /// How far the speakers measured off the house curve when last measured, dB (RMS
    /// over speakers, through the correction). Absent in files saved before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_db: Option<f64>,
}

impl Manifest {
    /// Start a new manifest at [`CURRENT_SCHEMA_VERSION`] for `scenario` and `channel_layout`.
    #[must_use]
    pub fn new(scenario: ScenarioKind, channel_layout: ChannelLayout) -> Self {
        let now = now_utc_iso8601();
        Self {
            schema_version: CURRENT_SCHEMA_VERSION,
            app_version: APP_VERSION.to_string(),
            created_at: now.clone(),
            updated_at: now,
            scenario,
            has_subwoofer: None,
            subwoofer_count: None,
            channel_layout,
            devices: SessionDevices::default(),
            level: None,
            level_history: Vec::new(),
            unfinished: Vec::new(),
            alternate_settings: false,
            spots: Vec::new(),
            calibration: None,
            notes: String::new(),
            captures: Vec::new(),
            error_db: None,
        }
    }
}

/// Complete in-memory Flatfield session.
#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    pub manifest: Manifest,
    pub captures: Vec<SessionCapture>,
    pub calibration: Option<CalibrationCopy>,
    /// Review-screen settings (`decisions.json`): opaque JSON until Review owns its schema.
    pub decisions: serde_json::Value,
    pub exports: Vec<ExportRecord>,
    pub verify_runs: Vec<VerifyRun>,
}

impl Session {
    /// Create an empty session with default empty `decisions` (`{}`).
    #[must_use]
    pub fn new(manifest: Manifest) -> Self {
        Self {
            manifest,
            captures: Vec::new(),
            calibration: None,
            decisions: serde_json::json!({}),
            exports: Vec::new(),
            verify_runs: Vec::new(),
        }
    }

    /// Append a capture and synchronize `manifest.captures`.
    pub fn push_capture(&mut self, capture: SessionCapture) {
        self.manifest.captures.push(capture.entry.clone());
        self.captures.push(capture);
    }

    /// Attach or clear the embedded calibration copy, keeping `manifest.calibration` in sync.
    pub fn set_calibration(&mut self, calibration: Option<CalibrationCopy>) {
        self.manifest.calibration = calibration.as_ref().map(CalibrationCopy::to_manifest);
        self.calibration = calibration;
    }
}

/// Result of opening a session from disk (`Session::open`).
#[derive(Clone, Debug, PartialEq)]
pub struct OpenedSession {
    pub session: Session,
    /// Plain-English notice set when opening recovered an interrupted measurement.
    pub recovery_notice: Option<String>,
}

/// Privacy options for [`Session::export_for_support`] (SPEC §5.5 Privacy).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SupportExportOptions {
    /// Keep friendly and technical audio device names and host model ID (`false` by default).
    pub include_device_names: bool,
    /// Keep user notes (`false` strips free-form notes as well).
    pub include_notes: bool,
}

/// Plain summary of what a Share-for-support copy includes and omits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupportSummary {
    pub sweep_captures_kept: usize,
    pub noise_floor_captures_removed: usize,
    pub device_names_included: bool,
    pub calibration_included: bool,
    /// Plain-English lines suitable for showing in the confirmation dialog before sharing.
    pub lines: Vec<String>,
}

/// Readable, path-safe `.flac` file name for a capture (e.g. `spot03-left-take2.flac`).
#[must_use]
pub fn capture_filename(
    kind: CaptureKind,
    spot_index: Option<usize>,
    target_label: &str,
    take: usize,
) -> String {
    let role = match kind {
        CaptureKind::NoiseFloor => "noise-floor".to_string(),
        CaptureKind::TogetherSweep => "together".to_string(),
        CaptureKind::ChannelSweep => slug(target_label),
        CaptureKind::RefineSweep => format!("refine-{}", slug(target_label)),
    };
    match spot_index {
        Some(spot) => format!("spot{spot:02}-{role}-take{take}.flac"),
        None => format!("{role}-take{take}.flac"),
    }
}

pub(crate) fn slug(s: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in s.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "channel".to_string()
    } else {
        out
    }
}

/// Format current wall-clock time as ISO-8601 UTC (`YYYY-MM-DDTHH:MM:SSZ`) without extra crates.
#[must_use]
pub fn now_utc_iso8601() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format_utc_iso8601(secs)
}

/// Howard Hinnant's civil-from-days algorithm for exact proleptic Gregorian UTC timestamps.
#[must_use]
pub fn format_utc_iso8601(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subwoofer_answer_is_optional_and_old_manifests_read_as_unasked() {
        let m = Manifest::new(ScenarioKind::Desktop, ChannelLayout::stereo());
        let json = serde_json::to_string(&m).expect("serialize");
        assert!(!json.contains("has_subwoofer"), "unanswered is not written");
        let old: Manifest = serde_json::from_str(&json).expect("a manifest without it");
        assert_eq!(old.has_subwoofer, None);
        assert!(!old.scenario.has_subwoofer(old.has_subwoofer));
        let mut yes = old;
        yes.has_subwoofer = Some(true);
        let back: Manifest =
            serde_json::from_str(&serde_json::to_string(&yes).expect("serialize")).expect("read");
        assert_eq!(back.has_subwoofer, Some(true));
    }

    #[test]
    fn which_setups_ask_about_a_subwoofer() {
        use ScenarioKind as K;
        use SubwooferQuestion as Q;
        for (kind, q) in [
            (K::Laptop, Q::Skip),
            (K::Stereo, Q::Ask),
            (K::Desktop, Q::Ask),
            (K::DesktopWorkstation, Q::Ask),
            (K::StereoRoom, Q::Ask),
            (K::Car, Q::Ask),
            (K::Van, Q::Ask),
            (K::HomeTheater, Q::Assumed),
        ] {
            assert_eq!(kind.subwoofer_question(), q, "{kind:?}");
        }
        assert!(K::HomeTheater.has_subwoofer(None));
        assert!(!K::Laptop.has_subwoofer(Some(true)));
        assert!(K::Stereo.has_subwoofer(Some(true)));
        assert!(!K::Stereo.has_subwoofer(Some(false)));
        assert!(!K::Stereo.has_subwoofer(None));
    }

    #[test]
    fn all_scenario_kinds_and_titles_round_trip() {
        use ScenarioKind as K;
        for (kind, wire, title) in [
            (K::Laptop, "\"laptop\"", "Laptop"),
            (K::Stereo, "\"stereo\"", "Stereo"),
            (K::Desktop, "\"desktop\"", "Desktop speakers"),
            (
                K::DesktopWorkstation,
                "\"desktop_workstation\"",
                "Desktop workstation",
            ),
            (K::StereoRoom, "\"stereo_room\"", "Stereo room"),
            (K::HomeTheater, "\"home_theater\"", "Home theater"),
            (K::Car, "\"car\"", "Car"),
            (K::Van, "\"van\"", "Van"),
        ] {
            assert_eq!(kind.title(), title);
            assert_eq!(serde_json::to_string(&kind).expect("ser"), wire);
            let back: K = serde_json::from_str(wire).expect("de");
            assert_eq!(back, kind);
        }
    }
}
