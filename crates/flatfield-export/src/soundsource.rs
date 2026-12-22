//! SoundSource EQ text (Rogue Amoeba's Headphone Equalizer "Add Other Profile…" import).
//!
//! Format documentation (Rogue Amoeba, "Custom profiles for Headphone EQ"):
//! https://rogueamoeba.com/support/knowledgebase/?showArticle=SoundSource-Custom-HPEQ
//!
//! The documented syntax, as written there:
//! - the first line is `Preamp: <dB> dB`;
//! - then up to 32 lines `Filter <n>: ON <type> Fc <Hz> Hz Gain <dB> dB Q <q>`, where
//!   `<type>` is one of `HP`, `LP`, `PK`, `LS` or `HS` (the article's example shows `PK`);
//! - the file's name becomes the profile's name in SoundSource (`XYZ.txt` is "XYZ").
//!
//! The article does not say how an `HP` line is written, so a high-pass gets the same
//! `Gain` field as the others, at 0 dB (a high-pass has no gain). It does not mention
//! comment lines, so none are written. SoundSource holds one EQ for the output it is
//! applied to, so this is one file for both speakers: the caller passes the one EQ
//! (`review::one_eq_for_save` in flatfield-app), and a correction whose left and right levels
//! differ is written at its shared EQ and level only, with the difference said in the guide.
//!
//! Emits one "… – same EQ both speakers, SoundSource EQ list.txt" file in Global mode, the
//! same as the generic list's one-EQ file (SPEC §7.5.1).

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Constraints, Correction};

use crate::equalizer_apo::parse_filter_line;
use crate::format::{
    all_channels_identical, effective_channels, fmt_num, quantize_correction, write_text,
};
use crate::names::{Label, is_one_same_eq_file};
use crate::{ExportError, Profile};

/// What these files are, as their names say it.
const KIND: &str = "SoundSource EQ list";

/// The documented `Filter <n>: ON <type> Fc … Gain … dB Q …` line for one filter.
fn format_filter(idx: usize, spec: FilterSpec, constraints: &Constraints) -> Option<String> {
    let (kind, f0, q, gain_db) = match spec {
        FilterSpec::Highpass { f0, q } => ("HP", f0, q, 0.0),
        FilterSpec::Peaking { f0, q, gain_db } => ("PK", f0, q, gain_db),
        FilterSpec::LowShelf { f0, q, gain_db } => ("LS", f0, q, gain_db),
        FilterSpec::HighShelf { f0, q, gain_db } => ("HS", f0, q, gain_db),
        _ => return None,
    };
    Some(format!(
        "Filter {idx}: ON {kind} Fc {} Hz Gain {} dB Q {}",
        fmt_num(f0, constraints.freq_decimals),
        fmt_num(gain_db, constraints.gain_decimals),
        fmt_num(q, constraints.q_decimals),
    ))
}

fn render(preamp_db: f64, filters: &[FilterSpec], profile: &Profile) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Preamp: {} dB",
        fmt_num(preamp_db, profile.constraints.gain_decimals)
    );
    let mut idx = 0usize;
    for &spec in filters {
        idx += 1;
        if let Some(line) = format_filter(idx, spec, &profile.constraints) {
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
    label: Label<'_>,
    high_pass_hz: Option<f64>,
) -> Result<Vec<PathBuf>, ExportError> {
    let q = quantize_correction(correction, &profile.constraints);
    if !all_channels_identical(&q) {
        return Err(ExportError::UnsupportedCorrection {
            profile: profile.name.clone(),
            reason: "SoundSource applies one EQ to both speakers, so the left and right level and filters must match".into(),
        });
    }
    let channels = effective_channels(&q);
    let gain_db = channels.first().map(|c| c.gain_db).unwrap_or(0.0);
    let mut filters = q.shared.clone();
    if let Some(hp_f0) = high_pass_hz {
        filters.extend(crate::high_pass_specs(hp_f0));
    }
    let content = render(q.preamp_db + gain_db, &filters, profile);
    let label = Label {
        same_eq: true,
        ..label
    };
    let path = out_dir.join(label.file(&[KIND], "txt"));
    Ok(vec![write_text(&path, &content)?])
}

fn parse_one_file(path: &Path) -> Result<(f64, Vec<FilterSpec>), ExportError> {
    let text = fs::read_to_string(path).map_err(|e| ExportError::ReadFailed {
        path: path.to_path_buf(),
        reason: e.to_string(),
    })?;
    let err = |reason: String| ExportError::ParseFailed {
        format: "SoundSource EQ text".into(),
        path: path.to_path_buf(),
        reason,
    };
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines
        .next()
        .ok_or_else(|| err("the file is empty".into()))?;
    let preamp_db = first
        .strip_prefix("Preamp:")
        .and_then(|rest| rest.split_whitespace().next())
        .ok_or_else(|| {
            err(format!(
                "the first line must be `Preamp: <dB> dB`, got '{first}'"
            ))
        })?
        .parse::<f64>()
        .map_err(|_| err(format!("invalid Preamp number in '{first}'")))?;
    let mut filters = Vec::new();
    for line in lines {
        if let Some(spec) = parse_filter_line(line).map_err(err)? {
            filters.push(spec);
        }
    }
    if filters.len() > 32 {
        return Err(err(format!(
            "{} filters; SoundSource reads at most 32",
            filters.len()
        )));
    }
    Ok((preamp_db, filters))
}

/// Parse the one SoundSource file back into a [`Correction`] for round-trip verification.
pub(crate) fn parse(
    paths: &[PathBuf],
    expected_channel_names: &[String],
) -> Result<Correction, ExportError> {
    if !is_one_same_eq_file(paths) {
        return Err(ExportError::ParseFailed {
            format: "SoundSource EQ text".into(),
            path: paths.first().cloned().unwrap_or_default(),
            reason: "expected the one file marked \"same EQ both speakers\"".into(),
        });
    }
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
    Ok(Correction {
        mode: ChannelMode::Global,
        preamp_db,
        shared: filters,
        channels,
    })
}
