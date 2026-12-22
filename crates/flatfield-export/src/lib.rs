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
mod names;
mod pipewire;
mod profile;
pub mod site;
mod soundsource;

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
    /// SoundSource's Headphone Equalizer text import (Mac).
    SoundSource,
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

impl Profile {
    /// Whether the program takes one EQ for both speakers and no per-speaker files
    /// (SoundSource): its file is the one-EQ file, so Save writes only that.
    #[must_use]
    pub fn takes_one_eq_only(&self) -> bool {
        !self.constraints.per_channel
    }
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
/// side (one per house curve): `name` (from [`export_name`], e.g.
/// `"Framework 13 – Laptop sound"`) starts every file name and is the preset or device
/// name where the format shows one, so all of them can sit in one folder and be installed
/// together. `None` names them after Flatfield.
pub fn export_named(
    correction: &Correction,
    profile: &Profile,
    out_dir: &Path,
    name: Option<&str>,
) -> Result<Vec<PathBuf>, ExportError> {
    export_preset(correction, profile, out_dir, name, &[], None)
}

/// [`export_named`] with what was measured: each speaker's evidenced playable low edge
/// (`low_end_hz`; empty for none) and the speakers' responses per spot (`speaker`). There
/// is one preset per sound and format. It is written at the preamp `correction` carries:
/// give it the sound's output gain first ([`with_output_gain`]). Every format applies the
/// same steep 4th-order Butterworth (24 dB/octave) high-pass below `low_end_hz` when
/// [`high_pass_for`] returns a corner. Where the format has a limiter (EasyEffects, and
/// the convolver files' EasyEffects preset) the preset carries the limiter in true-peak
/// mode, and the limiter's input gain brings whatever preamp was given to the output gain
/// ([`limiting`]), with loudness judged through `speaker`.
pub fn export_preset(
    correction: &Correction,
    profile: &Profile,
    out_dir: &Path,
    name: Option<&str>,
    low_end_hz: &[f64],
    speaker: Option<&flatfield_dsp::volume::Speaker>,
) -> Result<Vec<PathBuf>, ExportError> {
    format::validate_correction(correction, profile)?;

    write(
        correction,
        profile,
        out_dir,
        names::Label::new(name),
        low_end_hz,
        speaker,
    )
}

fn write(
    correction: &Correction,
    profile: &Profile,
    out_dir: &Path,
    label: names::Label<'_>,
    low_end_hz: &[f64],
    speaker: Option<&flatfield_dsp::volume::Speaker>,
) -> Result<Vec<PathBuf>, ExportError> {
    let hp = high_pass_for(low_end_hz);
    match profile.format {
        FormatId::Pipewire => pipewire::write(correction, profile, out_dir, label, hp),
        FormatId::Easyeffects => {
            easyeffects::write(correction, profile, out_dir, label, low_end_hz, speaker)
        }
        FormatId::EqualizerApo => equalizer_apo::write(correction, profile, out_dir, label, hp),
        FormatId::Camilladsp => camilladsp::write(correction, profile, out_dir, label, hp),
        FormatId::GenericPeq => generic_peq::write(correction, profile, out_dir, label, hp),
        FormatId::GraphicEq => graphic_eq::write(correction, profile, out_dir, label, hp),
        FormatId::SoundSource => soundsource::write(correction, profile, out_dir, label, hp),
        FormatId::Convolver => {
            convolver::write(correction, profile, out_dir, label, low_end_hz, speaker)
        }
    }
}

pub use names::{SAME_EQ, device_name, export_name, folder_name};

pub use easyeffects::{
    HIGH_PASS_BELOW_LOW_END, LIMITER_OVERSAMPLING, LIMITER_THRESHOLD_DB, Limiting,
    NO_HIGH_PASS_AT_OR_BELOW_HZ, high_pass_for, high_pass_specs, limiting, output_gain,
    reference_signals,
};

use easyeffects::largest_boost_db;

/// Whether `format`'s preset ends in a limiter (EasyEffects). The convolver files are
/// played by apps without one too, so they count as having none; their EasyEffects
/// preset's limiter takes up the difference.
pub fn has_limiter(format: FormatId) -> bool {
    format == FormatId::Easyeffects
}

/// `correction` at the sound's one volume setting: its preamp replaced by the output
/// gain ([`output_gain`]) for `profile`'s format, the largest that keeps the limiter all
/// but idle on every test program and, in a format without a limiter, every program's
/// true peak under 0 dBTP as well, rounded down to the format's own precision. This is
/// what Save writes for every format.
pub fn with_output_gain(
    correction: &Correction,
    profile: &Profile,
    low_end_hz: &[f64],
    speaker: Option<&flatfield_dsp::volume::Speaker>,
) -> Correction {
    let gain = output_gain(correction, low_end_hz, speaker);
    let gain_db = if has_limiter(profile.format) {
        gain.limited_db
    } else {
        // The whole band the file plays, under 10 Hz included ([`largest_boost_db`]). A
        // one-EQ file can be played at any of the usual rates, so it is measured at each.
        let boost = if profile.takes_one_eq_only() {
            largest_boost_at_rates_db(correction)
        } else {
            largest_boost_db(correction)
        };
        gain.unlimited_db
            .min(-flatfield_dsp::volume::UNLIMITED_MARGIN_DB - boost)
    };
    // Rounded down to what the format can write, so that the file plays at exactly
    // this gain and never above it.
    let preamp_db = match profile.constraints.gain_decimals {
        Some(d) => {
            let unit = 10f64.powi(d as i32);
            (gain_db * unit + 1e-6).floor() / unit
        }
        None => gain_db,
    };
    Correction {
        preamp_db,
        ..correction.clone()
    }
}

/// The largest gain `correction`'s filters give any one speaker at 44.1, 48, 96 or 192 kHz,
/// from 1 Hz to just under each rate's Nyquist (the bilinear warping differs per rate).
fn largest_boost_at_rates_db(correction: &Correction) -> f64 {
    [44_100.0, 48_000.0, 96_000.0, 192_000.0]
        .into_iter()
        .map(|fs| {
            let freqs = flatfield_dsp::response::log_grid(1.0, fs * 0.49, 96);
            let eq = Correction {
                mode: correction.mode,
                preamp_db: 0.0,
                shared: correction.shared.clone(),
                channels: format::effective_channels(correction),
            };
            (0..eq.channels.len())
                .flat_map(|ch| eq.response_db(ch, fs, &freqs))
                .fold(f64::NEG_INFINITY, f64::max)
        })
        .fold(f64::NEG_INFINITY, f64::max)
}

/// What an EasyEffects preset plays after its correction (the high-pass and the
/// limiter), read from its file; `None` for any other file.
pub fn read_limiting(path: &Path) -> Result<Option<Limiting>, ExportError> {
    easyeffects::parse_limiting(path)
}

/// Whether the exported files for `format` contain a high-pass filter.
pub fn has_high_pass(format: FormatId, written_paths: &[PathBuf]) -> bool {
    let has_hp_spec = |c: &Correction| {
        c.shared
            .iter()
            .chain(c.channels.iter().flat_map(|ch| ch.filters.iter()))
            .any(|s| matches!(s, flatfield_dsp::biquad::FilterSpec::Highpass { .. }))
    };
    let config_paths: Vec<PathBuf> = written_paths
        .iter()
        .filter(|p| {
            !matches!(
                p.extension().and_then(|e| e.to_str()),
                Some("md") | Some("html")
            )
        })
        .cloned()
        .collect();
    let names = vec!["Left".to_string(), "Right".to_string()];
    match format {
        FormatId::Easyeffects => config_paths
            .iter()
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .is_some_and(|p| matches!(read_limiting(p), Ok(Some(v)) if v.high_pass_hz.is_some())),
        FormatId::Convolver => config_paths
            .iter()
            .find(|p| {
                matches!(
                    p.extension().and_then(|e| e.to_str()),
                    Some("irs") | Some("wav")
                )
            })
            .is_some_and(|p| {
                fir::read_wav(p).is_ok_and(|(rate, chans)| {
                    chans
                        .first()
                        .is_some_and(|h| fir::has_high_pass(h, f64::from(rate)))
                })
            }),
        FormatId::Pipewire => config_paths
            .first()
            .is_some_and(|p| pipewire::parse(p, &names).is_ok_and(|c| has_hp_spec(&c))),
        FormatId::Camilladsp => config_paths
            .first()
            .is_some_and(|p| camilladsp::parse(p, &names).is_ok_and(|c| has_hp_spec(&c))),
        FormatId::EqualizerApo => config_paths
            .first()
            .is_some_and(|p| equalizer_apo::parse(p, &names).is_ok_and(|c| has_hp_spec(&c))),
        FormatId::GenericPeq => {
            !config_paths.is_empty()
                && generic_peq::parse(&config_paths, &names).is_ok_and(|c| has_hp_spec(&c))
        }
        FormatId::SoundSource => {
            !config_paths.is_empty()
                && soundsource::parse(&config_paths, &names).is_ok_and(|c| has_hp_spec(&c))
        }
        FormatId::GraphicEq => false,
    }
}

/// Whether `format` gets a one-EQ file beside its per-speaker one: not EasyEffects, whose
/// preset is a full per-speaker EQ wherever it plays, nor the convolver files, which hold
/// one filter per speaker in one file.
pub fn has_one_eq_file(format: FormatId) -> bool {
    !matches!(format, FormatId::Easyeffects | FormatId::Convolver)
}

/// When to pick which, said once wherever both kinds of file are offered (each such
/// app's web page and README section).
pub const WHICH_KIND: &str = "Which kind to pick: a separate EQ per speaker is best if your app supports it; the file marked \"same EQ both speakers\" is for apps with only one EQ, and it cannot keep the left/right level match, so it is a compromise when your speakers differ.";

/// Whether `correction` is a single EQ applied identically to every channel (same filters,
/// level and delay), so a format writes it as one EQ.
pub fn is_one_eq(correction: &Correction) -> bool {
    format::all_channels_identical(correction)
}

/// Write `correction`, which must be one EQ for every channel ([`is_one_eq`]), beside the
/// per-channel files [`export_named`] writes for the same `name`, for players and apps that
/// have only one EQ for everything. Each file's name, and the name a format shows (a
/// PipeWire device and its node names), carries [`SAME_EQ`], so both can be installed at
/// once.
pub fn export_one_eq(
    correction: &Correction,
    profile: &Profile,
    out_dir: &Path,
    name: Option<&str>,
) -> Result<Vec<PathBuf>, ExportError> {
    export_one_eq_preset(correction, profile, out_dir, name, &[])
}

/// [`export_one_eq`] with each speaker's evidenced playable low edge (`low_end_hz`), so
/// the one-EQ file carries the same steep high-pass as the per-speaker file.
pub fn export_one_eq_preset(
    correction: &Correction,
    profile: &Profile,
    out_dir: &Path,
    name: Option<&str>,
    low_end_hz: &[f64],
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
    format::validate_correction(correction, profile)?;
    let label = names::Label {
        name,
        same_eq: true,
    };
    write(correction, profile, out_dir, label, low_end_hz, None)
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
    verify_with_high_pass(correction, profile, written_paths, &[])
}

/// [`verify`] for files exported with `low_end_hz` (checking the steep high-pass as well
/// as the EQ filters and gains).
pub fn verify_with_high_pass(
    correction: &Correction,
    profile: &Profile,
    written_paths: &[PathBuf],
    low_end_hz: &[f64],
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

    let hp = high_pass_for(low_end_hz);
    let quantized = quantize_correction(correction, &profile.constraints);
    let expected_channels = format::effective_channels(&quantized);
    let mut eval_quantized = Correction {
        mode: quantized.mode,
        preamp_db: quantized.preamp_db,
        shared: quantized.shared.clone(),
        channels: expected_channels.clone(),
    };
    let expected_names: Vec<String> = expected_channels.iter().map(|c| c.name.clone()).collect();
    let fs = profile.constraints.sample_rate;
    let grid48 = log_grid_48ppo(20.0, 20_000.0);

    if profile.format == FormatId::Convolver {
        return verify_convolver(&eval_quantized, profile, &config_paths, &grid48, hp);
    }

    if let Some(hp_f0) = hp {
        match profile.format {
            FormatId::GraphicEq => {
                eval_quantized.shared.extend(high_pass_specs(hp_f0));
            }
            FormatId::Pipewire
            | FormatId::Camilladsp
            | FormatId::EqualizerApo
            | FormatId::GenericPeq
            | FormatId::SoundSource => {
                for spec in high_pass_specs(hp_f0) {
                    let (f0, q) = spec.f0_q();
                    eval_quantized
                        .shared
                        .push(flatfield_dsp::biquad::FilterSpec::Highpass {
                            f0: format::round_to(f0, profile.constraints.freq_decimals),
                            q: format::round_to(q, profile.constraints.q_decimals),
                        });
                }
            }
            FormatId::Easyeffects | FormatId::Convolver => {}
        }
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
        FormatId::SoundSource => soundsource::parse(&config_paths, &expected_names)?,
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
            // The preset plays its high-pass and the limiter's input gain too (below
            // the limiter's threshold).
            let mut c = easyeffects::parse(first, channel_names)?;
            if let Some(v) = easyeffects::parse_limiting(first)? {
                c.preamp_db += v.input_gain_db;
                for ch in &mut c.channels {
                    ch.filters
                        .extend(v.high_pass_hz.into_iter().flat_map(high_pass_specs));
                }
            }
            c
        }
        FormatId::EqualizerApo => equalizer_apo::parse(first, channel_names)?,
        FormatId::Camilladsp => camilladsp::parse(first, channel_names)?,
        FormatId::GenericPeq => generic_peq::parse(&config_paths, channel_names)?,
        FormatId::SoundSource => soundsource::parse(&config_paths, channel_names)?,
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
    high_pass_hz: Option<f64>,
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
        let hp_db: Vec<f64> = match high_pass_hz {
            Some(f0) => {
                let cascade = flatfield_dsp::biquad::Cascade::from_specs(&high_pass_specs(f0), r);
                grid.iter()
                    .map(|&f| 20.0 * cascade.response(f).norm().max(1e-30).log10())
                    .collect()
            }
            None => vec![0.0; grid.len()],
        };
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
                .zip(&hp_db)
                .zip(got)
                .map(|((a, hp), b)| (a + hp - b).abs())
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
