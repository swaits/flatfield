//! PipeWire `libpipewire-module-filter-chain` `.conf` writer and parser.
//!
//! Format documentation:
//! https://docs.pipewire.org/page_module_filter_chain.html
//!
//! Uses only PipeWire's built-in DSP nodes:
//! - `mixer` (`"Gain 1"` linear amplitude) for clip-safe preamp and per-channel level trim
//! - `bq_peaking`, `bq_lowshelf`, `bq_highshelf` (`"Freq"`, `"Q"`, `"Gain"`) for PEQ
//! - `bq_highpass` (`"Freq"`, `"Q"`) for the optional 4th-order Butterworth high-pass
//! - `delay` (`config."max-delay"`, `control."Delay (s)"`) for per-channel time alignment
//! - `copy` as a passthrough node if a channel has no active processing

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Constraints, Correction};

use crate::format::{
    effective_channels, fmt_num, quantize_correction, safe_channel_stem, write_text,
};
use crate::names::Label;
use crate::{ExportError, Profile};

/// PipeWire standard channel position token for a plain channel name.
fn pw_position(name: &str, index: usize) -> String {
    match name.trim().to_ascii_lowercase().as_str() {
        "left" | "front left" | "fl" | "l" => "FL".into(),
        "right" | "front right" | "fr" | "r" => "FR".into(),
        "center" | "front center" | "fc" | "c" => "FC".into(),
        "lfe" | "sub" | "subwoofer" => "LFE".into(),
        "rear left" | "back left" | "surround left" | "rl" => "RL".into(),
        "rear right" | "back right" | "surround right" | "rr" => "RR".into(),
        "side left" | "sl" => "SL".into(),
        "side right" | "sr" => "SR".into(),
        _ => format!("AUX{index}"),
    }
}

