//! Plain-language installation instruction sheets for every export target (SPEC §8). The
//! words live here once, as a [`Sheet`]; the Markdown sheet, the export README and the
//! export folder's web pages are all rendered from it.
//!
//! Flatfield is export-only (SPEC §13 decision 3): it writes files and clear instructions,
//! and never modifies system audio settings itself.

use std::fmt::Write as _;
use std::path::PathBuf;

use flatfield_dsp::correction::Correction;

use crate::format::{effective_channels, fmt_delay_ms, fmt_num, quantize_correction};
use crate::names::shell_quote;
use crate::{FormatId, Profile};

/// One app's install instructions. Text may hold `**bold**` and `` `code` `` marks.
#[derive(Clone, Debug, PartialEq)]
pub struct Sheet {
    pub title: String,
    pub intro: String,
    /// The "Before you start (important)" points.
    pub notes: Vec<String>,
    /// The numbered steps, in order.
    pub steps: Vec<Step>,
    /// How many dB to raise the volume by once the correction is on, as written in
    /// `notes`; `None` when the correction has no preamp.
    pub volume_raise_db: Option<String>,
}

/// One numbered step.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub text: String,
    /// A shell command to run for this step.
    pub command: Option<String>,
    /// Points under this step.
    pub points: Vec<String>,
}

impl Step {
    fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            command: None,
            points: Vec::new(),
        }
    }

    fn run(mut self, command: &str) -> Self {
        self.command = Some(command.to_string());
        self
    }
}

pub(crate) const NOTES_HEADING: &str = "Before you start (important)";
pub(crate) const STEPS_HEADING: &str = "Step-by-step instructions";

/// The one line every guide carries about where the correction belongs.
const SPEAKERS_ONLY: &str = "**This correction is for these speakers only.** It is made for the speakers you measured. Turn it off when you listen on headphones or any other speakers, or they will sound wrong.";

/// The last step of every guide: how to switch the correction off again.
fn turn_off_step(format: FormatId, device: &str) -> Step {
    let how = match format {
        FormatId::Pipewire => {
            "open your sound settings and pick your speakers' usual output instead of **{device}**. To remove it for good, delete the file from `~/.config/pipewire/pipewire.conf.d/` and restart PipeWire."
        }
        FormatId::Easyeffects => {
            "switch EasyEffects' global **bypass** on, or load a different preset. If you made an Autoload profile, delete it in the Presets window's **Autoload** tab."
        }
        FormatId::EqualizerApo => {
            "delete the `Include:` line from `config.txt` and save it, or put `#` in front of it. Equalizer APO reloads at once."
        }
        FormatId::Camilladsp => {
            "stop CamillaDSP, or start it without this file, and set your sound output back to your speakers' usual output."
        }
        FormatId::GenericPeq => {
            "switch the equalizer off in your app, or load its flat or default setting."
        }
        FormatId::GraphicEq => {
            "switch the equalizer off in your app, or pick its flat or default setting."
        }
        FormatId::SoundSource => {
            "in SoundSource, turn off the Headphone Equalizer on your speakers' output, or open its profile list and remove this profile."
        }
        FormatId::Convolver => {
            "in the app that loads the filter, bypass or remove the convolver (in EasyEffects, switch the global **bypass** on; in Equalizer APO, delete the `Include:` line; in PipeWire, pick your speakers' usual output instead of the convolver device; in CamillaDSP, stop it)."
        }
    };
    Step::new(format!(
        "**To turn the correction off:** {}",
        how.replace("{device}", device)
    ))
}

/// The note on getting the usual loudness back, the level being `amount` dB down.
pub(crate) fn raise_volume_note(amount: &str) -> String {
    format!(
        "**Getting your usual loudness:** with the correction on, turn your system volume (or your speakers' volume dial) up by about **{amount} dB**, then fine-tune by ear, since the filters change the tone too. Never go above 100% system volume, or loud sounds can clip; if you are already at 100%, this is as loud as these speakers play cleanly."
    )
}

