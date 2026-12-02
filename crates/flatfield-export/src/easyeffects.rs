//! EasyEffects output preset JSON writer and parser.
//!
//! Format documentation:
//! - https://wwmm.github.io/easyeffects/guide_1.html
//! - https://lsp-plug.in/?page=manuals&section=para_equalizer_x32_lr
//!
//! Uses EasyEffects' `equalizer#0` plugin (LSP Parametric Equalizer x32 in `APO (DR)` mode
//! with `Bell`, `Lo-shelf`, `Hi-shelf` bands and `input-gain` as the clip-safe preamp),
//! and includes `delay#0` only when a per-channel delay is non-zero, using the documented
//! `time-l`/`time-r` keys in ms: https://wwmm.github.io/easyeffects/plugins/delay.html
//! A non-zero separate left/right level trim cannot be represented here and is refused.

use std::fs;
use std::path::{Path, PathBuf};

use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Constraints, Correction};
use serde_json::{Map, Value, json};

use crate::format::{
    all_channels_identical, effective_channels, quantize_correction, round_to, write_text,
};
use crate::{ExportError, Profile};

fn band_json(spec: Option<FilterSpec>, constraints: &Constraints) -> Value {
    match spec {
        Some(FilterSpec::Peaking { f0, q, gain_db }) => json!({
            "frequency": round_to(f0, constraints.freq_decimals),
            "gain": round_to(gain_db, constraints.gain_decimals),
            "mode": "APO (DR)",
            "mute": false,
            "q": round_to(q, constraints.q_decimals),
            "slope": "x1",
            "solo": false,
            "type": "Bell",
            "width": 4.0
        }),
        Some(FilterSpec::LowShelf { f0, q, gain_db }) => json!({
            "frequency": round_to(f0, constraints.freq_decimals),
            "gain": round_to(gain_db, constraints.gain_decimals),
            "mode": "APO (DR)",
            "mute": false,
            "q": round_to(q, constraints.q_decimals),
            "slope": "x1",
            "solo": false,
            "type": "Lo-shelf",
            "width": 4.0
        }),
        Some(FilterSpec::HighShelf { f0, q, gain_db }) => json!({
            "frequency": round_to(f0, constraints.freq_decimals),
            "gain": round_to(gain_db, constraints.gain_decimals),
            "mode": "APO (DR)",
            "mute": false,
            "q": round_to(q, constraints.q_decimals),
            "slope": "x1",
            "solo": false,
            "type": "Hi-shelf",
            "width": 4.0
        }),
        _ => json!({
            "frequency": 1000.0,
            "gain": 0.0,
            "mode": "APO (DR)",
            "mute": false,
            "q": 1.0,
            "slope": "x1",
            "solo": false,
            "type": "Off",
            "width": 4.0
        }),
    }
}

fn build_channel_bands(
    filters: &[FilterSpec],
    num_bands: usize,
    constraints: &Constraints,
) -> Value {
    let mut map = Map::new();
    for i in 0..num_bands {
        map.insert(
            format!("band{i}"),
            band_json(filters.get(i).copied(), constraints),
        );
    }
    Value::Object(map)
}

pub(crate) fn render(correction: &Correction, profile: &Profile) -> Result<String, ExportError> {
    let q = quantize_correction(correction, &profile.constraints);
    let channels = effective_channels(&q);
    if channels.len() > 2 {
        return Err(ExportError::UnsupportedCorrection {
            profile: profile.name.clone(),
            reason: format!(
                "EasyEffects equalizer presets support stereo (up to 2 channels), but this correction has {} channels",
                channels.len()
            ),
        });
    }

    let split_channels = !all_channels_identical(&q);
    let left_filters = if q.channels.is_empty() {
        q.shared.clone()
    } else {
        q.filters_for(0)
    };
    let right_filters = if q.channels.len() >= 2 {
        q.filters_for(1)
    } else {
        left_filters.clone()
    };
    let num_bands = left_filters.len().max(right_filters.len()).max(1);

    let left_gain = channels.first().map(|c| c.gain_db).unwrap_or(0.0);
    let right_gain = channels.get(1).map(|c| c.gain_db).unwrap_or(left_gain);
    let left_delay = channels.first().map(|c| c.delay_ms).unwrap_or(0.0);
    let right_delay = channels.get(1).map(|c| c.delay_ms).unwrap_or(left_delay);

    // No documented per-channel level mechanism exists here; refuse separate L/R trim.
    // An identical trim on both channels folds into the global input-gain below.
    if (left_gain - right_gain).abs() > 1e-9 {
        return Err(ExportError::UnsupportedCorrection {
            profile: profile.name.clone(),
            reason: "EasyEffects can't take a separate left/right level here — pick the PipeWire export instead".into(),
        });
    }
    let common_trim = left_gain;

    let needs_delay_block = left_delay > 1e-9 || right_delay > 1e-9;

    let mut plugins_order = vec![Value::String("equalizer#0".into())];
    let mut output_obj = Map::new();
    output_obj.insert("blocklist".into(), json!([]));

    let eq_obj = json!({
        "balance": 0.0,
        "bypass": false,
        "input-gain": round_to(q.preamp_db + common_trim, profile.constraints.gain_decimals),
        "left": build_channel_bands(&left_filters, num_bands, &profile.constraints),
        "mode": "IIR",
        "num-bands": num_bands,
        "output-gain": 0.0,
        "pitch-left": 0.0,
        "pitch-right": 0.0,
        "right": build_channel_bands(&right_filters, num_bands, &profile.constraints),
        "split-channels": split_channels,
    });
    output_obj.insert("equalizer#0".into(), eq_obj);

    if needs_delay_block {
        plugins_order.push(Value::String("delay#0".into()));
        let delay_obj = json!({
            "bypass": false,
            "time-l": round_to(left_delay, Some(3)),
            "time-r": round_to(right_delay, Some(3)),
        });
        output_obj.insert("delay#0".into(), delay_obj);
    }

    output_obj.insert("plugins_order".into(), Value::Array(plugins_order));

    let root = json!({ "output": Value::Object(output_obj) });
    let mut rendered =
        serde_json::to_string_pretty(&root).map_err(|e| ExportError::UnsupportedCorrection {
            profile: profile.name.clone(),
            reason: format!("JSON serialization failed: {e}"),
        })?;
    rendered.push('\n');
    Ok(rendered)
}