struct NodeSpec {
    name: String,
    label: &'static str,
    input_port: &'static str,
    output_port: &'static str,
    config: Vec<(&'static str, String)>,
    control: Vec<(&'static str, String)>,
}

fn build_chain_nodes(
    prefix: &str,
    total_gain_db: f64,
    filters: &[FilterSpec],
    high_pass_hz: Option<f64>,
    delay_ms: f64,
    constraints: &Constraints,
) -> Vec<NodeSpec> {
    let mut nodes = Vec::new();

    if total_gain_db.abs() > 1e-9 {
        let linear = 10f64.powf(total_gain_db / 20.0);
        nodes.push(NodeSpec {
            name: format!("{prefix}_preamp"),
            label: "mixer",
            input_port: "In 1",
            output_port: "Out",
            config: vec![],
            control: vec![("Gain 1", format!("{linear:.6}"))],
        });
    }

    for (idx, spec) in filters.iter().enumerate() {
        let (label, f0, q, gain_db) = match *spec {
            FilterSpec::Peaking { f0, q, gain_db } => ("bq_peaking", f0, q, gain_db),
            FilterSpec::LowShelf { f0, q, gain_db } => ("bq_lowshelf", f0, q, gain_db),
            FilterSpec::HighShelf { f0, q, gain_db } => ("bq_highshelf", f0, q, gain_db),
            _ => continue,
        };
        nodes.push(NodeSpec {
            name: format!("{prefix}_eq_{}", idx + 1),
            label,
            input_port: "In",
            output_port: "Out",
            config: vec![],
            control: vec![
                ("Freq", fmt_num(f0, constraints.freq_decimals)),
                ("Q", fmt_num(q, constraints.q_decimals)),
                ("Gain", fmt_num(gain_db, constraints.gain_decimals)),
            ],
        });
    }

    if let Some(hp_f0) = high_pass_hz {
        for (idx, spec) in crate::high_pass_specs(hp_f0).into_iter().enumerate() {
            let (f0, q) = spec.f0_q();
            nodes.push(NodeSpec {
                name: format!("{prefix}_hp_{}", idx + 1),
                label: "bq_highpass",
                input_port: "In",
                output_port: "Out",
                config: vec![],
                control: vec![
                    ("Freq", fmt_num(f0, constraints.freq_decimals)),
                    ("Q", fmt_num(q, constraints.q_decimals)),
                ],
            });
        }
    }

    if constraints.delay && delay_ms > 1e-9 {
        let delay_s = delay_ms / 1000.0;
        let max_delay_s = (delay_s * 2.0).max(1.0);
        nodes.push(NodeSpec {
            name: format!("{prefix}_delay"),
            label: "delay",
            input_port: "In",
            output_port: "Out",
            config: vec![("max-delay", format!("{max_delay_s:.3}"))],
            control: vec![("Delay (s)", format!("{delay_s:.6}"))],
        });
    }

    if nodes.is_empty() {
        nodes.push(NodeSpec {
            name: format!("{prefix}_pass"),
            label: "copy",
            input_port: "In",
            output_port: "Out",
            config: vec![],
            control: vec![],
        });
    }

    nodes
}

fn render_node(out: &mut String, node: &NodeSpec) {
    out.push_str("                    {\n");
    out.push_str("                        type = builtin\n");
    let _ = writeln!(out, "                        name = {}", node.name);
    let _ = writeln!(out, "                        label = {}", node.label);
    if !node.config.is_empty() {
        out.push_str("                        config = {\n");
        for (k, v) in &node.config {
            let _ = writeln!(out, "                            \"{k}\" = {v}");
        }
        out.push_str("                        }\n");
    }
    if !node.control.is_empty() {
        out.push_str("                        control = {\n");
        for (k, v) in &node.control {
            let _ = writeln!(out, "                            \"{k}\" = {v}");
        }
        out.push_str("                        }\n");
    }
    out.push_str("                    }\n");
}

pub(crate) fn render(
    correction: &Correction,
    profile: &Profile,
    high_pass_hz: Option<f64>,
) -> String {
    let q = quantize_correction(correction, &profile.constraints);
    let channels = effective_channels(&q);
    let positions: Vec<String> = channels
        .iter()
        .enumerate()
        .map(|(i, ch)| pw_position(&ch.name, i))
        .collect();

    let mut all_nodes: Vec<NodeSpec> = Vec::new();
    let mut links: Vec<(String, String)> = Vec::new();
    let mut inputs: Vec<String> = Vec::new();
    let mut outputs: Vec<String> = Vec::new();

    // Always emit identical per-channel chains with explicit inputs/outputs
    // (length == audio.channels), including for Global corrections.
    let eval = Correction {
        mode: q.mode,
        preamp_db: q.preamp_db,
        shared: q.shared.clone(),
        channels: channels.clone(),
    };
    for (idx, ch) in channels.iter().enumerate() {
        let prefix = positions[idx].to_ascii_lowercase();
        let filters = eval.filters_for(idx);
        let chain = build_chain_nodes(
            &prefix,
            q.preamp_db + ch.gain_db,
            &filters,
            high_pass_hz,
            ch.delay_ms,
            &profile.constraints,
        );
        inputs.push(format!("{}:{}", chain[0].name, chain[0].input_port));
        let last = chain.last().expect("non-empty chain");
        outputs.push(format!("{}:{}", last.name, last.output_port));
        for pair in chain.windows(2) {
            links.push((
                format!("{}:{}", pair[0].name, pair[0].output_port),
                format!("{}:{}", pair[1].name, pair[1].input_port),
            ));
        }
        all_nodes.extend(chain);
    }

    let mut out = String::new();
    out.push_str("# Flatfield speaker correction for PipeWire filter-chain\n");
    out.push_str("# Docs: https://docs.pipewire.org/page_module_filter_chain.html\n");
    let _ = writeln!(
        out,
        "# Sample rate: {} Hz | Preamp: {} dB",
        profile.constraints.sample_rate as u64,
        fmt_num(q.preamp_db, profile.constraints.gain_decimals)
    );
    out.push_str("context.modules = [\n");
    out.push_str("    {\n");
    out.push_str("        name = libpipewire-module-filter-chain\n");
    out.push_str("        args = {\n");
    out.push_str("            node.description = \"Flatfield Speaker Correction\"\n");
    out.push_str("            media.name = \"Flatfield Speaker Correction\"\n");
    out.push_str("            filter.graph = {\n");
    out.push_str("                nodes = [\n");
    for node in &all_nodes {
        render_node(&mut out, node);
    }
    out.push_str("                ]\n");

    if !links.is_empty() {
        out.push_str("                links = [\n");
        for (src, dst) in &links {
            let _ = writeln!(
                out,
                "                    {{ output = \"{src}\" input = \"{dst}\" }}"
            );
        }
        out.push_str("                ]\n");
    }

    if !inputs.is_empty() {
        out.push_str("                inputs = [ ");
        for port in &inputs {
            let _ = write!(out, "\"{port}\" ");
        }
        out.push_str("]\n");
        out.push_str("                outputs = [ ");
        for port in &outputs {
            let _ = write!(out, "\"{port}\" ");
        }
        out.push_str("]\n");
    }

    out.push_str("            }\n");
    out.push_str("            capture.props = {\n");
    out.push_str("                node.name = \"flatfield_eq_input\"\n");
    out.push_str("                media.class = Audio/Sink\n");
    let _ = writeln!(out, "                audio.channels = {}", channels.len());
    out.push_str("                audio.position = [ ");
    for pos in &positions {
        let _ = write!(out, "{pos} ");
    }
    out.push_str("]\n");
    out.push_str("            }\n");
    out.push_str("            playback.props = {\n");
    out.push_str("                node.name = \"flatfield_eq_output\"\n");
    out.push_str("                node.passive = true\n");
    let _ = writeln!(out, "                audio.channels = {}", channels.len());
    out.push_str("                audio.position = [ ");
    for pos in &positions {
        let _ = write!(out, "{pos} ");
    }
    out.push_str("]\n");
    out.push_str("            }\n");
    out.push_str("        }\n");
    out.push_str("    }\n");
    out.push_str("]\n");
    out
}

pub(crate) fn write(
    correction: &Correction,
    profile: &Profile,
    out_dir: &Path,
    label: Label<'_>,
    high_pass_hz: Option<f64>,
) -> Result<Vec<PathBuf>, ExportError> {
    let path = out_dir.join(label.file(&["for PipeWire"], "conf"));
    let mut content = render(correction, profile, high_pass_hz);
    if let Some(shown) = label.shown() {
        // Every curve is its own output device, so several can be installed at once.
        let tag = safe_channel_stem(&shown).to_lowercase().replace('-', "_");
        let shown = shown.replace(['"', '\\'], "'");
        content = content
            .replace("\"Flatfield Speaker Correction\"", &format!("\"{shown}\""))
            .replace("flatfield_eq_input", &format!("flatfield_eq_{tag}_input"))
            .replace("flatfield_eq_output", &format!("flatfield_eq_{tag}_output"));
    }
    Ok(vec![write_text(&path, &content)?])
}

#[derive(Debug, Default)]
struct ParsedNode {
    name: String,
    label: String,
    control: HashMap<String, f64>,
}

fn parse_quoted_strings(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '"' {
            let mut val = String::new();
            for c2 in chars.by_ref() {
                if c2 == '"' {
                    break;
                }
                val.push(c2);
            }
            out.push(val);
        }
    }
    out
}

fn parse_kv_float(line: &str) -> Option<(String, f64)> {
    let (lhs, rhs) = line.split_once('=')?;
    let key = lhs.trim().trim_matches('"').to_string();
    let val = rhs.trim().trim_matches('"').parse::<f64>().ok()?;
    Some((key, val))
}

fn node_to_chain_step(
    node: &ParsedNode,
    path: &Path,
    gain_db: &mut f64,
    delay_ms: &mut f64,
    filters: &mut Vec<FilterSpec>,
) -> Result<(), ExportError> {
    let err = |reason: String| ExportError::ParseFailed {
        format: "PipeWire filter-chain".into(),
        path: path.to_path_buf(),
        reason,
    };
    match node.label.as_str() {
        "mixer" => {
            let lin = *node
                .control
                .get("Gain 1")
                .ok_or_else(|| err(format!("mixer node '{}' missing Gain 1", node.name)))?;
            if !(lin.is_finite() && lin > 0.0) {
                return Err(err(format!(
                    "mixer node '{}' has invalid Gain 1 ({lin})",
                    node.name
                )));
            }
            *gain_db += 20.0 * lin.log10();
        }
        "bq_peaking" | "bq_lowshelf" | "bq_highshelf" => {
            let f0 = *node
                .control
                .get("Freq")
                .ok_or_else(|| err(format!("node '{}' missing Freq", node.name)))?;
            let q = *node
                .control
                .get("Q")
                .ok_or_else(|| err(format!("node '{}' missing Q", node.name)))?;
            let g = *node
                .control
                .get("Gain")
                .ok_or_else(|| err(format!("node '{}' missing Gain", node.name)))?;
            let spec = match node.label.as_str() {
                "bq_peaking" => FilterSpec::Peaking { f0, q, gain_db: g },
                "bq_lowshelf" => FilterSpec::LowShelf { f0, q, gain_db: g },
                "bq_highshelf" => FilterSpec::HighShelf { f0, q, gain_db: g },
                _ => unreachable!(),
            };
            filters.push(spec);
        }
        "bq_highpass" => {
            let f0 = *node
                .control
                .get("Freq")
                .ok_or_else(|| err(format!("node '{}' missing Freq", node.name)))?;
            let q = *node
                .control
                .get("Q")
                .ok_or_else(|| err(format!("node '{}' missing Q", node.name)))?;
            filters.push(FilterSpec::Highpass { f0, q });
        }
        "delay" => {
            let secs = *node
                .control
                .get("Delay (s)")
                .ok_or_else(|| err(format!("delay node '{}' missing Delay (s)", node.name)))?;
            *delay_ms += secs * 1000.0;
        }
        "copy" => {}
        other => {
            return Err(err(format!("unexpected PipeWire node label '{other}'")));
        }
    }
    Ok(())
}

/// Parse a PipeWire filter-chain `.conf` back into a [`Correction`] for round-trip verification.
pub(crate) fn parse(
    path: &Path,
    expected_channel_names: &[String],
) -> Result<Correction, ExportError> {
    let text = fs::read_to_string(path).map_err(|e| ExportError::ReadFailed {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    let err = |reason: String| ExportError::ParseFailed {
        format: "PipeWire filter-chain".into(),
        path: path.to_path_buf(),
        reason,
    };

    let mut nodes: Vec<ParsedNode> = Vec::new();
    let mut links: HashMap<String, String> = HashMap::new();
    let mut inputs: Vec<String> = Vec::new();
    let mut outputs: Vec<String> = Vec::new();

    #[derive(PartialEq)]
    enum Section {
        None,
        Nodes,
        NodeBody,
        NodeControl,
        NodeConfig,
        Links,
    }

    let mut section = Section::None;
    let mut current: Option<ParsedNode> = None;

    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        match section {
            Section::None => {
                if line.starts_with("nodes") && line.ends_with('[') {
                    section = Section::Nodes;
                } else if line.starts_with("links") && line.ends_with('[') {
                    section = Section::Links;
                } else if line.starts_with("inputs") && line.contains('[') {
                    inputs = parse_quoted_strings(line);
                } else if line.starts_with("outputs") && line.contains('[') {
                    outputs = parse_quoted_strings(line);
                }
            }
            Section::Nodes => {
                if line == "]" {
                    section = Section::None;
                } else if line == "{" {
                    current = Some(ParsedNode::default());
                    section = Section::NodeBody;
                }
            }
            Section::NodeBody => {
                if line == "}" {
                    if let Some(node) = current.take() {
                        nodes.push(node);
                    }
                    section = Section::Nodes;
                } else if line.starts_with("control") && line.ends_with('{') {
                    section = Section::NodeControl;
                } else if line.starts_with("config") && line.ends_with('{') {
                    section = Section::NodeConfig;
                } else if let Some((k, v)) = line.split_once('=') {
                    let k = k.trim();
                    let v = v.trim().trim_matches('"').to_string();
                    if let Some(node) = current.as_mut() {
                        if k == "name" {
                            node.name = v;
                        } else if k == "label" {
                            node.label = v;
                        }
                    }
                }
            }
            Section::NodeControl => {
                if line == "}" {
                    section = Section::NodeBody;
                } else if let Some((k, v)) = parse_kv_float(line)
                    && let Some(node) = current.as_mut()
                {
                    node.control.insert(k, v);
                }
            }
            Section::NodeConfig => {
                if line == "}" {
                    section = Section::NodeBody;
                }
            }
            Section::Links => {
                if line == "]" {
                    section = Section::None;
                } else {
                    let quoted = parse_quoted_strings(line);
                    if quoted.len() == 2 {
                        let src_node = quoted[0].split(':').next().unwrap_or("").to_string();
                        let dst_node = quoted[1].split(':').next().unwrap_or("").to_string();
                        links.insert(src_node, dst_node);
                    }
                }
            }
        }
    }

    if nodes.is_empty() {
        return Err(err("no filter.graph nodes found".into()));
    }
    let by_name: HashMap<&str, &ParsedNode> = nodes.iter().map(|n| (n.name.as_str(), n)).collect();

    if inputs.is_empty() {
        // Mono global graph: walk from first node through links.
        let mut gain_db = 0.0;
        let mut delay_ms = 0.0;
        let mut filters = Vec::new();
        let mut cur_name = nodes[0].name.as_str();
        let mut visited = 0;
        loop {
            let node = by_name
                .get(cur_name)
                .ok_or_else(|| err(format!("missing node '{cur_name}' in link chain")))?;
            node_to_chain_step(node, path, &mut gain_db, &mut delay_ms, &mut filters)?;
            visited += 1;
            if visited > nodes.len() {
                return Err(err("cycle detected in PipeWire filter.graph links".into()));
            }
            match links.get(cur_name) {
                Some(next) => cur_name = next.as_str(),
                None => break,
            }
        }
        let channels = expected_channel_names
            .iter()
            .map(|name| ChannelCorrection {
                name: name.clone(),
                gain_db: 0.0,
                delay_ms,
                filters: vec![],
            })
            .collect();
        return Ok(Correction {
            mode: ChannelMode::Global,
            preamp_db: gain_db,
            shared: filters,
            channels,
        });
    }

    if inputs.len() != outputs.len() {
        return Err(err(format!(
            "inputs count ({}) does not match outputs count ({})",
            inputs.len(),
            outputs.len()
        )));
    }

    let mut channels = Vec::with_capacity(inputs.len());
    for (idx, (inp, outp)) in inputs.iter().zip(outputs.iter()).enumerate() {
        let start = inp.split(':').next().unwrap_or("");
        let end = outp.split(':').next().unwrap_or("");
        let mut gain_db = 0.0;
        let mut delay_ms = 0.0;
        let mut filters = Vec::new();
        let mut cur_name = start;
        let mut visited = 0;
        loop {
            let node = by_name
                .get(cur_name)
                .ok_or_else(|| err(format!("missing node '{cur_name}' in channel {idx}")))?;
            node_to_chain_step(node, path, &mut gain_db, &mut delay_ms, &mut filters)?;
            visited += 1;
            if visited > nodes.len() {
                return Err(err(format!("cycle detected in channel {idx} links")));
            }
            if cur_name == end {
                break;
            }
            match links.get(cur_name) {
                Some(next) => cur_name = next.as_str(),
                None => {
                    return Err(err(format!(
                        "broken link chain in channel {idx}: stopped at '{cur_name}' before '{end}'"
                    )));
                }
            }
        }
        let name = expected_channel_names
            .get(idx)
            .cloned()
            .unwrap_or_else(|| format!("Channel {}", idx + 1));
        channels.push(ChannelCorrection {
            name,
            gain_db,
            delay_ms,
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