/// The last part of the EasyEffects steps: what the one preset does about the volume
/// (its level, the limiter it carries, and a high-pass before the limiter when it has
/// one). It is a [`Step`] so that the README and the web page both show it.
fn volume_step(high_pass: bool) -> Step {
    let high_pass = if high_pass {
        "a steep high-pass filter well below the lowest bass your speakers play, then "
    } else {
        ""
    };
    let mut step = Step::new(format!(
        "**About the volume.** This preset plays as loud as is safe for every kind of music, and no louder: the correction's level is set so that even the loudest recordings do not clip. After the correction comes {high_pass}a **Limiter**: a safety net that stays idle on almost everything and only catches a rare peak just under 0 dB. Leave it on."
    ));
    step.points = [
        "If you want more bass and loudness at low volume, you can add EasyEffects' **Loudness** effect, but it moves the sound away from the curve you chose; that is a matter of taste.".to_string(),
        "Keep the EasyEffects window closed when you're not adjusting it: drawing its meters uses noticeable CPU, while the sound processing itself is light.".to_string(),
    ]
    .to_vec();
    step
}

/// What every convolver needs to know about the filter files.
fn convolver_notes() -> Vec<String> {
    vec![
        "**Which filter file:** there is a filter file for 48 kHz audio and one for 44.1 kHz (the name says which): use the one your audio runs at (most computers run at 48 kHz). Apps that need the rate to match exactly (Equalizer APO, CamillaDSP, most plugins) play nothing, or play wrong, with the other one.".to_string(),
        "**The \"low CPU\" files** are a shorter filter: a little less accurate in the deep bass, and less work for the processor (a slow computer or a small DSP). Use the others unless the app struggles.".to_string(),
        "**One file holds every speaker:** channel 1 is the left speaker's filter, channel 2 the right's. Load it as a stereo impulse (not \"true stereo\"), with no automatic gain or normalizing and fully wet (no dry signal mixed in).".to_string(),
        "**Hardware DSPs with FIR filters** (for example miniDSP): each model wants its own sample rate, length and file layout, and Flatfield does not write those yet; use the EQ files for those boxes.".to_string(),
    ]
}

/// The steps for every convolver app, each with its own file from `files`; `ee` is the
/// EasyEffects preset to use (empty without one) and `device` the name PipeWire shows.
fn convolver_steps(files: &[String], ee: &str, device: &str) -> Vec<Step> {
    let find = |end: &str| {
        files
            .iter()
            .find(|f| f.ends_with(end))
            .cloned()
            .unwrap_or_default()
    };
    let irs = find(".irs");
    let apo = find("for Equalizer APO.txt");
    let pw = find("for PipeWire.conf");
    let cdsp = find("for CamillaDSP.yml");
    let folder = format!("~/{}", crate::convolver::LINUX_FOLDER);
    let mut steps = Vec::new();
    if !ee.is_empty() {
        let mut step = Step::new(format!(
            "**EasyEffects (Linux):** open **EasyEffects**, click **Presets**, open the **Output** tab, click **Import** and choose `{ee}`. Then open the **Convolver** effect, click **Impulses** -> **Import** and choose `{irs}` (the 48 kHz filter, named the way EasyEffects wants). Last, click **Load** next to `{}`.",
            ee.strip_suffix(".json").unwrap_or(ee)
        ));
        step.points = vec![
            "To use it only on these speakers, open the **Autoload** tab in the Presets window, pick your speakers as the output device and this preset, and click **Create profile**.".to_string(),
        ];
        steps.push(step);
    }
    steps.push(
        Step::new(format!(
            "**PipeWire (Linux, nothing to install):** in a terminal opened in this folder, copy every `.wav` file into `{folder}` and `{pw}` into `~/.config/pipewire/pipewire.conf.d/`, restart PipeWire, then pick the output device named **{device} – convolver**."
        ))
        .run(&format!(
            "mkdir -p {folder} ~/.config/pipewire/pipewire.conf.d && cp *.wav {folder}/ && cp {} ~/.config/pipewire/pipewire.conf.d/ && systemctl --user restart pipewire pipewire-pulse wireplumber",
            shell_quote(&pw)
        )),
    );
    steps.push(Step::new(format!(
        "**Equalizer APO (Windows):** copy `{apo}` and every `.wav` file into `C:\\Program Files\\EqualizerAPO\\config\\` (Windows asks for **Administrator** permission), then add the line `Include: {apo}` at the end of `config.txt` there. It picks the file for your device's rate, 44.1 or 48 kHz. If your device runs at 88.2, 96 or 192 kHz, it would load nothing: use the file in the **Equalizer APO folder** instead, which works at any rate."
    )));
    steps.push(Step::new(format!(
        "**CamillaDSP (version 4 or newer):** copy every `.wav` file into `{folder}`, set the capture and playback devices in `{cdsp}`, and start CamillaDSP with it. It is set up for 48000 Hz; for 44100 Hz, change `samplerate` and put the 44.1 kHz file in its `filename` lines."
    )));
    let mut daw = Step::new(
        "**A convolver plugin in your music app (DAW) or player:** load the `.wav` for your project's sample rate into a convolution plugin (for example LSP Impulse Responses Stereo, or your DAW's own convolver), fully wet, no normalizing.",
    );
    daw.points = vec![
        "Put it on your **monitor output** (the speakers' output or the control-room path), **never on the master bus**, so the speaker correction never ends up in your mixes or exports.".to_string(),
    ];
    steps.push(daw);
    steps
}

