//! Flatfield export: constraint profiles, serializers, round-trip verification,
//! and plain-language installation instructions for every export target (SPEC §8).

mod camilladsp;
pub mod convolver;
mod easyeffects;
mod equalizer_apo;
pub mod fir;
mod format;
mod generic_peq;
mod graphic_eq;
mod instructions;
mod pipewire;
mod profile;
pub mod site;

use std::path::{Path, PathBuf};

use flatfield_dsp::correction::{Constraints, Correction};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum allowed magnitude difference (dB) between exported parameters and the
/// quantized correction on the round-trip check (SPEC §8.5).
pub const ROUND_TRIP_TOLERANCE_DB: f64 = 0.05;

/// Built-in serializer format identifiers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FormatId {
    Pipewire,
    Easyeffects,
    EqualizerApo,
    Camilladsp,
    GenericPeq,
    GraphicEq,
    /// Correction filters (impulse responses) for convolvers, with a file for each
    /// convolver app.
    Convolver,
}

/// Export target profile loaded from built-in or user TOML data (SPEC §8.1).
#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub format: FormatId,
    pub constraints: Constraints,
}

/// Plain-language errors returned by profile loading, export, and round-trip verification.
#[derive(Debug, Error)]
pub enum ExportError {
    #[error("could not read profile file {path}: {reason}")]
    ProfileIo { path: PathBuf, reason: String },

    #[error("invalid profile in {path}: {reason}")]
    InvalidProfile { path: PathBuf, reason: String },

    #[error(
        "{profile} supports at most {max} filters per channel, but channel \"{channel}\" has {count}. Re-optimize for this target instead of dropping filters."
    )]
    TooManyFilters {
        profile: String,
        channel: String,
        count: usize,
        max: usize,
    },

    #[error(
        "{profile} does not support shelf filters, but the correction contains a {filter_kind}."
    )]
    ShelvesUnsupported {
        profile: String,
        filter_kind: &'static str,
    },

    #[error(
        "{profile} only supports a single global EQ across all channels, not independent per-channel filters."
    )]
    PerChannelUnsupported { profile: String },

    #[error("{profile} does not support this correction: {reason}")]
    UnsupportedCorrection { profile: String, reason: String },

    #[error("could not write export file {path}: {reason}")]
    WriteFailed { path: PathBuf, reason: String },

    #[error("could not read export file {path} for verification: {reason}")]
    ReadFailed { path: PathBuf, reason: String },

    #[error("could not parse {format} export file {path}: {reason}")]
    ParseFailed {
        format: String,
        path: PathBuf,
        reason: String,
    },
}

/// Round-trip verification result for one channel.
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelVerification {
    pub channel_name: String,
    /// Maximum |exported - quantized| magnitude error in dB on the verification grid
    /// (for GraphicEQ, at the GraphicEQ's own sampled frequencies).
    pub max_error_db: f64,
    /// For GraphicEQ only: maximum |interpolated - quantized| magnitude error in dB
    /// across the 48-points/octave log grid between the GraphicEQ's sampled points.
    pub interpolation_max_error_db: Option<f64>,
    /// Maximum |exported - expected| delay difference in ms when the profile supports delay.
    pub delay_error_ms: Option<f64>,
}

/// Round-trip verification result across all channels of an export (SPEC §8.1, §8.5).
#[derive(Clone, Debug, PartialEq)]
pub struct VerificationReport {
    pub passed: bool,
    pub tolerance_db: f64,
    pub max_error_db: f64,
    pub channels: Vec<ChannelVerification>,
}

/// Return all built-in export target profiles embedded in this crate.
pub fn builtin_profiles() -> Vec<Profile> {
    profile::builtin_profiles()
}

/// Return built-in profiles merged with user profiles from `$XDG_CONFIG_HOME/flatfield/profiles/*.toml`.
pub fn list_profiles() -> Result<Vec<Profile>, ExportError> {
    profile::list_profiles()
}

/// Return built-in profiles merged with any `*.toml` user profiles in `dir`.
/// A missing directory returns only the built-in profiles.
pub fn load_profiles_from_dir(dir: &Path) -> Result<Vec<Profile>, ExportError> {
    profile::load_profiles_from_dir(dir)
}

