//! Plain-language Markdown installation instruction sheets for every export target (SPEC §8).
//!
//! Flatfield is export-only (SPEC §13 decision 3): it writes files and clear instructions,
//! and never modifies system audio settings itself.

use std::fmt::Write as _;
use std::path::PathBuf;

use flatfield_dsp::correction::Correction;

use crate::format::{effective_channels, fmt_delay_ms, fmt_num, quantize_correction};
use crate::{FormatId, Profile};

fn config_file_names(written_files: &[PathBuf]) -> Vec<String> {
    written_files
        .iter()
        .filter(|p| p.extension().and_then(|e| e.to_str()) != Some("md"))
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect()
}

fn delay_summary(correction: &Correction, profile: &Profile) -> String {
    let delayed: Vec<String> = effective_channels(correction)
        .into_iter()
        .filter(|ch| ch.delay_ms > 1e-9)
        .map(|ch| format!("{} ({} ms)", ch.name, fmt_delay_ms(ch.delay_ms)))
        .collect();
    if delayed.is_empty() {
        return String::new();
    }
    if profile.constraints.delay {
        format!(
            "- **Speaker alignment delay:** {} — already included in the exported file.\n",
            delayed.join(", ")
        )
    } else {
        format!(
            "- **Speaker alignment delay (not supported here):** {} — this format cannot delay individual speakers, so those channels will not be time-aligned.\n",
            delayed.join(", ")
        )
    }
}

