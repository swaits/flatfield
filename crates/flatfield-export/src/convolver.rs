//! The correction filter for convolvers: the correction Review shows as a minimum-phase
//! impulse response per speaker (see [`crate::fir`]), saved as 32-bit float WAV files at
//! the common sample rates and two sizes, plus a ready file for each convolver app that
//! loads them. Formats and sources: `docs/export-formats.md`.
//!
//! - EasyEffects Convolver preset (`convolver#0`, `kernel-name`), with the same
//!   high-pass, limiter and output gain as the equalizer preset's:
//!   https://wwmm.github.io/easyeffects/plugins/convolver.html
//! - Equalizer APO `Convolution:` (the file's rate must match the device's; `If:
//!   sampleRate == …` picks the file):
//!   https://sourceforge.net/p/equalizerapo/wiki/Configuration%20reference/
//! - PipeWire filter-chain builtin `convolver` (`filename` array: the closest rate is
//!   used; `channel` picks the speaker): https://docs.pipewire.org/page_module_filter_chain.html
//! - CamillaDSP `Conv` filter, type `Wav` (`channel`; the file's rate is not converted;
//!   `$samplerate$` in the file name): https://github.com/HEnquist/camilladsp#configuration

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use flatfield_dsp::correction::Correction;
use serde_json::{Map, Value, json};

use crate::format::{effective_channels, quantize_correction, write_text};
use crate::names::{CONVOLVER, Label};
use crate::{ExportError, Limiting, Profile, fir};

/// The sample rates a filter file is written at: a convolver that does not convert rates
/// (Equalizer APO, CamillaDSP, most DAW plugins) needs the one its audio runs at.
pub const RATES: [u32; 2] = [48_000, 44_100];

/// One filter length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    /// Taps (samples) per speaker.
    pub taps: usize,
    /// What goes after the rate in the file name ("" for the standard size).
    pub tag: &'static str,
}

/// The standard size (used by every app file) and a low-CPU one for slow machines and
/// small DSPs. Both hold Review's correction within 0.05 dB from the speakers' low end to
/// 20 kHz (`crates/flatfield-app/tests/export_conv.rs`).
pub const SIZES: [Size; 2] = [
    Size {
        taps: 32_768,
        tag: "",
    },
    Size {
        taps: 24_576,
        tag: ", low CPU",
    },
];

/// The lowest frequency the file check ([`crate::verify`]) holds every filter file to
/// Review's correction from, Hz.
pub const CHECK_FROM_HZ: f64 = 20.0;

/// Where the Linux app files expect the filter files (PipeWire, CamillaDSP), under the
/// person's home folder.
pub const LINUX_FOLDER: &str = ".local/share/flatfield/convolver";

/// A rate as file names say it: "48 kHz", "44.1 kHz".
fn khz(rate: u32) -> String {
    format!("{} kHz", f64::from(rate) / 1000.0)
}

/// The filter file's name for `name` at `rate` and `size`:
/// `… – 48 kHz.wav`, `… – 44.1 kHz, low CPU.wav`.
pub fn wav_name(name: Option<&str>, rate: u32, size: Size) -> String {
    let variant = format!("{}{}", khz(rate), size.tag);
    Label::new(name).file(&[&variant], "wav")
}

/// The EasyEffects impulse file's name: the standard 48 kHz filter as `.irs`.
pub fn irs_name(name: Option<&str>) -> String {
    Label::new(name).file(&[&khz(RATES[0]), "for EasyEffects"], "irs")
}

/// The EasyEffects convolver preset's file name.
pub fn easyeffects_name(name: Option<&str>) -> String {
    Label::new(name).file(&[CONVOLVER], "json")
}

/// The file that loads the filter into `app`'s convolver.
fn app_name(name: Option<&str>, app: &str, ext: &str) -> String {
    Label::new(name).file(&[CONVOLVER, &format!("for {app}")], ext)
}

/// The person's home folder as written into app files that need a full path.
fn home() -> String {
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "/home/you".to_string())
}

