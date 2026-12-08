//! Generic PEQ filter text writer and parser (REW Generic equaliser compatible).
//!
//! Format documentation:
//! https://www.roomeqwizard.com/help/help_en-GB/html/eqfilters.html
//!
//! Emits one file per speaker ("… – left speaker, EQ filter list.txt") in per-channel /
//! linked / residual modes, or one "… – same EQ both speakers, EQ filter list.txt" in
//! Global mode (SPEC §7.5.1). Uses `Preamp:` for the
//! combined clip-safe preamp + channel level trim and `Filter <n>: ON <PK|LSQ|HSQ> Fc ... Hz
//! Gain ... dB Q ...` lines.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Constraints, Correction};

use crate::equalizer_apo::parse_filter_line;
use crate::format::{
    all_channels_identical, effective_channels, fmt_delay_ms, fmt_num, quantize_correction,
    write_text,
};
use crate::names::{Label, is_one_same_eq_file, speaker_file, speaker_variant};
use crate::{ExportError, Profile};

/// What these files are, as their names say it.
const KIND: &str = "EQ filter list";

fn format_rew_filter(idx: usize, spec: FilterSpec, constraints: &Constraints) -> Option<String> {
    if let FilterSpec::Highpass { f0, q } = spec {
        return Some(format!(
            "Filter {idx}: ON HPQ Fc {} Hz Q {}",
            fmt_num(f0, constraints.freq_decimals),
            fmt_num(q, constraints.q_decimals),
        ));
    }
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
    high_pass_hz: Option<f64>,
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
    let mut idx = 0usize;
    for &spec in filters {
        idx += 1;
        if let Some(line) = format_rew_filter(idx, spec, &profile.constraints) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    if let Some(hp_f0) = high_pass_hz {
        for spec in crate::high_pass_specs(hp_f0) {
            idx += 1;
            if let Some(line) = format_rew_filter(idx, spec, &profile.constraints) {
                out.push_str(&line);
                out.push('\n');
            }
        }
    }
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

    if all_channels_identical(&q) {
        let first_gain = channels.first().map(|c| c.gain_db).unwrap_or(0.0);
        let first_delay = channels.first().map(|c| c.delay_ms).unwrap_or(0.0);
        let content = render_channel_file(
            "all speakers",
            q.preamp_db + first_gain,
            first_delay,
            &q.shared,
            high_pass_hz,
            profile,
        );
        let label = Label {
            same_eq: channels.len() > 1,
            ..label
        };
        let path = out_dir.join(label.file(&[KIND], "txt"));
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
            high_pass_hz,
            profile,
        );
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

/// Parse one same-EQ or per-speaker Generic PEQ files back into a [`Correction`] for round-trip verification.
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

    if is_one_same_eq_file(paths) {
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

    let speakers = expected_channel_names.len();
    let mut channels = Vec::with_capacity(speakers);
    for ch_name in expected_channel_names {
        let path =
            speaker_file(paths, ch_name, speakers).ok_or_else(|| ExportError::ParseFailed {
                format: "Generic PEQ text".into(),
                path: PathBuf::new(),
                reason: format!("missing the file for channel '{ch_name}'"),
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