pub(crate) fn write(
    correction: &Correction,
    profile: &Profile,
    out_dir: &Path,
) -> Result<Vec<PathBuf>, ExportError> {
    let content = render(correction, profile)?;
    let path = out_dir.join("flatfield.json");
    Ok(vec![write_text(&path, &content)?])
}

fn parse_bands(side: &Value, path: &Path) -> Result<Vec<FilterSpec>, ExportError> {
    let err = |reason: String| ExportError::ParseFailed {
        format: "EasyEffects JSON".into(),
        path: path.to_path_buf(),
        reason,
    };
    let obj = side
        .as_object()
        .ok_or_else(|| err("equalizer channel block must be a JSON object".into()))?;
    let mut indexed: Vec<(usize, &Value)> = Vec::new();
    for (k, v) in obj {
        if let Some(num_str) = k.strip_prefix("band")
            && let Ok(idx) = num_str.parse::<usize>()
        {
            indexed.push((idx, v));
        }
    }
    indexed.sort_by_key(|(idx, _)| *idx);

    let mut specs = Vec::new();
    for (_, band) in indexed {
        let mute = band.get("mute").and_then(Value::as_bool).unwrap_or(false);
        if mute {
            continue;
        }
        let kind = band
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| err("band missing 'type'".into()))?;
        if kind == "Off" {
            continue;
        }
        let f0 = band
            .get("frequency")
            .and_then(Value::as_f64)
            .ok_or_else(|| err("band missing 'frequency'".into()))?;
        let q = band
            .get("q")
            .and_then(Value::as_f64)
            .ok_or_else(|| err("band missing 'q'".into()))?;
        let gain_db = band
            .get("gain")
            .and_then(Value::as_f64)
            .ok_or_else(|| err("band missing 'gain'".into()))?;
        let spec = match kind {
            "Bell" => FilterSpec::Peaking { f0, q, gain_db },
            "Lo-shelf" => FilterSpec::LowShelf { f0, q, gain_db },
            "Hi-shelf" => FilterSpec::HighShelf { f0, q, gain_db },
            other => return Err(err(format!("unsupported EasyEffects band type '{other}'"))),
        };
        specs.push(spec);
    }
    Ok(specs)
}

/// Parse an EasyEffects output preset JSON back into a [`Correction`] for round-trip verification.
pub(crate) fn parse(
    path: &Path,
    expected_channel_names: &[String],
) -> Result<Correction, ExportError> {
    let text = fs::read_to_string(path).map_err(|e| ExportError::ReadFailed {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    let err = |reason: String| ExportError::ParseFailed {
        format: "EasyEffects JSON".into(),
        path: path.to_path_buf(),
        reason,
    };
    let root: Value = serde_json::from_str(&text).map_err(|e| err(e.to_string()))?;
    let output = root
        .get("output")
        .and_then(Value::as_object)
        .ok_or_else(|| err("missing top-level 'output' object".into()))?;
    let eq = output
        .get("equalizer#0")
        .ok_or_else(|| err("missing 'output.equalizer#0' object".into()))?;

    let input_gain = eq.get("input-gain").and_then(Value::as_f64).unwrap_or(0.0);
    let output_gain = eq.get("output-gain").and_then(Value::as_f64).unwrap_or(0.0);
    let preamp_db = input_gain + output_gain;
    let split = eq
        .get("split-channels")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let left_filters = parse_bands(
        eq.get("left")
            .ok_or_else(|| err("missing 'equalizer#0.left'".into()))?,
        path,
    )?;
    let right_filters = if split {
        parse_bands(
            eq.get("right")
                .ok_or_else(|| err("missing 'equalizer#0.right'".into()))?,
            path,
        )?
    } else {
        left_filters.clone()
    };

    // Trim is folded into equalizer input-gain (see render), so channel gains are 0.
    let (left_gain, right_gain, left_delay, right_delay) =
        if let Some(delay) = output.get("delay#0") {
            let tl = delay.get("time-l").and_then(Value::as_f64).unwrap_or(0.0);
            let tr = delay.get("time-r").and_then(Value::as_f64).unwrap_or(0.0);
            (0.0, 0.0, tl, tr)
        } else {
            (0.0, 0.0, 0.0, 0.0)
        };

    let ch_count = expected_channel_names.len().clamp(1, 2);
    let mut channels = Vec::with_capacity(ch_count);
    let left_name = expected_channel_names
        .first()
        .cloned()
        .unwrap_or_else(|| "Left".into());
    channels.push(ChannelCorrection {
        name: left_name,
        gain_db: left_gain,
        delay_ms: left_delay,
        filters: left_filters,
    });
    if ch_count == 2 {
        let right_name = expected_channel_names
            .get(1)
            .cloned()
            .unwrap_or_else(|| "Right".into());
        channels.push(ChannelCorrection {
            name: right_name,
            gain_db: right_gain,
            delay_ms: right_delay,
            filters: right_filters,
        });
    }

    Ok(Correction {
        mode: if split {
            ChannelMode::PerChannel
        } else {
            ChannelMode::Global
        },
        preamp_db,
        shared: vec![],
        channels,
    })
}