impl Sheet {
    /// The sheet as Markdown.
    #[must_use]
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "# {}\n", self.title);
        let _ = writeln!(out, "{}\n", self.intro);
        let _ = writeln!(out, "## {NOTES_HEADING}\n");
        for note in &self.notes {
            let _ = writeln!(out, "- {note}");
        }
        let _ = writeln!(out, "\n## {STEPS_HEADING}\n");
        for (i, step) in self.steps.iter().enumerate() {
            let _ = writeln!(out, "{}. {}", i + 1, step.text);
            if let Some(command) = &step.command {
                let _ = writeln!(out, "   ```sh\n   {command}\n   ```");
            }
            for point in &step.points {
                let _ = writeln!(out, "   - {point}");
            }
        }
        out
    }
}

fn config_file_names(written_files: &[PathBuf]) -> Vec<String> {
    written_files
        .iter()
        .filter(|p| p.extension().and_then(|e| e.to_str()) != Some("md"))
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect()
}

fn delay_summary(correction: &Correction, profile: &Profile) -> Option<String> {
    let delayed: Vec<String> = effective_channels(correction)
        .into_iter()
        .filter(|ch| ch.delay_ms > 1e-9)
        .map(|ch| format!("{} ({} ms)", ch.name, fmt_delay_ms(ch.delay_ms)))
        .collect();
    if delayed.is_empty() {
        return None;
    }
    Some(if profile.constraints.delay {
        format!(
            "**Speaker alignment delay:** {} — already included in the exported file.",
            delayed.join(", ")
        )
    } else {
        format!(
            "**Speaker alignment delay (not supported here):** {} — this format cannot delay individual speakers, so those channels will not be time-aligned.",
            delayed.join(", ")
        )
    })
}

/// [`sheet`] as Markdown.
pub(crate) fn render(
    correction: &Correction,
    profile: &Profile,
    written_files: &[PathBuf],
    name: Option<&str>,
) -> String {
    sheet(correction, profile, written_files, name).to_markdown()
}