/// Quantize a correction's filters and gains according to `constraints`.
pub fn quantize_correction(correction: &Correction, constraints: &Constraints) -> Correction {
    format::quantize_correction(correction, constraints)
}

/// Generate a 48-points/octave logarithmic frequency grid from `f_min` to `f_max` Hz.
pub fn log_grid_48ppo(f_min: f64, f_max: f64) -> Vec<f64> {
    format::log_grid_48ppo(f_min, f_max)
}

/// Export `correction` using `profile` into `out_dir`, returning every written file path
/// (config file(s) plus the plain-language instruction sheet).
pub fn export(
    correction: &Correction,
    profile: &Profile,
    out_dir: &Path,
) -> Result<Vec<PathBuf>, ExportError> {
    let mut written = export_without_instructions(correction, profile, out_dir)?;

    let md = instructions(correction, profile, &written);
    let md_path = out_dir.join(format!("{}-instructions.md", profile.id));
    written.push(format::write_text(&md_path, &md)?);
    Ok(written)
}

/// Like [`export`], but writes only the config file(s), no instruction sheet: for
/// callers that put the steps somewhere else (see [`instructions`]).
pub fn export_without_instructions(
    correction: &Correction,
    profile: &Profile,
    out_dir: &Path,
) -> Result<Vec<PathBuf>, ExportError> {
    export_named(correction, profile, out_dir, None)
}

/// Like [`export_without_instructions`], for one of several corrections saved side by
/// side (one per house curve): `name` (e.g. `"Laptop"`) goes into every file name and,
/// where the format shows one, the preset or device name ("Flatfield – Laptop"), so all
/// of them can sit in one folder and be installed together. `None` writes the plain names.
pub fn export_named(
    correction: &Correction,
    profile: &Profile,
    out_dir: &Path,
    name: Option<&str>,
) -> Result<Vec<PathBuf>, ExportError> {
    format::validate_correction(correction, profile)?;

    match profile.format {
        FormatId::Pipewire => pipewire::write(correction, profile, out_dir, name),
        FormatId::Easyeffects => easyeffects::write(correction, profile, out_dir, name),
        FormatId::EqualizerApo => equalizer_apo::write(correction, profile, out_dir, name),
        FormatId::Camilladsp => camilladsp::write(correction, profile, out_dir, name),
        FormatId::GenericPeq => generic_peq::write(correction, profile, out_dir, name),
        FormatId::GraphicEq => graphic_eq::write(correction, profile, out_dir, name),
        FormatId::Convolver => convolver::write(correction, profile, out_dir, name),
    }
}

/// What goes into the EasyEffects "with volume back" preset's name, right before its
/// extension: `Flatfield – Laptop.json` → `Flatfield – Laptop (with volume back).json`.
pub const VOLUME_BACK_SUFFIX: &str = " (with volume back)";

pub use easyeffects::{
    HIGH_PASS_BELOW_LOW_END, LIMITER_THRESHOLD_DB, NO_HIGH_PASS_AT_OR_BELOW_HZ, VolumeBack,
    high_pass_for, high_pass_spec, reference_signals, volume_back, volume_back_choice,
    volume_back_rows, volume_back_through,
};

/// `file` with [`VOLUME_BACK_SUFFIX`] inserted right before its extension.
pub fn volume_back_file_name(file: &str) -> String {
    match file.rfind('.').filter(|&i| i > 0) {
        Some(i) => format!("{}{VOLUME_BACK_SUFFIX}{}", &file[..i], &file[i..]),
        None => format!("{file}{VOLUME_BACK_SUFFIX}"),
    }
}

/// Write the EasyEffects "with volume back" preset beside the exact one [`export_named`]
/// writes for the same `name`: the same equalizer, a high-pass below the speakers'
/// measured low ends (`low_end_hz`, one per channel; none for a full-range speaker, see
/// [`high_pass_for`]) and a limiter last that turns the level back up (see
/// [`volume_back`]). Other formats write nothing (an empty list).
pub fn export_volume_back(
    correction: &Correction,
    profile: &Profile,
    out_dir: &Path,
    name: Option<&str>,
    low_end_hz: &[f64],
) -> Result<Vec<PathBuf>, ExportError> {
    export_volume_back_through(correction, profile, out_dir, name, low_end_hz, None)
}