/// Build the plain-language Markdown instruction sheet for `profile`.
pub(crate) fn render(
    correction: &Correction,
    profile: &Profile,
    written_files: &[PathBuf],
    name: Option<&str>,
) -> String {
    let device = match name {
        Some(n) => format!("Flatfield Speaker Correction – {n}"),
        None => "Flatfield Speaker Correction".to_string(),
    };
    let q = quantize_correction(correction, &profile.constraints);
    let files = config_file_names(written_files);
    let primary = files.first().map(String::as_str).unwrap_or("exported file");
    let preamp_str = fmt_num(q.preamp_db, profile.constraints.gain_decimals);
    let preamp_abs = fmt_num(q.preamp_db.abs(), profile.constraints.gain_decimals);

    let mut out = String::new();
    let _ = writeln!(
        out,
        "# Installing your Flatfield correction: {}\n",
        profile.name
    );
    out.push_str(
        "Flatfield only exports files and never changes your computer's audio settings on its own. Follow these steps to turn your correction on.\n\n",
    );

    out.push_str("## Before you start (important)\n\n");
    out.push_str(
        "- **Do not stack this on top of another EQ.** Turn off any other equalizer or sound enhancement first (for example EasyEffects, another PipeWire filter chain, or Windows audio enhancements), or your speakers will be corrected twice and sound wrong.\n",
    );
    let _ = writeln!(
        out,
        "- **Volume headroom (preamp):** This correction includes a **{preamp_str} dB** preamp so boosted frequencies never distort or clip. Your maximum volume will be about {preamp_abs} dB quieter than before — that is normal and safe."
    );
    if q.preamp_db.abs() > 1e-9 {
        let _ = writeln!(
            out,
            "- **Turn the volume back up:** once the correction is on, raise your system volume (or your speakers' volume dial) by about **{preamp_abs} dB** to make up for that cut, then fine-tune by ear, since the filters change the tone too. Never go above 100% system volume, or loud sounds can clip."
        );
    }
    if matches!(
        profile.format,
        FormatId::Easyeffects | FormatId::EqualizerApo
    ) {
        out.push_str(
            "- **Do not import the Equalizer APO file into EasyEffects:** any separate Left and Right filters are lost on the way in, and the result can clip. For EasyEffects, use the preset in the EasyEffects folder.\n",
        );
    }
    match profile.format {
        FormatId::Camilladsp => {
            // Buffering from the emitted chunksize (1024) at the profile sample rate.
            let ms = 1024.0 / profile.constraints.sample_rate * 1000.0;
            let _ = writeln!(
                out,
                "- **Added latency:** The EQ filters add no delay themselves; CamillaDSP's buffering (chunksize 1024 at {} Hz) adds about {:.0} ms.",
                profile.constraints.sample_rate as u64, ms
            );
        }
        FormatId::Pipewire => {
            out.push_str(
                "- **Added latency:** The EQ filters add no delay themselves; PipeWire's filter-chain adds a few milliseconds of buffering.\n",
            );
        }
        FormatId::Easyeffects => {
            out.push_str(
                "- **Added latency:** The EQ filters add no delay themselves; EasyEffects adds a few milliseconds of buffering.\n",
            );
        }
        FormatId::EqualizerApo | FormatId::GenericPeq | FormatId::GraphicEq => {
            out.push_str(
                "- **Added latency:** The EQ filters add no delay themselves, and this format adds none.\n",
            );
        }
    }
    out.push_str(&delay_summary(&q, profile));
    out.push('\n');

    out.push_str("## Step-by-step instructions\n\n");
    match profile.format {
        FormatId::Pipewire => {
            out.push_str("1. Create the PipeWire config folder if it does not exist yet:\n");
            out.push_str("   ```sh\n   mkdir -p ~/.config/pipewire/pipewire.conf.d\n   ```\n");
            let _ = writeln!(
                out,
                "2. Copy `{primary}` into `~/.config/pipewire/pipewire.conf.d/{primary}`."
            );
            out.push_str("3. Restart PipeWire so it loads the new virtual speaker:\n");
            out.push_str("   ```sh\n   systemctl --user restart pipewire pipewire-pulse wireplumber\n   ```\n");
            let _ = writeln!(
                out,
                "4. Open your sound settings and pick **{device}** as your output device."
            );
            out.push_str(
                "5. Come back to Flatfield and run Verify: it measures your speakers again with the correction on, so you can see it working.\n",
            );
        }
        FormatId::Easyeffects => {
            out.push_str("1. Make sure the EasyEffects output preset folder for your version exists (EasyEffects 8.x: `~/.local/share/easyeffects/output`, EasyEffects 7.x: `~/.config/easyeffects/output`, Flatpak: `~/.var/app/com.github.wwmm.easyeffects/config/easyeffects/output`):\n");
            out.push_str("   ```sh\n   mkdir -p ~/.local/share/easyeffects/output\n   ```\n");
            let _ = writeln!(
                out,
                "2. Copy `{primary}` into that folder (for example `~/.local/share/easyeffects/output/{primary}`)."
            );
            let preset = primary.strip_suffix(".json").unwrap_or(primary);
            let _ = writeln!(
                out,
                "3. Open **EasyEffects**, click **Presets** (top left) -> **Output**, and click **Load** next to `{preset}`."
            );
            out.push_str(
                "4. Make sure EasyEffects' global bypass button is **off** (processing active) and no other equalizer plugin is added after it.\n",
            );
            out.push_str(
                "5. Come back to Flatfield and run Verify: it measures your speakers again with the correction on, so you can see it working.\n",
            );
        }
        FormatId::EqualizerApo => {
            out.push_str(
                "1. Requires Equalizer APO 1.2.1 or newer. Install **Equalizer APO** (and optionally **Peace**) on Windows and enable it on your playback device using Equalizer APO's **Configurator**, then reboot if prompted.\n",
            );
            let _ = writeln!(
                out,
                "2. Copy `{primary}` into `C:\\Program Files\\EqualizerAPO\\config\\{primary}`."
            );
            let _ = writeln!(
                out,
                "3. Open the main `config.txt` in that same folder and add the line `Include: {primary}` at the end of it. This keeps your existing config; to undo, delete that line."
            );
            out.push_str(
                "4. Equalizer APO reloads `config.txt` automatically as soon as you save it.\n",
            );
            out.push_str(
                "5. Turn off any built-in Windows audio enhancements or vendor EQ apps (Dolby, Waves, Realtek EQ) so they do not stack with Equalizer APO.\n",
            );
            out.push_str(
                "6. Come back to Flatfield and run Verify: it measures your speakers again with the correction on, so you can see it working.\n",
            );
        }
        FormatId::Camilladsp => {
            out.push_str(
                "1. Requires CamillaDSP v4 or newer. Create your CamillaDSP folder if needed (for example `~/.config/camilladsp/`).\n",
            );
            let _ = writeln!(
                out,
                "2. Copy `{primary}` into `~/.config/camilladsp/{primary}`."
            );
            out.push_str(
                "3. Open the file in a text editor and update `devices.capture` and `devices.playback` to match your system's audio interface (keep `samplerate: 48000` unless you re-export at another rate).\n",
            );
            let _ = writeln!(
                out,
                "4. Start or restart CamillaDSP pointing at `~/.config/camilladsp/{primary}` (for example `systemctl --user restart camilladsp` or `camilladsp ~/.config/camilladsp/{primary}`)."
            );
            out.push_str(
                "5. Come back to Flatfield and run Verify: it measures your speakers again with the correction on, so you can see it working.\n",
            );
        }
        FormatId::GenericPeq => {
            let file_list = files
                .iter()
                .map(|f| format!("`{f}`"))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(out, "1. Locate your exported filter file(s): {file_list}.");
            out.push_str(
                "2. Open your equalizer or DSP app and import the REW-compatible filter text file for each channel (or `ALL_peq.txt` for a shared global EQ).\n",
            );
            // Each file's `Preamp:` line carries that speaker's level trim too.
            let channels = effective_channels(&q);
            let preamps: Vec<f64> = files
                .iter()
                .zip(&channels)
                .map(|(_, ch)| q.preamp_db + ch.gain_db)
                .collect();
            let each = files
                .iter()
                .zip(&preamps)
                .map(|(f, p)| {
                    format!(
                        "`{f}`: {} dB",
                        fmt_num(*p, profile.constraints.gain_decimals)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            let lowest = fmt_num(
                preamps.iter().copied().fold(q.preamp_db, f64::min),
                profile.constraints.gain_decimals,
            );
            let _ = writeln!(
                out,
                "3. Check that your app also applied each file's own `Preamp:` line ({each}). If your app ignores `Preamp:` lines, set that channel's input gain/preamp to the same value by hand; if it has only one preamp for all channels, use {lowest} dB (the speakers' level matching is then lost)."
            );
            out.push_str(
                "4. Come back to Flatfield and run Verify: it measures your speakers again with the correction on, so you can see it working.\n",
            );
        }
        FormatId::GraphicEq => {
            let file_list = files
                .iter()
                .map(|f| format!("`{f}`"))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(
                out,
                "1. Locate your exported GraphicEQ file(s): {file_list}."
            );
            out.push_str(
                "2. Import the file into your app:\n   - **Wavelet (Android):** AutoEq -> Import -> choose the `.txt` file.\n   - **Poweramp Equalizer:** Equalizer -> Import -> choose the `.txt` file.\n   - **Equalizer APO (Windows):** copy the file into `C:\\Program Files\\EqualizerAPO\\config\\` and add an `Include:` line pointing to it.\n",
            );
            out.push_str(
                "3. The clip-safe preamp is already baked into the curve values in the file, so you do not need to add a second preamp on top.\n",
            );
            out.push_str(
                "4. Come back to Flatfield and run Verify: it measures your speakers again with the correction on, so you can see it working.\n",
            );
        }
    }

    out
}
