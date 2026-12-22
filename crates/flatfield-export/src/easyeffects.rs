//! EasyEffects output preset JSON writer and parser.
//!
//! Format documentation:
//! - https://wwmm.github.io/easyeffects/plugins/equalizer.html
//! - https://wwmm.github.io/easyeffects/database/plugins_properties.html
//! - https://lsp-plug.in/?page=manuals&section=para_equalizer_x32_lr
//!
//! Uses EasyEffects' `equalizer#0` plugin (LSP Parametric Equalizer x32 in `APO (DR)` mode
//! with `Bell`, `Lo-shelf`, `Hi-shelf` bands and `input-gain` as the clip-safe preamp),
//! and includes `delay#0` only when a per-channel delay is non-zero, using the documented
//! `time-l`/`time-r` keys in ms: https://wwmm.github.io/easyeffects/plugins/delay.html
//!
//! Separate left/right levels: the documented gains that take dB (`input-gain`,
//! `output-gain`) act on both channels, so the level difference goes into the equalizer's
//! `balance` (−100…100, "balance between left and right output channels"), which costs no
//! band: each channel keeps all 32. The docs give no law for `balance`; measured in the
//! real engine (EasyEffects 8.3.0, LSP x32 LR; `easyeffects_level_trim` in
//! crates/flatfield-app/tests/export_qc.rs guards it, across a restart), it scales left
//! by `1 − b/100` and right by `1 + b/100`, linear and exact. So the quieter channel gets
//! `b` for the level ratio, and `input-gain` takes back the louder channel's `1 + |b|/100`.
//! A difference beyond the guarded range (12 dB) is refused.

use std::fs;
use std::path::{Path, PathBuf};

use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Constraints, Correction};
use flatfield_dsp::volume;
use serde_json::{Map, Value, json};

use crate::format::{
    all_channels_identical, effective_channels, quantize_correction, round_to, write_text,
};
use crate::names::Label;
use crate::{ExportError, Profile};

/// Bands per channel in the EasyEffects equalizer ("from 1 to 32 bands").
const EQUALIZER_BANDS: usize = 32;
/// Largest left/right level difference written, dB: the range the real-engine guard
/// (`easyeffects_level_trim`) proves; a bigger one is refused, never guessed.
const MAX_LEVEL_DIFFERENCE_DB: f64 = 12.0;
/// Decimals written for `balance` (percent) and `input-gain` (dB): fine enough that the
/// level split plays within 0.001 dB of the correction.
const LEVEL_DECIMALS: Option<u32> = Some(4);

/// The equalizer `balance` and the `input-gain` offset (dB) that give left and right the
/// relative levels `left_db` and `right_db` (each ≤ 0, the louder one 0): balance scales
/// left by `1 − b/100` and right by `1 + b/100` (measured; see the module doc).
fn balance_for(left_db: f64, right_db: f64) -> (f64, f64) {
    let k = 10f64.powf((left_db - right_db) / 20.0);
    let b = round_to(100.0 * (1.0 - k) / (1.0 + k), LEVEL_DECIMALS);
    (b, -20.0 * (1.0 + b.abs() / 100.0).log10())
}

/// The left and right gains (dB) a `balance` of `b` applies.
fn balance_gains(b: f64) -> (f64, f64) {
    (
        20.0 * (1.0 - b / 100.0).log10(),
        20.0 * (1.0 + b / 100.0).log10(),
    )
}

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

fn to_text(output: &Map<String, Value>, profile: &Profile) -> Result<String, ExportError> {
    let root = json!({ "output": Value::Object(output.clone()) });
    let mut rendered =
        serde_json::to_string_pretty(&root).map_err(|e| ExportError::UnsupportedCorrection {
            profile: profile.name.clone(),
            reason: format!("JSON serialization failed: {e}"),
        })?;
    rendered.push('\n');
    Ok(rendered)
}

