//! Equalizer APO / Peace `flatfield.txt` writer and parser (included from `config.txt`).
//!
//! Format documentation:
//! https://sourceforge.net/p/equalizerapo/wiki/Configuration%20reference/
//!
//! Uses `Preamp:`, `Filter <n>: ON <PK|LSC|HSC> Fc <Hz> Hz Gain <dB> dB Q <Q>`,
//! `Channel: <id>` sections for per-channel filters/trims/delays, and `Delay: <ms> ms`.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Constraints, Correction};

use crate::format::{effective_channels, fmt_delay_ms, fmt_num, quantize_correction, write_text};
use crate::names::Label;
use crate::{ExportError, Profile};

fn apo_channel_id(name: &str, index: usize) -> String {
    match name.trim().to_ascii_lowercase().as_str() {
        "left" | "front left" | "fl" | "l" => "L".into(),
        "right" | "front right" | "fr" | "r" => "R".into(),
        "center" | "front center" | "fc" | "c" => "C".into(),
        "lfe" | "sub" | "subwoofer" => "LFE".into(),
        "rear left" | "back left" | "surround left" | "rl" => "RL".into(),
        "rear right" | "back right" | "surround right" | "rr" => "RR".into(),
        "side left" | "sl" => "SL".into(),
        "side right" | "sr" => "SR".into(),
        _ => (index + 1).to_string(),
    }
}

fn format_filter_line(idx: usize, spec: FilterSpec, constraints: &Constraints) -> Option<String> {
    if let FilterSpec::Highpass { f0, q } = spec {
        return Some(format!(
            "Filter {idx}: ON HPQ Fc {} Hz Q {}",
            fmt_num(f0, constraints.freq_decimals),
            fmt_num(q, constraints.q_decimals),
        ));
    }
    let (kind, f0, q, gain_db) = match spec {
        FilterSpec::Peaking { f0, q, gain_db } => ("PK", f0, q, gain_db),
        FilterSpec::LowShelf { f0, q, gain_db } => ("LSC", f0, q, gain_db),
        FilterSpec::HighShelf { f0, q, gain_db } => ("HSC", f0, q, gain_db),
        _ => return None,
    };
    Some(format!(
        "Filter {idx}: ON {kind} Fc {} Hz Gain {} dB Q {}",
        fmt_num(f0, constraints.freq_decimals),
        fmt_num(gain_db, constraints.gain_decimals),
        fmt_num(q, constraints.q_decimals),
    ))
}

pub(crate) fn render(
    correction: &Correction,
    profile: &Profile,
    high_pass_hz: Option<f64>,
) -> String {
    let q = quantize_correction(correction, &profile.constraints);
    let channels = effective_channels(&q);

    let mut out = String::new();
    out.push_str("# Flatfield speaker correction for Equalizer APO / Peace\n");
    out.push_str(
        "# Docs: https://sourceforge.net/p/equalizerapo/wiki/Configuration%20reference/\n",
    );
    let _ = writeln!(
        out,
        "# Sample rate: {} Hz",
        profile.constraints.sample_rate as u64
    );
    // Starts and ends on every channel, so lines above or below this file in `config.txt`
    // are never limited to one speaker by it.
    out.push_str("Channel: all\n");
    let _ = writeln!(
        out,
        "Preamp: {} dB",
        fmt_num(q.preamp_db, profile.constraints.gain_decimals)
    );

    let mut shared_idx = 0usize;
    for &spec in &q.shared {
        shared_idx += 1;
        if let Some(line) = format_filter_line(shared_idx, spec, &profile.constraints) {
            out.push_str(&line);
            out.push('\n');
        }
    }
    if let Some(hp_f0) = high_pass_hz {
        for spec in crate::high_pass_specs(hp_f0) {
            shared_idx += 1;
            if let Some(line) = format_filter_line(shared_idx, spec, &profile.constraints) {
                out.push_str(&line);
                out.push('\n');
            }
        }
    }

    for (idx, ch) in channels.iter().enumerate() {
        let has_trim = ch.gain_db.abs() > 1e-9;
        let has_delay = profile.constraints.delay && ch.delay_ms > 1e-9;
        let has_filters = !ch.filters.is_empty();
        if !has_trim && !has_delay && !has_filters {
            continue;
        }
        out.push('\n');
        let _ = writeln!(out, "Channel: {}", apo_channel_id(&ch.name, idx));
        if has_trim {
            let _ = writeln!(
                out,
                "Preamp: {} dB",
                fmt_num(ch.gain_db, profile.constraints.gain_decimals)
            );
        }
        for (i, &spec) in ch.filters.iter().enumerate() {
            if let Some(line) = format_filter_line(i + 1, spec, &profile.constraints) {
                out.push_str(&line);
                out.push('\n');
            }
        }
        if has_delay {
            let _ = writeln!(out, "Delay: {} ms", fmt_delay_ms(ch.delay_ms));
        }
    }
    out.push_str("\nChannel: all\n");

    out
}

