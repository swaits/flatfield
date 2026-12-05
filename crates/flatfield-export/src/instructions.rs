//! Plain-language installation instruction sheets for every export target (SPEC §8). The
//! words live here once, as a [`Sheet`]; the Markdown sheet, the export README and the
//! export folder's web pages are all rendered from it.
//!
//! Flatfield is export-only (SPEC §13 decision 3): it writes files and clear instructions,
//! and never modifies system audio settings itself.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use flatfield_dsp::correction::Correction;

use crate::format::{effective_channels, fmt_delay_ms, fmt_num, quantize_correction};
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

const VERIFY_STEP: &str = "Come back to Flatfield and run Verify: it measures your speakers again with the correction on, so you can see it working.";

/// The note on turning the volume back up by `amount` dB.
pub(crate) fn raise_volume_note(amount: &str) -> String {
    format!(
        "**Turn the volume back up:** once the correction is on, raise your system volume (or your speakers' volume dial) by about **{amount} dB** to make up for that cut, then fine-tune by ear, since the filters change the tone too. Never go above 100% system volume, or loud sounds can clip."
    )
}

/// Whether the "with volume back" preset at `path` holds a high-pass. It holds none with a
/// subwoofer or on speakers that play near full range, and the text must not claim one;
/// nor where there is no preset to read.
pub(crate) fn has_high_pass(path: &Path) -> bool {
    matches!(crate::read_volume_back(path), Ok(Some(v)) if v.high_pass_hz.is_some())
}

/// The optional last part of the EasyEffects steps: the "with volume back" preset
/// (`preset`, its name in EasyEffects) wins back most of the `cut` dB the preamp takes
/// away, with a limiter behind it (and a high-pass before the limiter when the preset
/// has one). It is a [`Step`] so that the README and the web page both show it.
fn volume_back_step(cut: &str, preset: &str, high_pass: bool) -> Step {
    let high_pass = if high_pass {
        "a gentle high-pass filter well below the lowest bass your speakers play, then "
    } else {
        ""
    };
    let mut step = Step::new(format!(
        "**Optional: get the volume back.** The correction turns everything down by about **{cut} dB** so boosted frequencies never clip. The easy way to win most of that back: load `{preset}` instead (copy it into the same folder). It is the same correction, then {high_pass}a **Limiter** that turns the level back up and only catches the rare loud peak just under 0 dB."
    ));
    step.points = [
        "Before you run Verify, switch back to the exact preset (or turn the extra effects off), so Verify measures the correction alone.".to_string(),
        "If you want more bass and loudness at low volume, you can add EasyEffects' **Loudness** effect, but it moves the sound away from the curve you chose; that is a matter of taste.".to_string(),
        "Keep the EasyEffects window closed when you're not adjusting it: drawing its meters uses noticeable CPU, while the sound processing itself is light.".to_string(),
    ]
    .to_vec();
    step
}

/// What every convolver needs to know about the filter files.
fn convolver_notes() -> Vec<String> {
    let rates = crate::convolver::RATES
        .map(|r| r.to_string())
        .join(" Hz and ");
    vec![
        format!("**Which filter file:** each sound has a filter file at {rates} Hz: use the one your audio runs at (most computers run at 48000 Hz). Apps that need the rate to match exactly (Equalizer APO, CamillaDSP, most plugins) play nothing, or play wrong, with the other one."),
        "**The \"– light\" files** are half the length: less work for a slow computer or a small DSP, and still within 0.05 dB of the correction from your speakers' lowest bass up. Use the standard ones unless the app struggles.".to_string(),
        "**One file holds every speaker:** channel 1 is the left speaker's filter, channel 2 the right's. Load it as a stereo impulse (not \"true stereo\"), with no automatic gain or normalizing and fully wet (no dry signal mixed in).".to_string(),
        "**Hardware DSPs with FIR filters** (for example miniDSP): each model wants its own sample rate, length and file layout, and Flatfield does not write those yet; use the EQ files for those boxes.".to_string(),
    ]
}

