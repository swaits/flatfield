//! CamillaDSP YAML writer and parser.
//!
//! Format documentation:
//! https://github.com/HEnquist/camilladsp#configuration
//!
//! Requires CamillaDSP v4 or newer.
//!
//! Emits a complete CamillaDSP v4 YAML configuration with `devices`, `filters`
//! (`Biquad` `Peaking`/`Lowshelf`/`Highshelf` using `q`, `Gain` with `scale: dB`,
//! `Delay` with `unit: ms` and `subsample: true`), and per-channel `pipeline` steps.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Constraints, Correction};

use crate::format::{
    all_channels_identical, effective_channels, fmt_delay_ms, fmt_num, quantize_correction,
    write_text,
};
use crate::names::Label;
use crate::{ExportError, Profile};

/// The configuration's `title`, which CamillaDSP's tools show.
pub(crate) fn title_line(title: &str) -> String {
    format!(
        "title: \"{}\"\n",
        title.replace('\\', "\\\\").replace('"', "\\\"")
    )
}

fn write_biquad_filter(out: &mut String, name: &str, spec: FilterSpec, constraints: &Constraints) {
    let (kind, f0, q, gain_db) = match spec {
        FilterSpec::Peaking { f0, q, gain_db } => ("Peaking", f0, q, Some(gain_db)),
        FilterSpec::LowShelf { f0, q, gain_db } => ("Lowshelf", f0, q, Some(gain_db)),
        FilterSpec::HighShelf { f0, q, gain_db } => ("Highshelf", f0, q, Some(gain_db)),
        FilterSpec::Highpass { f0, q } => ("Highpass", f0, q, None),
        _ => return,
    };
    let _ = writeln!(out, "  {name}:");
    out.push_str("    type: Biquad\n");
    out.push_str("    parameters:\n");
    let _ = writeln!(out, "      type: {kind}");
    let _ = writeln!(
        out,
        "      freq: {}",
        fmt_num(f0, constraints.freq_decimals)
    );
    if let Some(gain_db) = gain_db {
        let _ = writeln!(
            out,
            "      gain: {}",
            fmt_num(gain_db, constraints.gain_decimals)
        );
    }
    let _ = writeln!(out, "      q: {}", fmt_num(q, constraints.q_decimals));
}

fn write_gain_filter(out: &mut String, name: &str, gain_db: f64, constraints: &Constraints) {
    let _ = writeln!(out, "  {name}:");
    out.push_str("    type: Gain\n");
    out.push_str("    parameters:\n");
    let _ = writeln!(
        out,
        "      gain: {}",
        fmt_num(gain_db, constraints.gain_decimals)
    );
    out.push_str("      scale: dB\n");
}

fn write_delay_filter(out: &mut String, name: &str, delay_ms: f64) {
    let _ = writeln!(out, "  {name}:");
    out.push_str("    type: Delay\n");
    out.push_str("    parameters:\n");
    let _ = writeln!(out, "      delay: {}", fmt_delay_ms(delay_ms));
    out.push_str("      unit: ms\n");
    out.push_str("      subsample: true\n");
}