pub(crate) fn write(
    correction: &Correction,
    profile: &Profile,
    out_dir: &Path,
    label: Label<'_>,
    high_pass_hz: Option<f64>,
) -> Result<Vec<PathBuf>, ExportError> {
    let path = out_dir.join(label.file(&["for Equalizer APO"], "txt"));
    let content = render(correction, profile, high_pass_hz);
    Ok(vec![write_text(&path, &content)?])
}

pub(crate) fn parse_filter_line(line: &str) -> Result<Option<FilterSpec>, String> {
    let (_, rest) = line
        .split_once(':')
        .ok_or_else(|| format!("malformed Filter line: '{line}'"))?;
    let tokens: Vec<&str> = rest.split_whitespace().collect();
    if tokens.is_empty() {
        return Err(format!("empty Filter line: '{line}'"));
    }
    if tokens[0].eq_ignore_ascii_case("OFF") || tokens.get(1) == Some(&"None") {
        return Ok(None);
    }
    if !tokens[0].eq_ignore_ascii_case("ON") {
        return Err(format!("expected ON/OFF in Filter line: '{line}'"));
    }
    let kind = tokens
        .get(1)
        .copied()
        .ok_or_else(|| format!("missing filter type in '{line}'"))?;

    let mut f0 = None;
    let mut gain_db = None;
    let mut q = None;
    let mut i = 2;
    while i < tokens.len() {
        match tokens[i] {
            "Fc" => {
                let val = tokens
                    .get(i + 1)
                    .ok_or_else(|| format!("missing Fc value in '{line}'"))?
                    .parse::<f64>()
                    .map_err(|_| format!("invalid Fc number in '{line}'"))?;
                f0 = Some(val);
                i += 2;
            }
            "Gain" => {
                let val = tokens
                    .get(i + 1)
                    .ok_or_else(|| format!("missing Gain value in '{line}'"))?
                    .parse::<f64>()
                    .map_err(|_| format!("invalid Gain number in '{line}'"))?;
                gain_db = Some(val);
                i += 2;
            }
            "Q" => {
                let val = tokens
                    .get(i + 1)
                    .ok_or_else(|| format!("missing Q value in '{line}'"))?
                    .parse::<f64>()
                    .map_err(|_| format!("invalid Q number in '{line}'"))?;
                q = Some(val);
                i += 2;
            }
            _ => i += 1,
        }
    }
    let f0 = f0.ok_or_else(|| format!("missing Fc in '{line}'"))?;

    let spec = match kind.to_ascii_uppercase().as_str() {
        "HPQ" => {
            let q = q.ok_or_else(|| format!("missing Q in '{line}'"))?;
            FilterSpec::Highpass { f0, q }
        }
        "HP" => FilterSpec::Highpass {
            f0,
            q: q.unwrap_or(std::f64::consts::FRAC_1_SQRT_2),
        },
        "PK" | "PEQ" => {
            let gain_db = gain_db.ok_or_else(|| format!("missing Gain in '{line}'"))?;
            let q = q.ok_or_else(|| format!("missing Q in '{line}'"))?;
            FilterSpec::Peaking { f0, q, gain_db }
        }
        "LSC" | "LSQ" | "LS" => {
            let gain_db = gain_db.ok_or_else(|| format!("missing Gain in '{line}'"))?;
            let q = q.ok_or_else(|| format!("missing Q in '{line}'"))?;
            FilterSpec::LowShelf { f0, q, gain_db }
        }
        "HSC" | "HSQ" | "HS" => {
            let gain_db = gain_db.ok_or_else(|| format!("missing Gain in '{line}'"))?;
            let q = q.ok_or_else(|| format!("missing Q in '{line}'"))?;
            FilterSpec::HighShelf { f0, q, gain_db }
        }
        other => return Err(format!("unsupported filter type '{other}' in '{line}'")),
    };
    Ok(Some(spec))
}

