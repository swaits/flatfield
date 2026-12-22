//! Flatfield session model, crash-safe autosave, `.flatfield` archive format,
//! Share-for-support privacy export, and Home-screen recent sessions (SPEC §4, §5.5).
//!
//! # File format (`.flatfield`)
//!
//! A `.flatfield` file is a standard ZIP archive containing plain JSON/text metadata
//! (`Deflated`) and 24-bit lossless mono FLAC recordings (`Stored`, since FLAC is already
//! entropy-coded):
//!
//! - `manifest.json` — schema version, app version, scenario, channel layout, devices
//!   (plain names + actual negotiated sample rates), level setting, spots, calibration
//!   summary, timestamps, user notes, and per-capture stimulus/timing/spoiled metadata.
//! - `captures/*.flac` — raw 24-bit lossless mono recordings (`spot03-left-take2.flac`,
//!   `spot03-together-take1.flac`, `noise-floor-take1.flac`). Stimulus audio is never
//!   stored; [`StimulusParams`] regenerates it bit-exactly.
//! - `calibration/` — byte-identical copies of loaded `cal-0deg.txt` and/or `cal-90deg.txt`.
//! - `decisions.json` — Review-screen target, boost cap, upper limit, latency budget,
//!   channel mode, and Advanced settings (opaque JSON value).
//! - `exports/*.json` — exact emitted parameters and hashes for each export.
//! - `verify/` — verification history (`verify-001.json` + its `.flac` captures).
//!
//! # Crash-safe autosave mechanism
//!
//! During measurement, [`AutosaveSession`] writes to an unpacked sibling directory
//! `<session>.flatfield.work/` mirroring the exact ZIP layout. Each [`AutosaveSession::record_capture`]
//! call writes the new recording to a `.flac.tmp` file, calls `sync_all()` on it, atomically
//! renames it to its `.flac` name (so a crash can never truncate a capture that was already
//! complete), then writes `manifest.json.tmp`, `sync_all()`s it, atomically renames it over
//! `manifest.json`, and `sync_all()`s the directory.
//! [`AutosaveSession::stage_sweep`] keeps each sweep separate until the whole spot is published.
//! [`AutosaveSession::finish`] packs complete sessions and keeps unfinished ones in the work folder.
//!
//! If the process crashes or the laptop loses power mid-measurement, [`Session::open`] sees
//! `<session>.flatfield.work/`, verifies every `.flac` capture's frame CRC-16, sample count,
//! and STREAMINFO MD5 digest, recovers all complete captures, ignores any truncated/unreferenced
//! capture file, and returns a plain-English `recovery_notice` on [`OpenedSession`].
//!
//! # 24-bit sample quantization contract
//!
//! Captures represent 24-bit signed PCM microphone samples as `f32` in `[-1.0, 1.0)`:
//! - Any `f32` equal to `k / 2^23` for an integer `k` in `[-8_388_608, 8_388_607]`
//!   round-trips **bit-exactly** (`decoded.to_bits() == input.to_bits()`), because IEEE-754
//!   `f32` has 24 bits of significand precision and `2^23` only shifts the exponent.
//! - Sub-LSB values inside `[-1.0, 1.0)` that do not lie on `k / 2^23` round to the nearest
//!   multiple of `2^-23` (ties half away from zero, max error `<= 0.5 * 2^-23`, `-144.5 dBFS`).
//! - Values `>= 1.0` (including `+1.0` and `+inf`) clamp to `8_388_607 / 8_388_608`;
//!   values `< -1.0` (including `-inf`) clamp to `-1.0`; `NaN` and `-0.0` normalize to `+0.0`.

pub mod archive;
pub mod flac_io;
pub mod model;
pub mod recents;

pub use archive::{AutosaveSession, work_dir_for};
pub use flac_io::{
    I24_MAX, I24_MIN, I24_SCALE, decode_flac_24bit, encode_flac_24bit, f32_to_i24, f64_to_i24,
    i24_to_f32, write_flac_file_sync,
};
pub use model::{
    APP_VERSION, CURRENT_SCHEMA_VERSION, CalibrationCopy, CalibrationFile, CalibrationManifest,
    CalibrationOrientation, CaptureEntry, CaptureKind, ChannelLayout, ChannelSpec, DeviceRecord,
    ExportRecord, LevelRecord, Manifest, OpenedSession, PlayedCorrection, PlayedFilter, RefSpec,
    ScenarioKind, Session, SessionCapture, SessionDevices, SessionError, SpotSpec, StimulusParams,
    SubwooferQuestion, SupportExportOptions, SupportSummary, SweepSpec, TimingObservation,
    VerifyRun, capture_filename, format_utc_iso8601, now_utc_iso8601,
};
pub use recents::{MAX_RECENT_SESSIONS, RecentEntry, RecentSessions};

/// Crate name, retained as a constant.
pub const NAME: &str = "flatfield-session";