/// The preset's `output` object (equalizer, and delay when needed).
fn render_output(
    correction: &Correction,
    profile: &Profile,
) -> Result<Map<String, Value>, ExportError> {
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

    let left_gain = channels.first().map(|c| c.gain_db).unwrap_or(0.0);
    let right_gain = channels.get(1).map(|c| c.gain_db).unwrap_or(left_gain);
    let left_delay = channels.first().map(|c| c.delay_ms).unwrap_or(0.0);
    let right_delay = channels.get(1).map(|c| c.delay_ms).unwrap_or(left_delay);

    // The level both channels share is global; the difference goes into `balance`.
    let common_trim = left_gain.max(right_gain);
    if (left_gain - right_gain).abs() > MAX_LEVEL_DIFFERENCE_DB + 1e-9 {
        return Err(ExportError::UnsupportedCorrection {
            profile: profile.name.clone(),
            reason: format!(
                "EasyEffects can't hold a left/right level difference of {:.2} dB — pick the PipeWire export instead",
                (left_gain - right_gain).abs()
            ),
        });
    }
    let (balance, balance_offset) = balance_for(left_gain - common_trim, right_gain - common_trim);
    if left_filters.len().max(right_filters.len()) > EQUALIZER_BANDS {
        return Err(ExportError::TooManyFilters {
            profile: profile.name.clone(),
            channel: if left_filters.len() >= right_filters.len() {
                channels.first().map_or("Left", |c| c.name.as_str())
            } else {
                channels.get(1).map_or("Right", |c| c.name.as_str())
            }
            .into(),
            count: left_filters.len().max(right_filters.len()),
            max: EQUALIZER_BANDS,
        });
    }
    let num_bands = left_filters.len().max(right_filters.len()).max(1);

    let needs_delay_block = left_delay > 1e-9 || right_delay > 1e-9;

    let mut plugins_order = vec![Value::String("equalizer#0".into())];
    let mut output_obj = Map::new();
    output_obj.insert("blocklist".into(), json!([]));

    let eq_obj = json!({
        "balance": balance,
        "bypass": false,
        "input-gain": round_to(q.preamp_db + common_trim + balance_offset, LEVEL_DECIMALS),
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
    Ok(output_obj)
}

/// The one preset per sound: the equalizer, the high-pass where the speakers' measured
/// low ends (`low_end_hz`) allow one, and the limiter last. Whatever preamp `correction`
/// carries, what reaches the limiter is at the sound's output gain ([`output_gain`]): the
/// limiter's input gain makes up the difference (none after [`crate::with_output_gain`]).
pub(crate) fn write(
    correction: &Correction,
    profile: &Profile,
    out_dir: &Path,
    label: Label<'_>,
    low_end_hz: &[f64],
    speaker: Option<&volume::Speaker>,
) -> Result<Vec<PathBuf>, ExportError> {
    let settings = limiting(correction, profile, low_end_hz, speaker);
    let mut output = render_output(correction, profile)?;
    let Some(Value::Array(mut order)) = output.remove("plugins_order") else {
        unreachable!("render_output writes plugins_order");
    };
    add_limiting(&mut output, &mut order, settings);
    output.insert("plugins_order".into(), Value::Array(order));
    let content = to_text(&output, profile)?;
    // EasyEffects names a preset after its file.
    let path = out_dir.join(label.file(&[], "json"));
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

    // Levels are read back as they play: input-gain for both, `balance` for each.
    let (left_gain, right_gain) =
        balance_gains(eq.get("balance").and_then(Value::as_f64).unwrap_or(0.0));
    let (left_delay, right_delay) = if let Some(delay) = output.get("delay#0") {
        let tl = delay.get("time-l").and_then(Value::as_f64).unwrap_or(0.0);
        let tr = delay.get("time-r").and_then(Value::as_f64).unwrap_or(0.0);
        (tl, tr)
    } else {
        (0.0, 0.0)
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

// ------------------------------------------------- after the correction: the limiter
//
// After the equalizer (and delay) comes a high-pass below the speaker's measured low end,
// where there is evidence for one, and last a limiter. The level going into the limiter
// is the sound's one output gain (`flatfield_dsp::volume::output_gain`): the largest at
// which the limiter stays all but idle on every full-scale test program, so it cannot
// change the curve's shape and nothing clips. Plugins:
// https://wwmm.github.io/easyeffects/plugins/filter.html,
// https://wwmm.github.io/easyeffects/plugins/limiter.html.

/// The high-pass corner sits this factor below the lowest evidenced playable low edge:
/// a 4th-order Butterworth (24 dB/octave) there is down 0.008 dB at the edge
/// (`10·log10(1 + 2.2⁻⁸)`), 0.00003 dB an octave above it, 24.1 dB one octave below the
/// corner, and stays above 20 Hz for any edge above [`NO_HIGH_PASS_AT_OR_BELOW_HZ`].
pub const HIGH_PASS_BELOW_LOW_END: f64 = 2.2;
/// No high-pass when the speaker's measured low end is at or below this: it plays (near)
/// the bottom of the measured range, and a corner below it would do nothing useful.
pub const NO_HIGH_PASS_AT_OR_BELOW_HZ: f64 = 50.0;
/// Limiter ceiling, dBFS.
pub const LIMITER_THRESHOLD_DB: f64 = -1.0;
/// The limiter's oversampling mode, as EasyEffects names it (the string is in the
/// installed EasyEffects 8.3.3's own list of modes; the real engine reads it back in
/// `easyeffects_limiter` in crates/flatfield-app/tests/export_qc.rs). Measured on the real
/// plugin (flatfield-dsp tests/limiter_real.rs): the only kind of mode that keeps loud
/// masters under 0 dBTP at this ceiling.
pub const LIMITER_OVERSAMPLING: &str = "True Peak/24 bit";
/// What the preset plays after the correction.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limiting {
    /// High-pass corner, Hz (4th-order Butterworth, 24 dB/octave); `None` for a
    /// full-range speaker or when the high-pass is already baked into the impulse file.
    pub high_pass_hz: Option<f64>,
    /// Limiter input gain, dB: the sound's output gain less the preamp the preset's
    /// correction already carries (0 when that preamp is the output gain).
    pub input_gain_db: f64,
    /// Limiter attack, ms.
    pub attack_ms: f64,
    /// Limiter release, ms.
    pub release_ms: f64,
    /// Limiter lookahead, ms.
    pub lookahead_ms: f64,
}

/// The high-pass corner for speakers whose evidenced playable low edges are `low_end_hz`.
pub fn high_pass_for(low_end_hz: &[f64]) -> Option<f64> {
    let lowest = low_end_hz.iter().copied().fold(f64::INFINITY, f64::min);
    (lowest.is_finite() && lowest > NO_HIGH_PASS_AT_OR_BELOW_HZ)
        .then(|| round_to(lowest / HIGH_PASS_BELOW_LOW_END, Some(1)))
}

/// The steep high-pass as two cascaded 2nd-order filter specs (4th-order Butterworth,
/// 24 dB/octave — matches EasyEffects' `BWC (BT)` x2 high-pass, PipeWire's two
/// `bq_highpass` biquads, CamillaDSP's two `Biquad Highpass` filters, Equalizer APO /
/// Generic PEQ's two `HPQ` filters, and the convolver `.wav`/`.irs` impulse).
pub fn high_pass_specs(f0: f64) -> [FilterSpec; 2] {
    volume::high_pass_specs(f0)
}

/// A deterministic pink noise (Paul Kellet's refined filter on a xorshift white noise),
/// `n` samples, peak 1.0.
fn pink_noise(n: usize) -> Vec<f64> {
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut b = [0.0f64; 7];
    let mut x: Vec<f64> = (0..n)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let w = (state >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0;
            b[0] = 0.99886 * b[0] + w * 0.0555179;
            b[1] = 0.99332 * b[1] + w * 0.0750759;
            b[2] = 0.96900 * b[2] + w * 0.1538520;
            b[3] = 0.86650 * b[3] + w * 0.3104856;
            b[4] = 0.55000 * b[4] + w * 0.5329522;
            b[5] = -0.7616 * b[5] - w * 0.0168980;
            let v = b.iter().sum::<f64>() + w * 0.5362;
            b[6] = w * 0.115926;
            v
        })
        .collect();
    normalize_peak(&mut x);
    x
}

fn normalize_peak(x: &mut [f64]) {
    let peak = x.iter().fold(0.0f64, |a, v| a.max(v.abs()));
    if peak > 0.0 {
        for v in x.iter_mut() {
            *v /= peak;
        }
    }
}

/// The reference signals the real-engine checks play, each peak 1.0 (full scale; the
/// output gain itself is chosen on [`flatfield_dsp::volume::programs`]): pink noise, and a music-like signal (the same noise under a beat: a hit every
/// 0.5 s decaying by 1/e in 120 ms over a floor of 0.15), with a higher crest factor.
pub fn reference_signals(fs: f64) -> [Vec<f64>; 2] {
    let n = (6.0 * fs) as usize;
    let pink = pink_noise(n);
    let period = (0.5 * fs) as usize;
    let mut beat: Vec<f64> = pink
        .iter()
        .enumerate()
        .map(|(i, v)| v * (0.15 + 0.85 * (-((i % period) as f64) / (0.12 * fs)).exp()))
        .collect();
    normalize_peak(&mut beat);
    [pink, beat]
}

/// The sample rate and frequencies the output gain is judged at: the same for every
/// format, so a sound's gain is computed once.
const GAIN_FS: f64 = 48_000.0;

/// What `correction`'s filters and level trims play, preamp left out.
fn equalizer_of(correction: &Correction) -> volume::Eq {
    equalizer_on(
        correction,
        flatfield_dsp::response::log_grid(10.0, 21_600.0, 48),
    )
}

fn equalizer_on(correction: &Correction, freqs: Vec<f64>) -> volume::Eq {
    let eval = Correction {
        mode: correction.mode,
        preamp_db: 0.0,
        shared: correction.shared.clone(),
        channels: effective_channels(correction),
    };
    volume::Eq {
        gain_db: (0..eval.channels.len())
            .map(|ch| eval.response_db(ch, GAIN_FS, &freqs))
            .collect(),
        freqs_hz: freqs,
    }
}

/// The largest gain `correction`'s filters and level trims give any speaker at any
/// frequency, DC to Nyquist, at any of `rates` (each host computes the filters at its
/// own), dB, preamp left out and never under 0: written at the output gain `g`, a file
/// plays no frequency more than `g` plus this over the uncorrected signal.
pub(crate) fn largest_boost_db(correction: &Correction, rates: &[f64]) -> f64 {
    let eval = Correction {
        preamp_db: 0.0,
        channels: effective_channels(correction),
        ..correction.clone()
    };
    -flatfield_dsp::optimize::playback_preamp_db(&eval, rates)
        - flatfield_dsp::optimize::PREAMP_MARGIN_DB
}

/// The sound's one output gain ([`flatfield_dsp::volume::output_gain`]) for `correction`
/// on speakers whose measured low ends are `low_end_hz`, with loudness judged through
/// `speaker` (the measured responses per spot; `None`: the signal's own loudness, as if
/// the speaker played everything alike). It depends on the correction's filters and level
/// trims only, not on its preamp: the gain replaces the preamp
/// ([`crate::with_output_gain`]). Computed once per sound and kept.
pub fn output_gain(
    correction: &Correction,
    low_end_hz: &[f64],
    speaker: Option<&volume::Speaker>,
) -> std::sync::Arc<volume::OutputGain> {
    let eq = equalizer_of(correction);
    let flat = volume::Speaker::flat(eq.gain_db.len());
    volume::output_gain(
        &eq,
        high_pass_for(low_end_hz),
        speaker.unwrap_or(&flat),
        LIMITER_THRESHOLD_DB,
        GAIN_FS,
    )
}

/// What the preset for `correction` plays after it: the high-pass for `low_end_hz` and
/// the limiter, its input gain bringing the level to the sound's [`output_gain`].
pub fn limiting(
    correction: &Correction,
    profile: &Profile,
    low_end_hz: &[f64],
    speaker: Option<&volume::Speaker>,
) -> Limiting {
    let gain = output_gain(correction, low_end_hz, speaker);
    let preamp = quantize_correction(correction, &profile.constraints).preamp_db;
    Limiting {
        high_pass_hz: high_pass_for(low_end_hz),
        input_gain_db: round_to(gain.limited_db - preamp, Some(2)) + 0.0,
        attack_ms: volume::ATTACK_MS,
        release_ms: volume::RELEASE_MS,
        lookahead_ms: volume::ATTACK_MS,
    }
}

/// What a preset plays after its correction, read from its file: `None` for a file
/// without a limiter.
pub(crate) fn parse_limiting(path: &Path) -> Result<Option<Limiting>, ExportError> {
    let text = fs::read_to_string(path).map_err(|e| ExportError::ReadFailed {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    let root: Value = serde_json::from_str(&text).map_err(|e| ExportError::ParseFailed {
        format: "EasyEffects JSON".into(),
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    let output = &root["output"];
    let Some(limiter) = output.get("limiter#0") else {
        return Ok(None);
    };
    Ok(Some(Limiting {
        high_pass_hz: output
            .get("filter#0")
            .filter(|f| f["type"] == "High-pass" && f["bypass"] != true)
            .and_then(|f| f["frequency"].as_f64()),
        input_gain_db: limiter["input-gain"].as_f64().unwrap_or(0.0),
        attack_ms: limiter["attack"].as_f64().unwrap_or(0.0),
        release_ms: limiter["release"].as_f64().unwrap_or(0.0),
        lookahead_ms: limiter["lookahead"].as_f64().unwrap_or(0.0),
    }))
}

/// Add the high-pass (when `settings` has one) and the limiter after whatever `order`
/// already plays.
pub(crate) fn add_limiting(
    output: &mut Map<String, Value>,
    order: &mut Vec<Value>,
    settings: Limiting,
) {
    if settings.high_pass_hz.is_some() {
        order.push(Value::String("filter#0".into()));
    }
    order.push(Value::String("limiter#0".into()));
    if let Some(f) = settings.high_pass_hz {
        output.insert(
            "filter#0".into(),
            json!({
                "balance": 0.0,
                "bypass": false,
                "decramp": "Off",
                "equal-mode": "IIR",
                "frequency": f,
                "gain": 0.0,
                "input-gain": 0.0,
                "mode": "BWC (BT)",
                "output-gain": 0.0,
                "quality": 0.0,
                "slope": "x2",
                "type": "High-pass",
                "width": 4.0
            }),
        );
    }
    output.insert(
        "limiter#0".into(),
        json!({
            "alr": false,
            "attack": settings.attack_ms,
            "bypass": false,
            "dithering": "None",
            "gain-boost": false,
            "input-gain": settings.input_gain_db,
            "lookahead": settings.lookahead_ms,
            "mode": "Herm Thin",
            "output-gain": 0.0,
            "oversampling": LIMITER_OVERSAMPLING,
            "release": settings.release_ms,
            "sidechain-preamp": 0.0,
            "sidechain-type": "Internal",
            "stereo-link": 100.0,
            "threshold": LIMITER_THRESHOLD_DB
        }),
    );
}
