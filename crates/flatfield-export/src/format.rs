//! Shared validation, quantization, formatting, and log-grid helpers across export writers.

use std::fs;
use std::path::{Path, PathBuf};

use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Constraints, Correction};

use crate::{ExportError, Profile};

/// Round a value to `decimals` decimal places (matching `Constraints::quantize`),
/// avoiding negative zero (`-0.0`).
pub(crate) fn round_to(x: f64, decimals: Option<u32>) -> f64 {
    let v = match decimals {
        Some(d) => {
            let m = 10f64.powi(d as i32);
            (x * m).round() / m
        }
        None => x,
    };
    if v == 0.0 { 0.0 } else { v }
}

/// Format a number with `decimals` fixed places (or full precision when `None`),
/// normalizing `-0.0` to `0.0`.
pub(crate) fn fmt_num(x: f64, decimals: Option<u32>) -> String {
    let v = round_to(x, decimals);
    match decimals {
        Some(d) => format!("{v:.prec$}", prec = d as usize),
        None => format!("{v}"),
    }
}

/// Format a delay in milliseconds to 3 decimal places (1 µs resolution).
pub(crate) fn fmt_delay_ms(ms: f64) -> String {
    let v = round_to(ms, Some(3));
    format!("{v:.3}")
}

/// Quantize a `Correction` using `constraints` so every filter and gain reflects
/// exactly what the target profile can represent.
pub(crate) fn quantize_correction(
    correction: &Correction,
    constraints: &Constraints,
) -> Correction {
    let shared = correction
        .shared
        .iter()
        .map(|&s| constraints.quantize(s))
        .collect();
    let channels = correction
        .channels
        .iter()
        .map(|ch| ChannelCorrection {
            name: ch.name.clone(),
            gain_db: round_to(ch.gain_db, constraints.gain_decimals),
            delay_ms: round_to(ch.delay_ms.max(0.0), Some(3)),
            filters: ch
                .filters
                .iter()
                .map(|&s| constraints.quantize(s))
                .collect(),
        })
        .collect();
    Correction {
        mode: correction.mode,
        preamp_db: round_to(correction.preamp_db, constraints.gain_decimals),
        shared,
        channels,
    }
}

/// Generate a 48-points/octave logarithmic frequency grid from `f_min` to `f_max` Hz.
pub(crate) fn log_grid_48ppo(f_min: f64, f_max: f64) -> Vec<f64> {
    let octaves = (f_max / f_min).log2();
    let steps = (octaves * 48.0).round().max(1.0) as usize;
    (0..=steps)
        .map(|i| {
            let t = i as f64 / steps as f64;
            f_min * (f_max / f_min).powf(t)
        })
        .collect()
}

/// Check that `correction` can be represented by `profile` without silently dropping filters
/// or violating target capabilities.
pub(crate) fn validate_correction(
    correction: &Correction,
    profile: &Profile,
) -> Result<(), ExportError> {
    let c = &profile.constraints;
    if correction.channels.is_empty() && correction.mode != ChannelMode::Global {
        return Err(ExportError::UnsupportedCorrection {
            profile: profile.name.clone(),
            reason: "the correction has no channels".into(),
        });
    }
    if !correction.preamp_db.is_finite() {
        return Err(ExportError::UnsupportedCorrection {
            profile: profile.name.clone(),
            reason: "preamp_db must be finite".into(),
        });
    }

    // Per-channel capability check.
    if !c.per_channel {
        let has_per_channel_filters = correction.channels.iter().any(|ch| !ch.filters.is_empty());
        if correction.mode != ChannelMode::Global || has_per_channel_filters {
            return Err(ExportError::PerChannelUnsupported {
                profile: profile.name.clone(),
            });
        }
    }

    // Filter type and count checks.
    let check_spec = |spec: &FilterSpec| -> Result<(), ExportError> {
        let (f0, q) = spec.f0_q();
        if !(f0.is_finite() && f0 > 0.0 && q.is_finite() && q > 0.0 && spec.gain_db().is_finite()) {
            return Err(ExportError::UnsupportedCorrection {
                profile: profile.name.clone(),
                reason: format!("filter {spec:?} has non-finite or non-positive parameters"),
            });
        }
        match spec {
            FilterSpec::Peaking { .. } => Ok(()),
            FilterSpec::LowShelf { .. } => {
                if !c.shelves {
                    Err(ExportError::ShelvesUnsupported {
                        profile: profile.name.clone(),
                        filter_kind: "low shelf",
                    })
                } else {
                    Ok(())
                }
            }
            FilterSpec::HighShelf { .. } => {
                if !c.shelves {
                    Err(ExportError::ShelvesUnsupported {
                        profile: profile.name.clone(),
                        filter_kind: "high shelf",
                    })
                } else {
                    Ok(())
                }
            }
            other => Err(ExportError::UnsupportedCorrection {
                profile: profile.name.clone(),
                reason: format!(
                    "filter type {other:?} is not supported by PEQ export (only peaking, low shelf, and high shelf)"
                ),
            }),
        }
    };

    for spec in &correction.shared {
        check_spec(spec)?;
    }
    if correction.channels.is_empty() && correction.shared.len() > c.max_filters {
        return Err(ExportError::TooManyFilters {
            profile: profile.name.clone(),
            channel: "ALL".into(),
            count: correction.shared.len(),
            max: c.max_filters,
        });
    }
    for ch in &correction.channels {
        if !ch.gain_db.is_finite() || !ch.delay_ms.is_finite() || ch.delay_ms < 0.0 {
            return Err(ExportError::UnsupportedCorrection {
                profile: profile.name.clone(),
                reason: format!(
                    "channel \"{}\" has invalid trim ({} dB) or delay ({} ms)",
                    ch.name, ch.gain_db, ch.delay_ms
                ),
            });
        }
        for spec in &ch.filters {
            check_spec(spec)?;
        }
        let total = correction.shared.len() + ch.filters.len();
        if total > c.max_filters {
            return Err(ExportError::TooManyFilters {
                profile: profile.name.clone(),
                channel: ch.name.clone(),
                count: total,
                max: c.max_filters,
            });
        }
    }
    Ok(())
}