pub(crate) fn render(
    correction: &Correction,
    profile: &Profile,
    high_pass_hz: Option<f64>,
) -> String {
    let q = quantize_correction(correction, &profile.constraints);
    let channels = effective_channels(&q);
    let ch_count = channels.len();

    let mut out = String::new();
    out.push_str("# Flatfield speaker correction for CamillaDSP\n");
    out.push_str("# Docs: https://github.com/HEnquist/camilladsp#configuration\n");
    out.push_str("# Update the capture and playback devices below to match your audio hardware.\n");
    out.push_str("---\n");
    out.push_str("devices:\n");
    let _ = writeln!(
        out,
        "  samplerate: {}",
        profile.constraints.sample_rate as u64
    );
    out.push_str("  chunksize: 1024\n");
    out.push_str("  capture:\n");
    out.push_str("    type: Alsa\n");
    let _ = writeln!(out, "    channels: {ch_count}");
    out.push_str("    device: \"hw:Loopback,1,0\"\n");
    out.push_str("    format: S32_LE\n");
    out.push_str("  playback:\n");
    out.push_str("    type: Alsa\n");
    let _ = writeln!(out, "    channels: {ch_count}");
    out.push_str("    device: \"hw:0,0\"\n");
    out.push_str("    format: S32_LE\n");
    out.push('\n');

    out.push_str("filters:\n");
    let mut global_names: Vec<String> = Vec::new();

    write_gain_filter(&mut out, "preamp", q.preamp_db, &profile.constraints);
    global_names.push("preamp".into());

    for (i, &spec) in q.shared.iter().enumerate() {
        let name = format!("shared_{}", i + 1);
        write_biquad_filter(&mut out, &name, spec, &profile.constraints);
        global_names.push(name);
    }

    if let Some(hp_f0) = high_pass_hz {
        for (i, spec) in crate::high_pass_specs(hp_f0).into_iter().enumerate() {
            let name = format!("highpass_{}", i + 1);
            write_biquad_filter(&mut out, &name, spec, &profile.constraints);
            global_names.push(name);
        }
    }

    let mut per_ch_names: Vec<Vec<String>> = vec![Vec::new(); ch_count];
    if !all_channels_identical(&q) {
        for (ch_idx, ch) in channels.iter().enumerate() {
            for (i, &spec) in ch.filters.iter().enumerate() {
                let name = format!("ch{ch_idx}_eq_{}", i + 1);
                write_biquad_filter(&mut out, &name, spec, &profile.constraints);
                per_ch_names[ch_idx].push(name);
            }
            if ch.gain_db.abs() > 1e-9 {
                let name = format!("ch{ch_idx}_trim");
                write_gain_filter(&mut out, &name, ch.gain_db, &profile.constraints);
                per_ch_names[ch_idx].push(name);
            }
            if profile.constraints.delay && ch.delay_ms > 1e-9 {
                let name = format!("ch{ch_idx}_delay");
                write_delay_filter(&mut out, &name, ch.delay_ms);
                per_ch_names[ch_idx].push(name);
            }
        }
    } else if let Some(first) = channels.first() {
        if first.gain_db.abs() > 1e-9 {
            write_gain_filter(&mut out, "global_trim", first.gain_db, &profile.constraints);
            global_names.push("global_trim".into());
        }
        if profile.constraints.delay && first.delay_ms > 1e-9 {
            write_delay_filter(&mut out, "global_delay", first.delay_ms);
            global_names.push("global_delay".into());
        }
    }

    out.push('\n');
    out.push_str("pipeline:\n");
    if !global_names.is_empty() {
        let all_idx: Vec<String> = (0..ch_count).map(|i| i.to_string()).collect();
        out.push_str("  - type: Filter\n");
        let _ = writeln!(out, "    channels: [{}]", all_idx.join(", "));
        out.push_str("    names:\n");
        for name in &global_names {
            let _ = writeln!(out, "      - {name}");
        }
    }
    for (ch_idx, names) in per_ch_names.iter().enumerate() {
        if names.is_empty() {
            continue;
        }
        out.push_str("  - type: Filter\n");
        let _ = writeln!(out, "    channels: [{ch_idx}]");
        out.push_str("    names:\n");
        for name in names {
            let _ = writeln!(out, "      - {name}");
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
    let path = out_dir.join(label.file(&["for CamillaDSP"], "yml"));
    let mut content = render(correction, profile, high_pass_hz);
    if let Some(shown) = label.shown() {
        content = content.replacen("---\n", &format!("---\n{}", title_line(&shown)), 1);
    }
    Ok(vec![write_text(&path, &content)?])
}

#[derive(Debug)]
enum ParsedFilter {
    Biquad(FilterSpec),
    Gain(f64),
    DelayMs(f64),
}

#[derive(Debug, Default)]
struct RawFilterDef {
    kind: String,
    params: HashMap<String, String>,
}

#[derive(Debug, Default)]
struct RawPipelineStep {
    kind: String,
    channels: Vec<usize>,
    names: Vec<String>,
}

fn finish_filter(name: &str, raw: RawFilterDef, path: &Path) -> Result<ParsedFilter, ExportError> {
    let err = |reason: String| ExportError::ParseFailed {
        format: "CamillaDSP YAML".into(),
        path: path.to_path_buf(),
        reason,
    };
    let get_f64 = |key: &str| -> Result<f64, ExportError> {
        raw.params
            .get(key)
            .ok_or_else(|| err(format!("filter '{name}' missing parameter '{key}'")))?
            .parse::<f64>()
            .map_err(|_| err(format!("filter '{name}' has invalid number for '{key}'")))
    };
    match raw.kind.as_str() {
        "Biquad" => {
            let btype = raw
                .params
                .get("type")
                .ok_or_else(|| err(format!("Biquad filter '{name}' missing parameters.type")))?;
            let f0 = get_f64("freq")?;
            let q = get_f64("q")?;
            let spec = match btype.as_str() {
                "Peaking" => FilterSpec::Peaking {
                    f0,
                    q,
                    gain_db: get_f64("gain")?,
                },
                "Lowshelf" => FilterSpec::LowShelf {
                    f0,
                    q,
                    gain_db: get_f64("gain")?,
                },
                "Highshelf" => FilterSpec::HighShelf {
                    f0,
                    q,
                    gain_db: get_f64("gain")?,
                },
                "Highpass" => FilterSpec::Highpass { f0, q },
                other => {
                    return Err(err(format!(
                        "unsupported CamillaDSP Biquad type '{other}' in '{name}'"
                    )));
                }
            };
            Ok(ParsedFilter::Biquad(spec))
        }
        "Gain" => {
            let gain = get_f64("gain")?;
            let scale = raw.params.get("scale").map(String::as_str).unwrap_or("dB");
            if scale != "dB" {
                return Err(err(format!("unsupported Gain scale '{scale}' in '{name}'")));
            }
            Ok(ParsedFilter::Gain(gain))
        }
        "Delay" => {
            let delay = get_f64("delay")?;
            let unit = raw.params.get("unit").map(String::as_str).unwrap_or("ms");
            if unit != "ms" {
                return Err(err(format!("unsupported Delay unit '{unit}' in '{name}'")));
            }
            Ok(ParsedFilter::DelayMs(delay))
        }
        other => Err(err(format!(
            "unsupported CamillaDSP filter type '{other}' in '{name}'"
        ))),
    }
}

/// Parse a CamillaDSP YAML config back into a [`Correction`] for round-trip verification.
pub(crate) fn parse(
    path: &Path,
    expected_channel_names: &[String],
) -> Result<Correction, ExportError> {
    let text = fs::read_to_string(path).map_err(|e| ExportError::ReadFailed {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    let err = |reason: String| ExportError::ParseFailed {
        format: "CamillaDSP YAML".into(),
        path: path.to_path_buf(),
        reason,
    };

    #[derive(PartialEq)]
    enum TopSection {
        Other,
        Filters,
        Pipeline,
    }

    let mut top = TopSection::Other;
    let mut filters: HashMap<String, ParsedFilter> = HashMap::new();
    let mut cur_filter: Option<(String, RawFilterDef)> = None;
    let mut in_params = false;

    let mut steps: Vec<RawPipelineStep> = Vec::new();
    let mut cur_step: Option<RawPipelineStep> = None;
    let mut in_names = false;

    for raw_line in text.lines() {
        let stripped = raw_line.split('#').next().unwrap_or("");
        let trimmed = stripped.trim();
        if trimmed.is_empty() || trimmed == "---" {
            continue;
        }
        let indent = stripped.len() - stripped.trim_start().len();

        if indent == 0 {
            if let Some((name, def)) = cur_filter.take() {
                filters.insert(name.clone(), finish_filter(&name, def, path)?);
            }
            if let Some(step) = cur_step.take() {
                steps.push(step);
            }
            in_params = false;
            in_names = false;
            top = match trimmed {
                "filters:" => TopSection::Filters,
                "pipeline:" => TopSection::Pipeline,
                _ => TopSection::Other,
            };
            continue;
        }

        match top {
            TopSection::Filters => {
                if indent == 2 && trimmed.ends_with(':') {
                    if let Some((name, def)) = cur_filter.take() {
                        filters.insert(name.clone(), finish_filter(&name, def, path)?);
                    }
                    in_params = false;
                    let name = trimmed.trim_end_matches(':').trim().to_string();
                    cur_filter = Some((name, RawFilterDef::default()));
                } else if indent == 4 {
                    if trimmed == "parameters:" {
                        in_params = true;
                    } else if let Some((k, v)) = trimmed.split_once(':') {
                        in_params = false;
                        if k.trim() == "type"
                            && let Some((_, def)) = cur_filter.as_mut()
                        {
                            def.kind = v.trim().trim_matches('"').to_string();
                        }
                    }
                } else if indent >= 6
                    && in_params
                    && let Some((k, v)) = trimmed.split_once(':')
                    && let Some((_, def)) = cur_filter.as_mut()
                {
                    def.params
                        .insert(k.trim().to_string(), v.trim().trim_matches('"').to_string());
                }
            }
            TopSection::Pipeline => {
                if indent == 2 && trimmed.starts_with("- ") {
                    if let Some(step) = cur_step.take() {
                        steps.push(step);
                    }
                    in_names = false;
                    let mut step = RawPipelineStep::default();
                    let after_dash = trimmed.trim_start_matches("- ").trim();
                    if let Some((k, v)) = after_dash.split_once(':')
                        && k.trim() == "type"
                    {
                        step.kind = v.trim().to_string();
                    }
                    cur_step = Some(step);
                } else if indent == 4 {
                    if trimmed == "names:" {
                        in_names = true;
                    } else if let Some((k, v)) = trimmed.split_once(':') {
                        in_names = false;
                        let key = k.trim();
                        let val = v.trim();
                        if let Some(step) = cur_step.as_mut() {
                            if key == "channels" {
                                let inner = val.trim_start_matches('[').trim_end_matches(']');
                                for tok in inner.split(',') {
                                    let tok = tok.trim();
                                    if !tok.is_empty() {
                                        let idx = tok.parse::<usize>().map_err(|_| {
                                            err(format!("invalid channel index '{tok}'"))
                                        })?;
                                        step.channels.push(idx);
                                    }
                                }
                            } else if key == "channel" {
                                let idx = val
                                    .parse::<usize>()
                                    .map_err(|_| err(format!("invalid channel index '{val}'")))?;
                                step.channels.push(idx);
                            }
                        }
                    }
                } else if indent >= 6
                    && in_names
                    && trimmed.starts_with("- ")
                    && let Some(step) = cur_step.as_mut()
                {
                    step.names.push(
                        trimmed
                            .trim_start_matches("- ")
                            .trim()
                            .trim_matches('"')
                            .to_string(),
                    );
                }
            }
            TopSection::Other => {}
        }
    }

    if let Some((name, def)) = cur_filter.take() {
        filters.insert(name.clone(), finish_filter(&name, def, path)?);
    }
    if let Some(step) = cur_step.take() {
        steps.push(step);
    }

    if steps.is_empty() {
        return Err(err("no pipeline steps found".into()));
    }

    let max_ch_from_pipeline = steps
        .iter()
        .flat_map(|s| s.channels.iter().copied())
        .max()
        .map(|m| m + 1)
        .unwrap_or(0);
    let ch_count = expected_channel_names
        .len()
        .max(max_ch_from_pipeline)
        .max(1);

    let mut channels: Vec<ChannelCorrection> = (0..ch_count)
        .map(|i| ChannelCorrection {
            name: expected_channel_names
                .get(i)
                .cloned()
                .unwrap_or_else(|| format!("Channel {}", i + 1)),
            gain_db: 0.0,
            delay_ms: 0.0,
            filters: vec![],
        })
        .collect();

    for step in steps {
        if step.kind != "Filter" {
            continue;
        }
        let target_channels: Vec<usize> = if step.channels.is_empty() {
            (0..ch_count).collect()
        } else {
            step.channels
        };
        for filter_name in &step.names {
            let def = filters.get(filter_name).ok_or_else(|| {
                err(format!(
                    "pipeline references unknown filter '{filter_name}'"
                ))
            })?;
            for &ch_idx in &target_channels {
                if ch_idx >= channels.len() {
                    return Err(err(format!("pipeline channel index {ch_idx} out of range")));
                }
                match def {
                    ParsedFilter::Biquad(spec) => channels[ch_idx].filters.push(*spec),
                    ParsedFilter::Gain(g) => channels[ch_idx].gain_db += *g,
                    ParsedFilter::DelayMs(d) => channels[ch_idx].delay_ms += *d,
                }
            }
        }
    }

    Ok(Correction {
        mode: ChannelMode::PerChannel,
        preamp_db: 0.0,
        shared: vec![],
        channels,
    })
}