/// [`export_volume_back`] with the loudness to win back judged through the measured
/// `speaker` (each spot's response per speaker), so the makeup stops where the corrected
/// speaker is as loud as the uncorrected one.
pub fn export_volume_back_through(
    correction: &Correction,
    profile: &Profile,
    out_dir: &Path,
    name: Option<&str>,
    low_end_hz: &[f64],
    speaker: Option<&flatfield_dsp::volume::Speaker>,
) -> Result<Vec<PathBuf>, ExportError> {
    format::validate_correction(correction, profile)?;
    match profile.format {
        FormatId::Easyeffects => {
            easyeffects::write_volume_back(correction, profile, out_dir, name, low_end_hz, speaker)
        }
        FormatId::Convolver => convolver::write_volume_back(
            out_dir,
            name,
            format::effective_channels(correction).len(),
            volume_back_through(correction, profile, low_end_hz, speaker),
        ),
        _ => Ok(Vec::new()),
    }
}

/// What an EasyEffects "with volume back" preset adds after the correction, read from its
/// file; `None` for any other file.
pub fn read_volume_back(path: &Path) -> Result<Option<VolumeBack>, ExportError> {
    easyeffects::parse_volume_back(path)
}

/// Whether `format` gets a one-EQ file beside its per-speaker one: not EasyEffects, whose
/// preset is a full per-speaker EQ wherever it plays, nor the convolver files, which hold
/// one filter per speaker in one file.
pub fn has_one_eq_file(format: FormatId) -> bool {
    !matches!(format, FormatId::Easyeffects | FormatId::Convolver)
}

/// What goes into a one-EQ file's name, right before its extension:
/// `Flatfield – Laptop.json` → `Flatfield – Laptop (one EQ for both speakers).json`.
pub const ONE_EQ_SUFFIX: &str = " (one EQ for both speakers)";

/// When to pick which, said once wherever both kinds of file are offered (each such
/// app's web page and README section).
pub const WHICH_KIND: &str = "Which kind to pick: a separate EQ per speaker is best if your app supports it; the file marked \"(one EQ for both speakers)\" is for apps with only one EQ, and it cannot keep the left/right level match, so it is a compromise when your speakers differ.";

/// Whether `correction` is a single EQ applied identically to every channel (same filters,
/// level and delay), so a format writes it as one EQ.
pub fn is_one_eq(correction: &Correction) -> bool {
    format::all_channels_identical(correction)
}

/// `file` with [`ONE_EQ_SUFFIX`] inserted right before its extension (at the end when it
/// has none).
pub fn one_eq_file_name(file: &str) -> String {
    match file.rfind('.').filter(|&i| i > 0) {
        Some(i) => format!("{}{ONE_EQ_SUFFIX}{}", &file[..i], &file[i..]),
        None => format!("{file}{ONE_EQ_SUFFIX}"),
    }
}