/// Turn a human channel name ("Left", "Front Left") into a safe filename stem.
pub(crate) fn safe_channel_stem(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else if ch.is_whitespace() && !out.ends_with('_') {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "Channel".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Write `content` to `path`, creating parent directories as needed.
pub(crate) fn write_text(path: &Path, content: &str) -> Result<PathBuf, ExportError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| ExportError::WriteFailed {
            path: path.to_path_buf(),
            reason: e.to_string(),
        })?;
    }
    fs::write(path, content).map_err(|e| ExportError::WriteFailed {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    Ok(path.to_path_buf())
}

/// Effective channel list for evaluation/export when a Global correction has an empty `channels` vec.
/// Expands to Left/Right stereo so no mono `ALL`/AUX0 device is invented.
pub(crate) fn effective_channels(correction: &Correction) -> Vec<ChannelCorrection> {
    if correction.channels.is_empty() {
        vec![
            ChannelCorrection {
                name: "Left".into(),
                gain_db: 0.0,
                delay_ms: 0.0,
                filters: vec![],
            },
            ChannelCorrection {
                name: "Right".into(),
                gain_db: 0.0,
                delay_ms: 0.0,
                filters: vec![],
            },
        ]
    } else {
        correction.channels.clone()
    }
}

/// Whether every channel has identical filters, trim, and delay (true for pure Global corrections).
pub(crate) fn all_channels_identical(correction: &Correction) -> bool {
    if correction.mode != ChannelMode::Global {
        return false;
    }
    let Some(first) = correction.channels.first() else {
        return true;
    };
    correction.channels.iter().all(|ch| {
        ch.filters.is_empty()
            && (ch.gain_db - first.gain_db).abs() < 1e-9
            && (ch.delay_ms - first.delay_ms).abs() < 1e-9
    })
}

/// `base.ext`, or `base-<Name>.ext` for a named curve (the name made file-safe).
pub(crate) fn named_file(base: &str, name: Option<&str>, ext: &str) -> String {
    match name {
        Some(n) => format!("{base}-{}.{ext}", safe_channel_stem(n)),
        None => format!("{base}.{ext}"),
    }
}

/// `file`, or `<Name>_file` for a named curve (the name made file-safe).
pub(crate) fn prefixed(file: &str, name: Option<&str>) -> String {
    match name {
        Some(n) => format!("{}_{file}", safe_channel_stem(n)),
        None => file.to_string(),
    }
}

/// Whether `path`'s file name equals `format!("{prefix}{expected}")` exactly.
pub(crate) fn is_file_for(path: &std::path::Path, prefix: &str, expected: &str) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.strip_prefix(prefix) == Some(expected))
}

/// Find the single curve-name prefix (`""` or `"<Name>_"`) shared by `paths` for
/// `expected_files`, so channel matching is exact even when one channel name is a
/// suffix of another (e.g. `"Left"` and `"Rear Left"`).
pub(crate) fn shared_file_prefix<'a>(paths: &'a [PathBuf], expected_files: &[String]) -> &'a str {
    let mut best_prefix: &str = "";
    let mut best_matches: usize = 0;

    let mut consider = |prefix: &'a str| {
        let matches = expected_files
            .iter()
            .filter(|exp| paths.iter().any(|p| is_file_for(p, prefix, exp)))
            .count();
        if matches > best_matches
            || (matches == best_matches && matches > 0 && prefix.len() < best_prefix.len())
        {
            best_matches = matches;
            best_prefix = prefix;
        }
    };

    consider("");
    for path in paths {
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        for exp in expected_files {
            if let Some(stem) = fname.strip_suffix(exp.as_str())
                && stem.ends_with('_')
            {
                consider(stem);
            }
        }
    }
    best_prefix
}