/// The impulse per speaker for `correction` at `rate` and `taps`, with an optional
/// 4th-order Butterworth high-pass at `high_pass_hz`.
pub(crate) fn impulses(
    correction: &Correction,
    profile: &Profile,
    rate: u32,
    taps: usize,
    high_pass_hz: Option<f64>,
) -> Vec<Vec<f64>> {
    let q = quantize_correction(correction, &profile.constraints);
    let channels = effective_channels(&q);
    let eval = Correction {
        mode: q.mode,
        preamp_db: q.preamp_db,
        shared: q.shared.clone(),
        channels,
    };
    (0..eval.channels.len())
        .map(|ch| {
            fir::design(
                &eval,
                ch,
                profile.constraints.sample_rate,
                f64::from(rate),
                taps,
                high_pass_hz,
            )
        })
        .collect()
}

pub(crate) fn write(
    correction: &Correction,
    profile: &Profile,
    out_dir: &Path,
    label: Label<'_>,
    low_end_hz: &[f64],
    speaker: Option<&flatfield_dsp::volume::Speaker>,
) -> Result<Vec<PathBuf>, ExportError> {
    let name = label.name;
    let q = quantize_correction(correction, &profile.constraints);
    let speakers = effective_channels(&q).len();
    let hp = crate::high_pass_for(low_end_hz);
    let mut written = Vec::new();
    // The standard size at 48 kHz first: the file read back as "the" correction.
    for size in SIZES {
        for rate in RATES {
            let path = out_dir.join(wav_name(name, rate, size));
            fir::write_wav(
                &path,
                &impulses(correction, profile, rate, size.taps, hp),
                rate,
            )?;
            written.push(path);
        }
    }
    if speakers == 2 {
        // EasyEffects loads impulses only as `.irs` files (a WAV by another name) from
        // its impulse folder: the same filter (with any high-pass already baked in),
        // ready to copy there.
        let irs = out_dir.join(irs_name(name));
        fs::copy(&written[0], &irs).map_err(|e| ExportError::WriteFailed {
            path: irs.clone(),
            reason: e.to_string(),
        })?;
        written.push(irs);
        let path = out_dir.join(easyeffects_name(name));
        // The one EasyEffects preset: the filter (.irs already holds the preamp and any
        // high-pass), then the limiter at the same output gain (no second filter#0).
        let mut settings = crate::easyeffects::limiting(correction, profile, low_end_hz, speaker);
        settings.high_pass_hz = None;
        written.push(write_text(
            &path,
            &easyeffects_text(&irs_name(name), Some(settings)),
        )?);
    }
    let apo = out_dir.join(app_name(name, "Equalizer APO", "txt"));
    written.push(write_text(&apo, &apo_text(name))?);
    let pw = out_dir.join(app_name(name, "PipeWire", "conf"));
    written.push(write_text(&pw, &pipewire_text(name, speakers))?);
    let cdsp = out_dir.join(app_name(name, "CamillaDSP", "yml"));
    written.push(write_text(&cdsp, &camilladsp_text(name, speakers))?);
    Ok(written)
}

/// The EasyEffects preset: its convolver plays `irs` (by its name without the extension,
/// from EasyEffects' impulse folder) as is: no automatic gain, all wet.
fn easyeffects_text(irs: &str, limiting: Option<Limiting>) -> String {
    let kernel = irs.strip_suffix(".irs").unwrap_or(irs);
    let mut output = Map::new();
    output.insert("blocklist".into(), json!([]));
    output.insert(
        "convolver#0".into(),
        json!({
            "autogain": false,
            "bypass": false,
            "dry": -100.0,
            "input-gain": 0.0,
            "ir-width": 100,
            "kernel-name": kernel,
            "output-gain": 0.0,
            "wet": 0.0
        }),
    );
    let mut order = vec![Value::String("convolver#0".into())];
    if let Some(v) = limiting {
        crate::easyeffects::add_limiting(&mut output, &mut order, v);
    }
    output.insert("plugins_order".into(), Value::Array(order));
    let mut text = serde_json::to_string_pretty(&json!({ "output": Value::Object(output) }))
        .unwrap_or_default();
    text.push('\n');
    text
}

/// Equalizer APO: the file for the device's rate, picked by `If:`.
fn apo_text(name: Option<&str>) -> String {
    let mut out = String::from(
        "# Flatfield correction filter for Equalizer APO (Convolution).\n\
         # Put this file and the .wav files beside it in Equalizer APO's config folder.\n\
         # The file used must match the device's sample rate; set the device to 44100 Hz or\n\
         # 48000 Hz in Windows sound settings.\n",
    );
    for (i, rate) in RATES.iter().enumerate() {
        let kw = if i == 0 { "If" } else { "ElseIf" };
        let _ = writeln!(out, "{kw}: sampleRate == {rate}");
        let _ = writeln!(out, "Convolution: {}", wav_name(name, *rate, SIZES[0]));
    }
    out.push_str("EndIf:\n");
    out
}

