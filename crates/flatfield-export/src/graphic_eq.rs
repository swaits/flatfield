//! GraphicEQ curve writer, parser, and interpolation check (AutoEQ / Wavelet / Equalizer APO).
//!
//! Format documentation:
//! - https://github.com/jaakkopasanen/AutoEq#equalizerapo
//! - https://sourceforge.net/p/equalizerapo/wiki/Configuration%20reference/
//!
//! Samples each channel's full quantized correction curve (including clip-safe preamp and
//! channel level trim, since `GraphicEQ:` files carry no separate `Preamp:` directive for
//! Wavelet/Poweramp compatibility) on 127 log-spaced frequencies across the profile's
//! frequency range (20 Hz–20 kHz).

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use flatfield_dsp::correction::{Constraints, Correction};

use crate::format::{
    all_channels_identical, effective_channels, fmt_num, quantize_correction, round_to, write_text,
};
use crate::names::{Label, is_one_same_eq_file, speaker_file, speaker_variant};
use crate::{ExportError, Profile};

/// Standard AutoEQ / Equalizer APO / Wavelet GraphicEQ band count (127 log-spaced points).
pub(crate) const GRAPHIC_EQ_POINTS: usize = 127;

/// Who these files are for, as their names say it.
const KIND: &str = "for Wavelet and Poweramp";

fn sample_grid(constraints: &Constraints) -> Vec<f64> {
    let f_min = constraints.freq_min_hz;
    let f_max = constraints.freq_max_hz;
    let steps = GRAPHIC_EQ_POINTS - 1;
    (0..GRAPHIC_EQ_POINTS)
        .map(|i| {
            let t = i as f64 / steps as f64;
            let raw = f_min * (f_max / f_min).powf(t);
            round_to(raw, constraints.freq_decimals)
        })
        .collect()
}

fn render_curve_line(freqs: &[f64], gains_db: &[f64], constraints: &Constraints) -> String {
    let mut out = String::from("GraphicEQ: ");
    for (idx, (&f, &g)) in freqs.iter().zip(gains_db.iter()).enumerate() {
        if idx > 0 {
            out.push_str("; ");
        }
        let _ = write!(
            out,
            "{} {}",
            fmt_num(f, constraints.freq_decimals),
            fmt_num(g, constraints.gain_decimals)
        );
    }
    out.push('\n');
    out
}

pub(crate) fn write(
    correction: &Correction,
    profile: &Profile,
    out_dir: &Path,
    label: Label<'_>,
    high_pass_hz: Option<f64>,
) -> Result<Vec<PathBuf>, ExportError> {
    let q = quantize_correction(correction, &profile.constraints);
    let channels = effective_channels(&q);
    let freqs = sample_grid(&profile.constraints);
    let fs = profile.constraints.sample_rate;

    // Build an evaluation copy that is guaranteed to have at least one channel entry,
    // including the steep high-pass when one applies.
    let mut shared = q.shared.clone();
    if let Some(hp_f0) = high_pass_hz {
        shared.extend(crate::high_pass_specs(hp_f0));
    }
    let eval_corr = Correction {
        mode: q.mode,
        preamp_db: q.preamp_db,
        shared,
        channels: channels.clone(),
    };

    if all_channels_identical(&q) {
        let gains = eval_corr.response_db(0, fs, &freqs);
        let content = render_curve_line(&freqs, &gains, &profile.constraints);
        let label = Label {
            same_eq: channels.len() > 1,
            ..label
        };
        let path = out_dir.join(label.file(&[KIND], "txt"));
        return Ok(vec![write_text(&path, &content)?]);
    }

    let mut written = Vec::with_capacity(channels.len());
    for (idx, ch) in channels.iter().enumerate() {
        let gains = eval_corr.response_db(idx, fs, &freqs);
        let content = render_curve_line(&freqs, &gains, &profile.constraints);
        let speaker = speaker_variant(&ch.name);
        let filename = if channels.len() > 1 {
            label.file(&[&speaker, KIND], "txt")
        } else {
            label.file(&[KIND], "txt")
        };
        written.push(write_text(&out_dir.join(filename), &content)?);
    }
    Ok(written)
}