fn match_apo_channel(token: &str, expected_channel_names: &[String]) -> Option<usize> {
    let want = token.trim().to_ascii_uppercase();
    for (idx, name) in expected_channel_names.iter().enumerate() {
        if apo_channel_id(name, idx).eq_ignore_ascii_case(&want) || name.eq_ignore_ascii_case(&want)
        {
            return Some(idx);
        }
    }
    if let Ok(one_based) = want.parse::<usize>()
        && one_based >= 1
        && one_based <= expected_channel_names.len()
    {
        return Some(one_based - 1);
    }
    None
}

/// Parse an Equalizer APO `config.txt` back into a [`Correction`] for round-trip verification.
pub(crate) fn parse(
    path: &Path,
    expected_channel_names: &[String],
) -> Result<Correction, ExportError> {
    let text = fs::read_to_string(path).map_err(|e| ExportError::ReadFailed {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    let err = |reason: String| ExportError::ParseFailed {
        format: "Equalizer APO config.txt".into(),
        path: path.to_path_buf(),
        reason,
    };

    let mut preamp_db = 0.0;
    let mut shared = Vec::new();
    let mut channels: Vec<ChannelCorrection> = expected_channel_names
        .iter()
        .map(|name| ChannelCorrection {
            name: name.clone(),
            gain_db: 0.0,
            delay_ms: 0.0,
            filters: vec![],
        })
        .collect();
    if channels.is_empty() {
        channels.push(ChannelCorrection {
            name: "ALL".into(),
            gain_db: 0.0,
            delay_ms: 0.0,
            filters: vec![],
        });
    }

    let mut active_channels: Option<Vec<usize>> = None;

    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("Channel:") {
            let ids: Vec<&str> = rest.split_whitespace().collect();
            if ids.len() == 1 && ids[0].eq_ignore_ascii_case("all") {
                active_channels = None;
            } else {
                let mut indices = Vec::new();
                for id in ids {
                    let idx = match_apo_channel(id, expected_channel_names)
                        .ok_or_else(|| err(format!("unknown Channel '{id}'")))?;
                    indices.push(idx);
                }
                active_channels = Some(indices);
            }
        } else if let Some(rest) = line.strip_prefix("Preamp:") {
            let num_str = rest
                .split_whitespace()
                .next()
                .ok_or_else(|| err(format!("missing Preamp value in '{line}'")))?;
            let val = num_str
                .parse::<f64>()
                .map_err(|_| err(format!("invalid Preamp number '{num_str}'")))?;
            match &active_channels {
                None => preamp_db += val,
                Some(indices) => {
                    for &idx in indices {
                        channels[idx].gain_db += val;
                    }
                }
            }
        } else if let Some(rest) = line.strip_prefix("Delay:") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            let val = parts
                .first()
                .ok_or_else(|| err(format!("missing Delay value in '{line}'")))?
                .parse::<f64>()
                .map_err(|_| err(format!("invalid Delay number in '{line}'")))?;
            let unit = parts.get(1).copied().unwrap_or("ms");
            if !unit.eq_ignore_ascii_case("ms") {
                return Err(err(format!("unsupported Delay unit '{unit}'")));
            }
            match &active_channels {
                None => {
                    for ch in &mut channels {
                        ch.delay_ms += val;
                    }
                }
                Some(indices) => {
                    for &idx in indices {
                        channels[idx].delay_ms += val;
                    }
                }
            }
        } else if line.starts_with("Filter") {
            if let Some(spec) = parse_filter_line(line).map_err(err)? {
                match &active_channels {
                    None => shared.push(spec),
                    Some(indices) => {
                        for &idx in indices {
                            channels[idx].filters.push(spec);
                        }
                    }
                }
            }
        } else {
            return Err(err(format!("unexpected directive: '{line}'")));
        }
    }

    let has_per_channel = channels.iter().any(|c| !c.filters.is_empty());
    let mode = if !has_per_channel {
        ChannelMode::Global
    } else if shared.is_empty() {
        ChannelMode::PerChannel
    } else {
        ChannelMode::GlobalResidual
    };

    Ok(Correction {
        mode,
        preamp_db,
        shared,
        channels,
    })
}