/// Write `correction`, which must be one EQ for every channel ([`is_one_eq`]), beside the
/// per-channel files [`export_named`] writes for the same `name`, for players and apps that
/// have only one EQ for everything. Each file is named as the format's own writer names a
/// one-EQ file for `name`, with [`ONE_EQ_SUFFIX`] before the extension; where a format shows
/// a name (a PipeWire device, its node names), it carries the suffix too, so both can be
/// installed at once.
pub fn export_one_eq(
    correction: &Correction,
    profile: &Profile,
    out_dir: &Path,
    name: Option<&str>,
) -> Result<Vec<PathBuf>, ExportError> {
    if !has_one_eq_file(profile.format) {
        return Err(ExportError::UnsupportedCorrection {
            profile: profile.name.clone(),
            reason: "EasyEffects has a full EQ per speaker, so it needs no one-EQ file".into(),
        });
    }
    if !is_one_eq(correction) {
        return Err(ExportError::UnsupportedCorrection {
            profile: profile.name.clone(),
            reason: "a one-EQ file needs the same filters, level and delay on every channel".into(),
        });
    }
    let shown = match name {
        Some(n) => format!("{n}{ONE_EQ_SUFFIX}"),
        None => ONE_EQ_SUFFIX.trim_start().to_string(),
    };
    // The writer's own file names (for `name`) and its content (for the suffixed name),
    // written in a private folder beside the output, then moved into place.
    let tmp = out_dir.join(format!(".flatfield-one-eq-{}", std::process::id()));
    let result = (|| {
        let _ = std::fs::remove_dir_all(&tmp);
        let names = export_named(correction, profile, &tmp.join("n"), name)?;
        let files = export_named(correction, profile, &tmp.join("c"), Some(&shown))?;
        if names.len() != files.len() {
            return Err(ExportError::WriteFailed {
                path: tmp.clone(),
                reason: "the one-EQ file set changed with its name".into(),
            });
        }
        let mut written = Vec::with_capacity(files.len());
        for (n, f) in names.iter().zip(&files) {
            let file = n
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("flatfield");
            let dest = out_dir.join(one_eq_file_name(file));
            std::fs::rename(f, &dest).map_err(|e| ExportError::WriteFailed {
                path: dest.clone(),
                reason: e.to_string(),
            })?;
            written.push(dest);
        }
        Ok(written)
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

/// Check that the written file matches the predicted correction: parse the exported
/// files back, rebuild the correction, and compare its magnitude response (and, where
/// the profile supports it, delay) against the quantized correction on a
/// 48-points/octave log grid (20 Hz–20 kHz).
pub fn verify(
    correction: &Correction,
    profile: &Profile,
    written_paths: &[PathBuf],
) -> Result<VerificationReport, ExportError> {
    let config_paths: Vec<PathBuf> = written_paths
        .iter()
        .filter(|p| p.extension().and_then(|e| e.to_str()) != Some("md"))
        .cloned()
        .collect();
    if config_paths.is_empty() {
        return Err(ExportError::ParseFailed {
            format: profile.name.clone(),
            path: PathBuf::new(),
            reason: "no exported config files were provided to verify".into(),
        });
    }

    let quantized = quantize_correction(correction, &profile.constraints);
    let expected_channels = format::effective_channels(&quantized);
    let eval_quantized = Correction {
        mode: quantized.mode,
        preamp_db: quantized.preamp_db,
        shared: quantized.shared.clone(),
        channels: expected_channels.clone(),
    };
    let expected_names: Vec<String> = expected_channels.iter().map(|c| c.name.clone()).collect();
    let fs = profile.constraints.sample_rate;
    let grid48 = log_grid_48ppo(20.0, 20_000.0);

    if profile.format == FormatId::Convolver {
        return verify_convolver(&eval_quantized, profile, &config_paths, &grid48);
    }

    if profile.format == FormatId::GraphicEq {
        let parsed = graphic_eq::parse_channels(&config_paths, &expected_names)?;
        let mut ch_reports = Vec::with_capacity(parsed.len());
        let mut overall_max = 0.0f64;
        for (idx, (ch_name, pts)) in parsed.into_iter().enumerate() {
            let freqs: Vec<f64> = pts.iter().map(|&(f, _)| f).collect();
            let expected_at_pts = eval_quantized.response_db(idx, fs, &freqs);
            let max_err_pts = pts
                .iter()
                .zip(expected_at_pts.iter())
                .map(|(&(_, g), &exp)| (g - exp).abs())
                .fold(0.0f64, f64::max);

            let expected_grid = eval_quantized.response_db(idx, fs, &grid48);
            let max_err_interp = grid48
                .iter()
                .zip(expected_grid.iter())
                .map(|(&f, &exp)| (graphic_eq::interpolate_log_db(&pts, f) - exp).abs())
                .fold(0.0f64, f64::max);

            overall_max = overall_max.max(max_err_pts);
            ch_reports.push(ChannelVerification {
                channel_name: ch_name,
                max_error_db: max_err_pts,
                interpolation_max_error_db: Some(max_err_interp),
                delay_error_ms: None,
            });
        }
        return Ok(VerificationReport {
            passed: overall_max <= ROUND_TRIP_TOLERANCE_DB,
            tolerance_db: ROUND_TRIP_TOLERANCE_DB,
            max_error_db: overall_max,
            channels: ch_reports,
        });
    }

    let rebuilt = match profile.format {
        FormatId::Pipewire => pipewire::parse(&config_paths[0], &expected_names)?,
        FormatId::Easyeffects => easyeffects::parse(&config_paths[0], &expected_names)?,
        FormatId::EqualizerApo => equalizer_apo::parse(&config_paths[0], &expected_names)?,
        FormatId::Camilladsp => camilladsp::parse(&config_paths[0], &expected_names)?,
        FormatId::GenericPeq => generic_peq::parse(&config_paths, &expected_names)?,
        FormatId::GraphicEq | FormatId::Convolver => unreachable!(),
    };

    if rebuilt.channels.len() != eval_quantized.channels.len() {
        return Err(ExportError::ParseFailed {
            format: profile.name.clone(),
            path: config_paths[0].clone(),
            reason: format!(
                "expected {} channels after parse, found {}",
                eval_quantized.channels.len(),
                rebuilt.channels.len()
            ),
        });
    }

    let mut ch_reports = Vec::with_capacity(eval_quantized.channels.len());
    let mut overall_max = 0.0f64;
    for (idx, exp_ch) in eval_quantized.channels.iter().enumerate() {
        let exp_resp = eval_quantized.response_db(idx, fs, &grid48);
        let got_resp = rebuilt.response_db(idx, fs, &grid48);
        let max_err = exp_resp
            .iter()
            .zip(got_resp.iter())
            .map(|(&a, &b)| (a - b).abs())
            .fold(0.0f64, f64::max);
        overall_max = overall_max.max(max_err);

        let delay_err = if profile.constraints.delay {
            Some((rebuilt.channels[idx].delay_ms - exp_ch.delay_ms).abs())
        } else {
            None
        };

        ch_reports.push(ChannelVerification {
            channel_name: exp_ch.name.clone(),
            max_error_db: max_err,
            interpolation_max_error_db: None,
            delay_error_ms: delay_err,
        });
    }

    let delay_failed = profile.constraints.delay
        && ch_reports
            .iter()
            .any(|c| c.delay_error_ms.is_some_and(|e| e > 0.001));
    Ok(VerificationReport {
        passed: overall_max <= ROUND_TRIP_TOLERANCE_DB && !delay_failed,
        tolerance_db: ROUND_TRIP_TOLERANCE_DB,
        max_error_db: overall_max,
        channels: ch_reports,
    })
}

/// Parse the exported files back and return what they hold, per channel (in the order of
/// `channel_names`): the magnitude response in dB at each of `freqs`, preamp, filters and
/// level trim included. GraphicEQ files give their own points, interpolated the way the
/// players do (linear dB over log frequency). Used by the build-time export QC harness to
/// compare formats with each other and with the solved correction.
pub fn read_back_response_db(
    profile: &Profile,
    written_paths: &[PathBuf],
    channel_names: &[String],
    freqs: &[f64],
) -> Result<Vec<Vec<f64>>, ExportError> {
    let config_paths: Vec<PathBuf> = written_paths
        .iter()
        .filter(|p| p.extension().and_then(|e| e.to_str()) != Some("md"))
        .cloned()
        .collect();
    let Some(first) = config_paths.first() else {
        return Err(ExportError::ParseFailed {
            format: profile.name.clone(),
            path: PathBuf::new(),
            reason: "no exported config files to read back".into(),
        });
    };
    let fs = profile.constraints.sample_rate;
    let rebuilt = match profile.format {
        FormatId::GraphicEq => {
            let parsed = graphic_eq::parse_channels(&config_paths, channel_names)?;
            return Ok(parsed
                .iter()
                .map(|(_, pts)| {
                    freqs
                        .iter()
                        .map(|&f| graphic_eq::interpolate_log_db(pts, f))
                        .collect()
                })
                .collect());
        }
        FormatId::Pipewire => pipewire::parse(first, channel_names)?,
        FormatId::Easyeffects => {
            // A "with volume back" preset plays its high-pass and makeup too (below the
            // limiter's threshold).
            let mut c = easyeffects::parse(first, channel_names)?;
            if let Some(v) = easyeffects::parse_volume_back(first)? {
                c.preamp_db += v.makeup_db;
                for ch in &mut c.channels {
                    ch.filters.extend(v.high_pass_hz.map(high_pass_spec));
                }
            }
            c
        }
        FormatId::EqualizerApo => equalizer_apo::parse(first, channel_names)?,
        FormatId::Camilladsp => camilladsp::parse(first, channel_names)?,
        FormatId::GenericPeq => generic_peq::parse(&config_paths, channel_names)?,
        FormatId::Convolver => {
            // The first filter file (the standard size at 48 kHz, or the one an app file
            // names), as it plays.
            let mut files = convolver::read_back(&config_paths[..1], freqs)?;
            return Ok(files.remove(0).2);
        }
    };
    Ok((0..rebuilt.channels.len())
        .map(|ch| rebuilt.response_db(ch, fs, freqs))
        .collect())
}

/// [`verify`] for the convolver files: every filter file written (or named by an app file)
/// must read back, speaker by speaker, within [`ROUND_TRIP_TOLERANCE_DB`] of the
/// correction on `grid` (from [`convolver::CHECK_FROM_HZ`] up).
fn verify_convolver(
    expected: &Correction,
    profile: &Profile,
    paths: &[PathBuf],
    grid: &[f64],
) -> Result<VerificationReport, ExportError> {
    let grid: Vec<f64> = grid
        .iter()
        .copied()
        .filter(|&f| f >= convolver::CHECK_FROM_HZ)
        .collect();
    let fs = profile.constraints.sample_rate;
    let mut worst = vec![0.0f64; expected.channels.len()];
    // Delays are whole samples at each file's rate (see `fir::design`).
    let mut delay_worst = vec![0.0f64; expected.channels.len()];
    for (path, rate, resp) in convolver::read_back(paths, &grid)? {
        let r = f64::from(rate);
        for (d, c) in delay_worst.iter_mut().zip(&expected.channels) {
            let asked = c.delay_ms / 1000.0 * r;
            *d = d.max((asked.round() - asked).abs() / r * 1000.0);
        }
        if resp.len() != expected.channels.len() {
            return Err(ExportError::ParseFailed {
                format: profile.name.clone(),
                path,
                reason: format!(
                    "expected {} speakers, found {}",
                    expected.channels.len(),
                    resp.len()
                ),
            });
        }
        for (ch, got) in resp.iter().enumerate() {
            let want = expected.response_db(ch, fs, &grid);
            let e = want
                .iter()
                .zip(got)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f64, f64::max);
            worst[ch] = worst[ch].max(e);
        }
    }
    let max = worst.iter().copied().fold(0.0f64, f64::max);
    Ok(VerificationReport {
        passed: max <= ROUND_TRIP_TOLERANCE_DB,
        tolerance_db: ROUND_TRIP_TOLERANCE_DB,
        max_error_db: max,
        channels: expected
            .channels
            .iter()
            .zip(worst.into_iter().zip(delay_worst))
            .map(|(c, (e, d))| ChannelVerification {
                channel_name: c.name.clone(),
                max_error_db: e,
                interpolation_max_error_db: None,
                delay_error_ms: Some(d),
            })
            .collect(),
    })
}

/// Build the plain-language Markdown instruction sheet for installing `written_files`.
pub fn instructions(
    correction: &Correction,
    profile: &Profile,
    written_files: &[PathBuf],
) -> String {
    instructions::render(correction, profile, written_files, None)
}

/// [`instructions`] for files written by [`export_named`] with the same `name`.
pub fn instructions_named(
    correction: &Correction,
    profile: &Profile,
    written_files: &[PathBuf],
    name: Option<&str>,
) -> String {
    instructions::render(correction, profile, written_files, name)
}