/// Parse one `GraphicEQ:` file into `(frequency_hz, gain_db)` pairs.
pub(crate) fn parse_file(path: &Path) -> Result<Vec<(f64, f64)>, ExportError> {
    let text = fs::read_to_string(path).map_err(|e| ExportError::ReadFailed {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    let err = |reason: String| ExportError::ParseFailed {
        format: "GraphicEQ".into(),
        path: path.to_path_buf(),
        reason,
    };

    let line = text
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("GraphicEQ:"))
        .ok_or_else(|| err("missing 'GraphicEQ:' line".into()))?;
    let body = line
        .strip_prefix("GraphicEQ:")
        .expect("checked prefix")
        .trim();

    let mut points = Vec::new();
    for pair in body.split(';') {
        let pair = pair.trim();
        if pair.is_empty() {
            continue;
        }
        let mut parts = pair.split_whitespace();
        let f_str = parts
            .next()
            .ok_or_else(|| err(format!("missing frequency in '{pair}'")))?;
        let g_str = parts
            .next()
            .ok_or_else(|| err(format!("missing gain in '{pair}'")))?;
        let f = f_str
            .parse::<f64>()
            .map_err(|_| err(format!("invalid frequency '{f_str}'")))?;
        let g = g_str
            .parse::<f64>()
            .map_err(|_| err(format!("invalid gain '{g_str}'")))?;
        if !(f.is_finite() && f > 0.0 && g.is_finite()) {
            return Err(err(format!("non-finite point ({f}, {g})")));
        }
        points.push((f, g));
    }
    if points.len() < 2 {
        return Err(err("GraphicEQ must contain at least 2 points".into()));
    }
    Ok(points)
}

/// Log-frequency linear-dB interpolation between GraphicEQ points (Equalizer APO convention).
pub(crate) fn interpolate_log_db(points: &[(f64, f64)], freq: f64) -> f64 {
    if freq <= points[0].0 {
        return points[0].1;
    }
    let last = points[points.len() - 1];
    if freq >= last.0 {
        return last.1;
    }
    let idx = points.partition_point(|&(f, _)| f < freq);
    let (f0, g0) = points[idx - 1];
    let (f1, g1) = points[idx];
    if (f1 - f0).abs() < 1e-12 {
        return g0;
    }
    let t = (freq.ln() - f0.ln()) / (f1.ln() - f0.ln());
    g0 + t * (g1 - g0)
}

/// One channel's parsed `(frequency_hz, gain_db)` GraphicEQ curve.
pub(crate) type ChannelCurve = (String, Vec<(f64, f64)>);

/// Resolve each expected channel to its GraphicEQ file path (one same-EQ file, or one
/// per speaker).
pub(crate) fn parse_channels(
    paths: &[PathBuf],
    expected_channel_names: &[String],
) -> Result<Vec<ChannelCurve>, ExportError> {
    if paths.is_empty() {
        return Err(ExportError::ParseFailed {
            format: "GraphicEQ".into(),
            path: PathBuf::new(),
            reason: "no GraphicEQ files supplied".into(),
        });
    }

    if is_one_same_eq_file(paths) {
        let pts = parse_file(&paths[0])?;
        return Ok(expected_channel_names
            .iter()
            .map(|name| (name.clone(), pts.clone()))
            .collect());
    }

    let speakers = expected_channel_names.len();
    let mut out = Vec::with_capacity(speakers);
    for ch_name in expected_channel_names {
        let path =
            speaker_file(paths, ch_name, speakers).ok_or_else(|| ExportError::ParseFailed {
                format: "GraphicEQ".into(),
                path: PathBuf::new(),
                reason: format!("missing the file for channel '{ch_name}'"),
            })?;
        let pts = parse_file(path)?;
        out.push((ch_name.clone(), pts));
    }
    Ok(out)
}