/// PipeWire: an output device whose speakers each run a convolver over their channel of
/// the filter file (the file closest to the device's rate is used).
fn pipewire_text(name: Option<&str>, speakers: usize) -> String {
    let dir = format!("{}/{LINUX_FOLDER}", home());
    let files: Vec<String> = RATES
        .iter()
        .map(|r| format!("\"{dir}/{}\"", wav_name(name, *r, SIZES[0])))
        .collect();
    let positions = positions(speakers);
    let tag = match name {
        Some(n) => format!(
            "_{}",
            crate::format::safe_channel_stem(n)
                .to_lowercase()
                .replace('-', "_")
        ),
        None => String::new(),
    };
    let description = format!(
        "{} – {CONVOLVER}",
        name.unwrap_or("Flatfield Speaker Correction")
            .replace(['"', '\\'], "'")
    );
    let mut out = String::new();
    out.push_str("# Flatfield correction filter for PipeWire (filter-chain convolver)\n");
    out.push_str("# Docs: https://docs.pipewire.org/page_module_filter_chain.html\n");
    let _ = writeln!(
        out,
        "# Expects the .wav files in ~/{LINUX_FOLDER}/ (written here as {dir})."
    );
    out.push_str("context.modules = [\n    {\n        name = libpipewire-module-filter-chain\n        args = {\n");
    let _ = writeln!(out, "            node.description = \"{description}\"");
    let _ = writeln!(out, "            media.name = \"{description}\"");
    out.push_str("            filter.graph = {\n                nodes = [\n");
    for (i, pos) in positions.iter().enumerate() {
        let _ = writeln!(
            out,
            "                    {{\n                        type = builtin\n                        name = conv_{}\n                        label = convolver\n                        config = {{\n                            filename = [ {} ]\n                            channel = {i}\n                            gain = 1.0\n                        }}\n                    }}",
            pos.to_lowercase(),
            files.join(" ")
        );
    }
    out.push_str("                ]\n");
    let ports = |dir: &str| {
        positions
            .iter()
            .map(|p| format!("\"conv_{}:{dir}\"", p.to_lowercase()))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let _ = writeln!(out, "                inputs = [ {} ]", ports("In"));
    let _ = writeln!(out, "                outputs = [ {} ]", ports("Out"));
    out.push_str("            }\n");
    let pos_list = positions.join(" ");
    let _ = writeln!(
        out,
        "            capture.props = {{\n                node.name = \"flatfield_conv{tag}_input\"\n                media.class = Audio/Sink\n                audio.channels = {speakers}\n                audio.position = [ {pos_list} ]\n            }}"
    );
    let _ = writeln!(
        out,
        "            playback.props = {{\n                node.name = \"flatfield_conv{tag}_output\"\n                node.passive = true\n                audio.channels = {speakers}\n                audio.position = [ {pos_list} ]\n            }}"
    );
    out.push_str("        }\n    }\n]\n");
    out
}

fn positions(speakers: usize) -> Vec<String> {
    match speakers {
        1 => vec!["MONO".into()],
        2 => vec!["FL".into(), "FR".into()],
        6 => ["FL", "FR", "FC", "LFE", "RL", "RR"]
            .map(String::from)
            .to_vec(),
        n => (0..n).map(|i| format!("AUX{i}")).collect(),
    }
}

/// CamillaDSP: one `Conv` filter per speaker on its channel of the 48000 Hz filter file
/// (its `$samplerate$` token writes "48000", which the file names do not).
fn camilladsp_text(name: Option<&str>, speakers: usize) -> String {
    let dir = format!("{}/{LINUX_FOLDER}", home());
    let file = format!("{dir}/{}", wav_name(name, RATES[0], SIZES[0]))
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let mut out = String::new();
    out.push_str("# Flatfield correction filter for CamillaDSP (Conv filters)\n");
    out.push_str("# Docs: https://github.com/HEnquist/camilladsp#configuration\n");
    let _ = writeln!(
        out,
        "# Expects the .wav files in ~/{LINUX_FOLDER}/. Set up for 48000 Hz; for 44100 Hz change\n# samplerate below and \"48 kHz\" to \"44.1 kHz\" in each filename line.\n# Update the capture and playback devices below to match your audio hardware."
    );
    out.push_str("---\n");
    if let Some(n) = name {
        out.push_str(&crate::camilladsp::title_line(&format!(
            "{n} – {CONVOLVER}"
        )));
    }
    out.push_str("devices:\n  samplerate: 48000\n  chunksize: 1024\n");
    let _ = writeln!(
        out,
        "  capture:\n    type: Alsa\n    channels: {speakers}\n    device: \"hw:Loopback,1,0\"\n    format: S32_LE"
    );
    let _ = writeln!(
        out,
        "  playback:\n    type: Alsa\n    channels: {speakers}\n    device: \"hw:0,0\"\n    format: S32_LE"
    );
    out.push_str("\nfilters:\n");
    for ch in 0..speakers {
        let _ = writeln!(
            out,
            "  ch{ch}_correction:\n    type: Conv\n    parameters:\n      type: Wav\n      filename: \"{file}\"\n      channel: {ch}"
        );
    }
    out.push_str("\npipeline:\n");
    for ch in 0..speakers {
        let _ = writeln!(
            out,
            "  - type: Filter\n    channels: [{ch}]\n    names:\n      - ch{ch}_correction"
        );
    }
    out
}

/// The filter files an app file loads: EasyEffects' by its `kernel-name`, the others by
/// the `.wav` in a `Convolution:` line or in quotes (comment lines aside).
fn files_loaded(ext: &str, text: &str) -> Vec<String> {
    if ext == "json" {
        let root: Value = serde_json::from_str(text).unwrap_or_default();
        return root["output"]["convolver#0"]["kernel-name"]
            .as_str()
            .map(|k| format!("{k}.irs"))
            .into_iter()
            .collect();
    }
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .flat_map(|l| match l.strip_prefix("Convolution: ") {
            Some(file) => vec![file],
            None => l.split('"').skip(1).step_by(2).collect(),
        })
        .filter_map(|s| s.rsplit('/').next())
        .filter(|s| s.ends_with(".wav"))
        .map(str::to_string)
        .collect()
}

/// The filter files `paths` name or are, in the order given: a `.wav` is itself; an app
/// file names the standard 48 kHz file (whose presence beside it is checked).
fn wavs_named(paths: &[PathBuf]) -> Result<Vec<PathBuf>, ExportError> {
    let mut out: Vec<PathBuf> = Vec::new();
    for p in paths {
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        let wav = match ext {
            "wav" | "irs" => p.clone(),
            "md" | "html" => continue,
            _ => {
                let text = fs::read_to_string(p).map_err(|e| ExportError::ReadFailed {
                    path: p.clone(),
                    reason: e.to_string(),
                })?;
                let fail = |reason: String| ExportError::ParseFailed {
                    format: "Convolver".into(),
                    path: p.clone(),
                    reason,
                };
                let Some(dir) = p.parent() else { continue };
                let mut found = None;
                for file in files_loaded(ext, &text) {
                    let path = dir.join(&file);
                    if !path.is_file() {
                        return Err(fail(format!("names {file}, which is not beside it")));
                    }
                    found.get_or_insert(path);
                }
                found.ok_or_else(|| fail("names no filter file".into()))?
            }
        };
        if !out.contains(&wav) {
            out.push(wav);
        }
    }
    Ok(out)
}

/// A filter file, its rate and each speaker's response in dB.
pub(crate) type ReadBack = (PathBuf, u32, Vec<Vec<f64>>);

/// Each filter file `paths` hold or name, with its rate and each speaker's response in dB
/// at `freqs`.
pub(crate) fn read_back(paths: &[PathBuf], freqs: &[f64]) -> Result<Vec<ReadBack>, ExportError> {
    wavs_named(paths)?
        .into_iter()
        .map(|w| {
            let (rate, chans) = fir::read_wav(&w)?;
            let resp = chans
                .iter()
                .map(|h| fir::response_db(h, f64::from(rate), freqs))
                .collect();
            Ok((w, rate, resp))
        })
        .collect()
}