/// Build the plain-language instruction sheet for `profile`.
pub(crate) fn sheet(
    correction: &Correction,
    profile: &Profile,
    written_files: &[PathBuf],
    name: Option<&str>,
) -> Sheet {
    let device = name.unwrap_or("Flatfield Speaker Correction");
    let q = quantize_correction(correction, &profile.constraints);
    let files = config_file_names(written_files);
    let primary = files.first().map(String::as_str).unwrap_or("exported file");
    let preamp_str = fmt_num(q.preamp_db, profile.constraints.gain_decimals);
    let preamp_abs = fmt_num(q.preamp_db.abs(), profile.constraints.gain_decimals);
    let volume_raise_db = (q.preamp_db.abs() > 1e-9).then(|| preamp_abs.clone());
    // The one EasyEffects preset, where the format writes one.
    let preset_file = match profile.format {
        FormatId::Convolver => files
            .iter()
            .find(|f| f.ends_with(".json"))
            .map_or("", String::as_str),
        FormatId::Easyeffects => primary,
        _ => "",
    };

    // EasyEffects' own page must not tell its reader to turn EasyEffects off.
    let others = if matches!(profile.format, FormatId::Easyeffects | FormatId::Convolver) {
        "another equalizer in EasyEffects, another PipeWire filter chain, or Windows audio enhancements"
    } else {
        "EasyEffects, another PipeWire filter chain, or Windows audio enhancements"
    };
    let mut notes = vec![
        format!(
            "**Do not stack this on top of another EQ.** Turn off any other equalizer or sound enhancement first (for example {others}), or your speakers will be corrected twice and sound wrong."
        ),
        SPEAKERS_ONLY.to_string(),
        format!(
            "**Volume headroom (preamp):** This correction includes a **{preamp_str} dB** preamp to leave room for the boosts. Your maximum volume will be about {preamp_abs} dB quieter than before; the volume note below says how to get it back."
        ),
    ];
    notes.extend(volume_raise_db.as_deref().map(raise_volume_note));
    if matches!(
        profile.format,
        FormatId::Easyeffects | FormatId::EqualizerApo
    ) {
        notes.push(
            "**EasyEffects and the Equalizer APO file:** importing the per-speaker Equalizer APO file into EasyEffects loses the separate Left and Right filters, and the result can clip. In EasyEffects, use the EasyEffects preset (best, it keeps both speakers exact); if an app only has one EQ, use the file marked \"same EQ both speakers\".".to_string(),
        );
    }
    notes.push(match profile.format {
        FormatId::Camilladsp => {
            // Buffering from the emitted chunksize (1024) at the profile sample rate.
            let ms = 1024.0 / profile.constraints.sample_rate * 1000.0;
            format!(
                "**Added latency:** The EQ filters add no delay themselves; CamillaDSP's buffering (chunksize 1024 at {} Hz) adds about {:.0} ms.",
                profile.constraints.sample_rate as u64, ms
            )
        }
        FormatId::Pipewire => "**Added latency:** The EQ filters add no delay themselves; PipeWire's filter-chain adds a few milliseconds of buffering.".to_string(),
        FormatId::Easyeffects => "**Added latency:** The EQ filters add no delay themselves; EasyEffects adds a few milliseconds of buffering.".to_string(),
        FormatId::EqualizerApo | FormatId::GenericPeq | FormatId::GraphicEq | FormatId::SoundSource => {
            "**Added latency:** The EQ filters add no delay themselves, and this format adds none.".to_string()
        }
        FormatId::Convolver => "**Added latency:** The filters are minimum phase, so they add no delay of their own; the convolver app adds its usual buffering.".to_string(),
    });
    if profile.format == FormatId::Convolver {
        notes.extend(convolver_notes());
    }
    if profile.format == FormatId::GenericPeq {
        notes.push(
            "**Shelf filters:** the bass and treble shelves are written as `LSQ` and `HSQ`. Equalizer APO and PipeWire skip those without saying so, so for those two use their own files (the Equalizer APO and PipeWire folders), not this list.".to_string(),
        );
    }
    if profile.format == FormatId::SoundSource {
        notes.push(
            "**One EQ for both speakers:** SoundSource applies one EQ to the whole output, so it cannot give the left and right speakers their own filters. Use this file where the two speakers measure alike; for speakers that differ, the apps with a separate EQ per speaker (PipeWire, Equalizer APO, EasyEffects, CamillaDSP) keep each one exact.".to_string(),
        );
    }
    notes.extend(delay_summary(&q, profile));

    let file_list = files
        .iter()
        .map(|f| format!("`{f}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut steps = match profile.format {
        FormatId::Pipewire => vec![
            Step::new("Create the PipeWire config folder if it does not exist yet:")
                .run("mkdir -p ~/.config/pipewire/pipewire.conf.d"),
            Step::new(format!(
                "Copy `{primary}` into `~/.config/pipewire/pipewire.conf.d/{primary}`."
            )),
            Step::new("Restart PipeWire so it loads the new virtual speaker:")
                .run("systemctl --user restart pipewire pipewire-pulse wireplumber"),
            Step::new(format!(
                "Open your sound settings and pick **{device}** as your output device."
            )),
        ],
        FormatId::Easyeffects => {
            let preset = preset_file.strip_suffix(".json").unwrap_or(preset_file);
            vec![
                Step::new(format!(
                    "Open **EasyEffects**, click **Presets** (top left), open the **Output** tab, click the **Import** button and choose `{preset_file}`."
                )),
                Step::new(format!("Click **Load** next to `{preset}`.")),
                Step::new(
                    "Make sure EasyEffects' global bypass button is **off** (processing active) and no other equalizer plugin is added after it.",
                ),
                Step::new(format!(
                    "To use it only on these speakers, open the **Autoload** tab in the same window, pick your speakers as the output device and `{preset}` as the preset, and click **Create profile**. EasyEffects then loads it for these speakers and not for your headphones."
                )),
            ]
        }
        FormatId::EqualizerApo => vec![
            Step::new(
                "Requires Equalizer APO 1.2.1 or newer. Install **Equalizer APO** (and optionally **Peace**) on Windows and enable it on your playback device using Equalizer APO's **Configurator**, then reboot if prompted.",
            ),
            Step::new(format!(
                "Copy `{primary}` into `C:\\Program Files\\EqualizerAPO\\config\\{primary}`. Windows asks for **Administrator** permission to save into that folder; click **Continue** (or open your editor with **Run as administrator**)."
            )),
            Step::new(format!(
                "Open the main `config.txt` in that same folder (as Administrator) and add the line `Include: {primary}` at the end of it. This keeps your existing config. If you use **Peace**, it manages `config.txt` for you: add the line with Peace's **Commands** box instead of deleting any line of its own."
            )),
            Step::new("Equalizer APO reloads `config.txt` automatically as soon as you save it."),
            Step::new(
                "Turn off any built-in Windows audio enhancements or vendor EQ apps (Dolby, Waves, Realtek EQ) so they do not stack with Equalizer APO.",
            ),
        ],
        FormatId::Camilladsp => vec![
            Step::new(
                "Requires CamillaDSP v4 or newer. Create your CamillaDSP folder if needed (for example `~/.config/camilladsp/`).",
            ),
            Step::new(format!(
                "Copy `{primary}` into `~/.config/camilladsp/{primary}`."
            )),
            Step::new(
                "Open the file in a text editor and update `devices.capture` and `devices.playback` to match your system's audio interface (keep `samplerate: 48000`: the filters are made for that rate).",
            ),
            Step::new(format!(
                "Start or restart CamillaDSP pointing at `~/.config/camilladsp/{primary}` (for example `systemctl --user restart camilladsp` or `camilladsp ~/.config/camilladsp/{}`).",
                shell_quote(primary)
            )),
        ],
        FormatId::GenericPeq => {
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
            vec![
                Step::new(format!("Locate your exported filter file(s): {file_list}.")),
                Step::new(if files.len() > 1 {
                    "Open your equalizer or DSP app and import each speaker's REW-compatible filter text file into that speaker's channel; if your app has only one EQ, use the file marked \"same EQ both speakers\" instead."
                } else {
                    "Open your equalizer or DSP app and import the REW-compatible filter text file."
                }),
                Step::new(format!(
                    "Check that your app also applied each file's own `Preamp:` line ({each}). If your app ignores `Preamp:` lines, set that channel's input gain/preamp to the same value by hand; if it has only one preamp for all channels, use {lowest} dB (the speakers' level matching is then lost)."
                )),
            ]
        }
        FormatId::SoundSource => vec![
            Step::new("Install **SoundSource** from Rogue Amoeba on your Mac and open it."),
            Step::new(format!(
                "Open the **Headphone Equalizer** effect for your speakers' output in SoundSource, click **Add Other Profile…** and choose `{primary}`. SoundSource names the profile after the file, and you can rename it from **Manage Saved Profiles…**."
            )),
            Step::new(
                "Make sure the Headphone Equalizer is on, and that the profile you added is the one selected.",
            ),
        ],
        FormatId::Convolver => convolver_steps(&files, preset_file, device),
        FormatId::GraphicEq => {
            let mut import = Step::new("Import the file into your app:");
            import.points = [
                "**Wavelet (Android):** AutoEq -> Import -> choose the `.txt` file marked \"same EQ both speakers\" (Wavelet has one EQ for both speakers). Wavelet shows the file's name, and it evens out the loudness of what it imports.",
                "**Poweramp Equalizer:** Equalizer -> Import -> choose the `.txt` file.",
                "**Equalizer APO (Windows):** copy the file into `C:\\Program Files\\EqualizerAPO\\config\\` (as Administrator) and add an `Include:` line pointing to it. Equalizer APO has its own file with the left and right speakers kept apart; use that one when you can.",
            ]
            .map(String::from)
            .to_vec();
            vec![
                Step::new(format!(
                    "Locate your exported GraphicEQ file(s): {file_list}."
                )),
                import,
                Step::new(
                    "The headroom for the boosts is already in the curve values in the file, so do not add a second preamp on top.",
                ),
            ]
        }
    };
    // The EasyEffects preset: its steps end with what it does about the volume.
    if !preset_file.is_empty() {
        let high_pass = crate::has_high_pass(profile.format, written_files);
        steps.push(volume_step(high_pass));
    }
    steps.push(turn_off_step(profile.format, device));

    Sheet {
        title: format!("Installing your Flatfield correction: {}", profile.name),
        intro: "Flatfield only exports files and never changes your computer's audio settings on its own. Follow these steps to turn your correction on.".to_string(),
        notes,
        steps,
        volume_raise_db,
    }
}