/// The steps for every convolver app, each with its own file from `files`.
fn convolver_steps(files: &[String]) -> Vec<Step> {
    let find = |end: &str| {
        files
            .iter()
            .find(|f| f.ends_with(end) && !f.contains(crate::VOLUME_BACK_SUFFIX))
            .cloned()
            .unwrap_or_default()
    };
    let irs = find(".irs");
    let ee = find(".json");
    let apo = find(" – Equalizer APO.txt");
    let pw = find(" – PipeWire.conf");
    let cdsp = find(" – CamillaDSP.yml");
    let folder = format!("~/{}", crate::convolver::LINUX_FOLDER);
    let mut steps = Vec::new();
    if !ee.is_empty() {
        let mut step = Step::new(format!(
            "**EasyEffects (Linux):** copy `{irs}` (the 48000 Hz filter, named the way EasyEffects wants) into EasyEffects' impulse folder and `{ee}` into its output preset folder, then in EasyEffects click **Presets** -> **Output** and **Load** `{}`.",
            ee.strip_suffix(".json").unwrap_or(&ee)
        ))
        .run(&format!(
            "mkdir -p ~/.local/share/easyeffects/irs ~/.local/share/easyeffects/output && cp \"{irs}\" ~/.local/share/easyeffects/irs/ && cp \"{ee}\" ~/.local/share/easyeffects/output/"
        ));
        step.points = vec![
            "Those are EasyEffects 8's folders; EasyEffects 7.x uses `~/.config/easyeffects/irs` and `~/.config/easyeffects/output`, the Flatpak `~/.var/app/com.github.wwmm.easyeffects/config/easyeffects/` with the same two folders.".to_string(),
        ];
        steps.push(step);
    }
    steps.push(
        Step::new(format!(
            "**PipeWire (Linux, nothing to install):** copy every `.wav` file into `{folder}` and `{pw}` into `~/.config/pipewire/pipewire.conf.d/`, restart PipeWire, then pick the output device ending in **(convolver)**."
        ))
        .run(&format!(
            "mkdir -p {folder} ~/.config/pipewire/pipewire.conf.d && cp *.wav {folder}/ && cp \"{pw}\" ~/.config/pipewire/pipewire.conf.d/ && systemctl --user restart pipewire pipewire-pulse wireplumber"
        )),
    );
    steps.push(Step::new(format!(
        "**Equalizer APO (Windows):** copy `{apo}` and every `.wav` file into `C:\\Program Files\\EqualizerAPO\\config\\`, then add the line `Include: {apo}` at the end of `config.txt` there. It picks the file for your device's rate (44100 or 48000 Hz)."
    )));
    steps.push(Step::new(format!(
        "**CamillaDSP:** copy every `.wav` file into `{folder}`, set the capture and playback devices in `{cdsp}` (keep `samplerate` at 48000 or 44100), and start CamillaDSP with it."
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
    let device = match name {
        Some(n) => format!("Flatfield Speaker Correction – {n}"),
        None => "Flatfield Speaker Correction".to_string(),
    };
    let q = quantize_correction(correction, &profile.constraints);
    let files = config_file_names(written_files);
    let primary = files.first().map(String::as_str).unwrap_or("exported file");
    let preamp_str = fmt_num(q.preamp_db, profile.constraints.gain_decimals);
    let preamp_abs = fmt_num(q.preamp_db.abs(), profile.constraints.gain_decimals);
    let volume_raise_db = (q.preamp_db.abs() > 1e-9).then(|| preamp_abs.clone());

    let mut notes = vec![
        "**Do not stack this on top of another EQ.** Turn off any other equalizer or sound enhancement first (for example EasyEffects, another PipeWire filter chain, or Windows audio enhancements), or your speakers will be corrected twice and sound wrong.".to_string(),
        format!(
            "**Volume headroom (preamp):** This correction includes a **{preamp_str} dB** preamp so boosted frequencies never distort or clip. Your maximum volume will be about {preamp_abs} dB quieter than before — that is normal and safe."
        ),
    ];
    notes.extend(volume_raise_db.as_deref().map(raise_volume_note));
    if matches!(
        profile.format,
        FormatId::Easyeffects | FormatId::EqualizerApo
    ) {
        notes.push(
            "**EasyEffects and the Equalizer APO file:** importing the per-speaker Equalizer APO file into EasyEffects loses the separate Left and Right filters, and the result can clip. In EasyEffects, use the EasyEffects preset (best, it keeps both speakers exact); if an app only has one EQ, use the file marked \"(one EQ for both speakers)\".".to_string(),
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
        FormatId::EqualizerApo | FormatId::GenericPeq | FormatId::GraphicEq => {
            "**Added latency:** The EQ filters add no delay themselves, and this format adds none.".to_string()
        }
        FormatId::Convolver => "**Added latency:** The filters are minimum phase, so they add no delay of their own; the convolver app adds its usual buffering.".to_string(),
    });
    if profile.format == FormatId::Convolver {
        notes.extend(convolver_notes());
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
            let preset = primary.strip_suffix(".json").unwrap_or(primary);
            vec![
                Step::new("Make sure the EasyEffects output preset folder for your version exists (EasyEffects 8.x: `~/.local/share/easyeffects/output`, EasyEffects 7.x: `~/.config/easyeffects/output`, Flatpak: `~/.var/app/com.github.wwmm.easyeffects/config/easyeffects/output`):")
                    .run("mkdir -p ~/.local/share/easyeffects/output"),
                Step::new(format!(
                    "Copy `{primary}` into that folder (for example `~/.local/share/easyeffects/output/{primary}`)."
                )),
                Step::new(format!(
                    "Open **EasyEffects**, click **Presets** (top left) -> **Output**, and click **Load** next to `{preset}`."
                )),
                Step::new("Make sure EasyEffects' global bypass button is **off** (processing active) and no other equalizer plugin is added after it."),
            ]
        }
        FormatId::EqualizerApo => vec![
            Step::new(
                "Requires Equalizer APO 1.2.1 or newer. Install **Equalizer APO** (and optionally **Peace**) on Windows and enable it on your playback device using Equalizer APO's **Configurator**, then reboot if prompted.",
            ),
            Step::new(format!(
                "Copy `{primary}` into `C:\\Program Files\\EqualizerAPO\\config\\{primary}`."
            )),
            Step::new(format!(
                "Open the main `config.txt` in that same folder and add the line `Include: {primary}` at the end of it. This keeps your existing config; to undo, delete that line."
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
                "Open the file in a text editor and update `devices.capture` and `devices.playback` to match your system's audio interface (keep `samplerate: 48000` unless you re-export at another rate).",
            ),
            Step::new(format!(
                "Start or restart CamillaDSP pointing at `~/.config/camilladsp/{primary}` (for example `systemctl --user restart camilladsp` or `camilladsp ~/.config/camilladsp/{primary}`)."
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
                    "Open your equalizer or DSP app and import each speaker's REW-compatible filter text file into that speaker's channel; if your app has only one EQ, use the file marked \"(one EQ for both speakers)\" instead."
                } else {
                    "Open your equalizer or DSP app and import the REW-compatible filter text file."
                }),
                Step::new(format!(
                    "Check that your app also applied each file's own `Preamp:` line ({each}). If your app ignores `Preamp:` lines, set that channel's input gain/preamp to the same value by hand; if it has only one preamp for all channels, use {lowest} dB (the speakers' level matching is then lost)."
                )),
            ]
        }
        FormatId::Convolver => convolver_steps(&files),
        FormatId::GraphicEq => {
            let mut import = Step::new("Import the file into your app:");
            import.points = [
                "**Wavelet (Android):** AutoEq -> Import -> choose the `.txt` file.",
                "**Poweramp Equalizer:** Equalizer -> Import -> choose the `.txt` file.",
                "**Equalizer APO (Windows):** copy the file into `C:\\Program Files\\EqualizerAPO\\config\\` and add an `Include:` line pointing to it.",
            ]
            .map(String::from)
            .to_vec();
            vec![
                Step::new(format!(
                    "Locate your exported GraphicEQ file(s): {file_list}."
                )),
                import,
                Step::new(
                    "The clip-safe preamp is already baked into the curve values in the file, so you do not need to add a second preamp on top.",
                ),
            ]
        }
    };
    steps.push(Step::new(VERIFY_STEP));
    // The EasyEffects preset that has a "with volume back" one beside it.
    let exact = match profile.format {
        FormatId::Convolver => files
            .iter()
            .find(|f| f.ends_with(".json"))
            .map(String::as_str),
        FormatId::Easyeffects => Some(primary),
        _ => None,
    };
    if let (Some(exact), Some(cut)) = (exact, volume_raise_db.as_deref()) {
        let file = crate::volume_back_file_name(exact);
        let high_pass = written_files
            .first()
            .and_then(|p| p.parent())
            .is_some_and(|dir| has_high_pass(&dir.join(&file)));
        let preset = file.strip_suffix(".json").unwrap_or(&file);
        steps.push(volume_back_step(cut, preset, high_pass));
    }

    Sheet {
        title: format!("Installing your Flatfield correction: {}", profile.name),
        intro: "Flatfield only exports files and never changes your computer's audio settings on its own. Follow these steps to turn your correction on.".to_string(),
        notes,
        steps,
        volume_raise_db,
    }
}
