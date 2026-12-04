//! Generic PEQ filter text writer and parser (REW Generic equaliser compatible).
//!
//! Format documentation:
//! https://www.roomeqwizard.com/help/help_en-GB/html/eqfilters.html
//!
//! Emits one file per channel (`Left_peq.txt`, `Right_peq.txt`) in per-channel / linked /
//! residual modes, or `ALL_peq.txt` in Global mode (SPEC §7.5.1). Uses `Preamp:` for the
//! combined clip-safe preamp + channel level trim and `Filter <n>: ON <PK|LSQ|HSQ> Fc ... Hz
//! Gain ... dB Q ...` lines.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Constraints, Correction};

use crate::equalizer_apo::parse_filter_line;
use crate::format::{
    all_channels_identical, effective_channels, fmt_delay_ms, fmt_num, is_file_for, prefixed,
    quantize_correction, safe_channel_stem, shared_file_prefix, write_text,
};
use crate::{ExportError, Profile};

fn format_rew_filter(idx: usize, spec: FilterSpec, constraints: &Constraints) -> Option<String> {
    let (kind, f0, q, gain_db) = match spec {
        FilterSpec::Peaking { f0, q, gain_db } => ("PK", f0, q, gain_db),
        FilterSpec::LowShelf { f0, q, gain_db } => ("LSQ", f0, q, gain_db),
        FilterSpec::HighShelf { f0, q, gain_db } => ("HSQ", f0, q, gain_db),
        _ => return None,
    };
    Some(format!(
        "Filter {idx}: ON {kind} Fc {} Hz Gain {} dB Q {}",
        fmt_num(f0, constraints.freq_decimals),
        fmt_num(gain_db, constraints.gain_decimals),
        fmt_num(q, constraints.q_decimals),
    ))
}

fn render_channel_file(
    channel_label: &str,
    total_preamp_db: f64,
    delay_ms: f64,
    filters: &[FilterSpec],
    profile: &Profile,
) -> String {
    let mut out = String::new();
    out.push_str("# Flatfield Generic PEQ Export (REW-compatible)\n");
    out.push_str("# Docs: https://www.roomeqwizard.com/help/help_en-GB/html/eqfilters.html\n");
    let _ = writeln!(out, "# Channel: {channel_label}");
    let _ = writeln!(
        out,
        "# Sample rate: {} Hz",
        profile.constraints.sample_rate as u64
    );
    if delay_ms > 1e-9 {
        let _ = writeln!(
            out,
            "# Note: channel delay ({} ms) is not supported by Generic PEQ text.",
            fmt_delay_ms(delay_ms)
        );
    }
    let _ = writeln!(
        out,
        "Preamp: {} dB",
        fmt_num(total_preamp_db, profile.constraints.gain_decimals)
    );
    for (i, &spec) in filters.iter().enumerate() {
        if let Some(line) = format_rew_filter(i + 1, spec, &profile.constraints) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

pub(crate) fn write(
    correction: &Correction,
    profile: &Profile,
    out_dir: &Path,
    name: Option<&str>,
) -> Result<Vec<PathBuf>, ExportError> {
    let q = quantize_correction(correction, &profile.constraints);
    let channels = effective_channels(&q);

    if all_channels_identical(&q) {
        let first_gain = channels.first().map(|c| c.gain_db).unwrap_or(0.0);
        let first_delay = channels.first().map(|c| c.delay_ms).unwrap_or(0.0);
        let content = render_channel_file(
            "ALL",
            q.preamp_db + first_gain,
            first_delay,
            &q.shared,
            profile,
        );
        let path = out_dir.join(prefixed("ALL_peq.txt", name));
        return Ok(vec![write_text(&path, &content)?]);
    }

    let mut written = Vec::with_capacity(channels.len());
    for (idx, ch) in channels.iter().enumerate() {
        let filters = q.filters_for(idx);
        let content = render_channel_file(
            &ch.name,
            q.preamp_db + ch.gain_db,
            ch.delay_ms,
            &filters,
            profile,
        );
        let filename = prefixed(&format!("{}_peq.txt", safe_channel_stem(&ch.name)), name);
        written.push(write_text(&out_dir.join(filename), &content)?);
    }
    Ok(written)
}

fn parse_one_file(path: &Path) -> Result<(f64, Vec<FilterSpec>), ExportError> {
    let text = fs::read_to_string(path).map_err(|e| ExportError::ReadFailed {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    let err = |reason: String| ExportError::ParseFailed {
        format: "Generic PEQ text".into(),
        path: path.to_path_buf(),
        reason,
    };

    let mut preamp_db = 0.0;
    let mut filters = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("Preamp:") {
            let tok = rest
                .split_whitespace()
                .next()
                .ok_or_else(|| err(format!("missing Preamp value in '{line}'")))?;
            preamp_db += tok
                .parse::<f64>()
                .map_err(|_| err(format!("invalid Preamp number '{tok}'")))?;
        } else if line.starts_with("Filter")
            && let Some(spec) = parse_filter_line(line).map_err(err)?
        {
            filters.push(spec);
        }
    }
    Ok((preamp_db, filters))
}

/// Parse one (`ALL_peq.txt`) or per-channel (`<Channel>_peq.txt`) Generic PEQ files back into a
/// [`Correction`] for round-trip verification.
pub(crate) fn parse(
    paths: &[PathBuf],
    expected_channel_names: &[String],
) -> Result<Correction, ExportError> {
    if paths.is_empty() {
        return Err(ExportError::ParseFailed {
            format: "Generic PEQ text".into(),
            path: PathBuf::new(),
            reason: "no PEQ files supplied".into(),
        });
    }

    if paths.len() == 1
        && paths[0]
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.replace(crate::ONE_EQ_SUFFIX, ""))
            .is_some_and(|n| n == "ALL_peq.txt" || n.ends_with("_ALL_peq.txt"))
    {
        let (preamp_db, filters) = parse_one_file(&paths[0])?;
        let channels = expected_channel_names
            .iter()
            .map(|name| ChannelCorrection {
                name: name.clone(),
                gain_db: 0.0,
                delay_ms: 0.0,
                filters: vec![],
            })
            .collect();
        return Ok(Correction {
            mode: ChannelMode::Global,
            preamp_db,
            shared: filters,
            channels,
        });
    }

    let expected_files: Vec<String> = expected_channel_names
        .iter()
        .map(|ch_name| format!("{}_peq.txt", safe_channel_stem(ch_name)))
        .collect();
    let prefix = shared_file_prefix(paths, &expected_files);

    let mut channels = Vec::with_capacity(expected_channel_names.len());
    for (ch_name, expected_file) in expected_channel_names.iter().zip(&expected_files) {
        let path = paths
            .iter()
            .find(|p| is_file_for(p, prefix, expected_file))
            .ok_or_else(|| ExportError::ParseFailed {
                format: "Generic PEQ text".into(),
                path: PathBuf::from(expected_file),
                reason: format!("missing file '{expected_file}' for channel '{ch_name}'"),
            })?;
        let (gain_db, filters) = parse_one_file(path)?;
        channels.push(ChannelCorrection {
            name: ch_name.clone(),
            gain_db,
            delay_ms: 0.0,
            filters,
        });
    }

    Ok(Correction {
        mode: ChannelMode::PerChannel,
        preamp_db: 0.0,
        shared: vec![],
        channels,
    })
}
