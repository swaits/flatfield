//! Export step screen (SPEC §4 step 7, §8, §8.1).
//!
//! Lets the person pick one or more export apps from a checklist of plain names
//! with a one-line description and how close each app can get to the best possible
//! correction (`realize` with that profile's `Constraints`). PipeWire is pre-ticked
//! on Linux. Saves files to a chosen folder (default `~/Documents/Flatfield/<date> <scenario>/`),
//! runs the round-trip `verify` check on each exported target, and displays the
//! written file list, round-trip check result in plain words, readable installation
//! instructions, and an "Open folder" button. If one export refuses (e.g. EasyEffects
//! when Left and Right need separate level trims), its plain message is shown while
//! the other selected targets still save.

use crate::Scenario;
use crate::icons::{paint_status_dot, paint_warn_glyph};
use crate::review::{SolvedReview, lower_thread_priority, realize_profiles};
use crate::theme::{
    CARD_GUTTER, CARD_PADDING, MIN_HIT_TARGET, PRIMARY_BTN_HEIGHT, PRIMARY_BTN_MIN_WIDTH,
    RADIUS_CARD, RADIUS_CHIP, SPACE_MD, SPACE_SM, SPACE_XS, Tokens, heading_style,
};
use egui::{
    Align, CornerRadius, Frame, Layout, Margin, RichText, Stroke, TextEdit, TextStyle, vec2,
};
use flatfield_dsp::optimize::Realized;
use flatfield_export::{FormatId, Profile, VerificationReport};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Result of saving one export profile.
#[derive(Clone, Debug)]
pub struct SavedProfileResult {
    pub profile_id: String,
    pub profile_name: String,
    pub plain_name: String,
    /// `Ok` when exported; `Err` with plain refusal message when refused.
    pub outcome: Result<SavedProfileSuccess, String>,
}

/// Files, round-trip check report, and instruction sheet for one saved profile.
#[derive(Clone, Debug)]
pub struct SavedProfileSuccess {
    pub written_files: Vec<PathBuf>,
    pub verification: Result<VerificationReport, String>,
    pub instructions_markdown: String,
}

/// State of the Export step screen.
pub struct ExportState {
    profiles: Vec<Profile>,
    selected_ids: BTreeSet<String>,
    folder_text: String,
    scenario_in_folder: Scenario,
    results: Vec<SavedProfileResult>,
    active_instruction_tab: usize,
    folder_open_note: Option<String>,
    /// Each app's own realization of the solved correction (its limits, §7.5), with the
    /// Review solve it belongs to.
    realized: BTreeMap<String, Realized>,
    realized_for: Option<u64>,
    /// A background realization in flight, for the Review solve with this generation.
    pending: Option<(u64, Arc<Mutex<Option<BTreeMap<String, Realized>>>>)>,
    /// Test hook: save this correction for every app instead of the solved one.
    override_correction: Option<flatfield_dsp::correction::Correction>,
}

impl Default for ExportState {
    fn default() -> Self {
        Self::new(Scenario::Laptop)
    }
}

impl ExportState {
    #[must_use]
    pub fn new(scenario: Scenario) -> Self {
        let profiles = flatfield_export::list_profiles()
            .unwrap_or_else(|_| flatfield_export::builtin_profiles());
        let mut selected_ids = BTreeSet::new();
        if cfg!(target_os = "linux") && profiles.iter().any(|p| p.id == "pipewire") {
            selected_ids.insert("pipewire".to_string());
        } else if let Some(first) = profiles.first() {
            selected_ids.insert(first.id.clone());
        }

        Self {
            profiles,
            selected_ids,
            folder_text: default_export_folder(scenario)
                .to_string_lossy()
                .into_owned(),
            scenario_in_folder: scenario,
            results: Vec::new(),
            active_instruction_tab: 0,
            folder_open_note: None,
            realized: BTreeMap::new(),
            realized_for: None,
            pending: None,
            override_correction: None,
        }
    }

    /// Update the default export folder if the scenario changed and the person hasn't saved yet.
    pub fn sync_scenario(&mut self, scenario: Scenario) {
        if self.scenario_in_folder != scenario && self.results.is_empty() {
            self.scenario_in_folder = scenario;
            self.folder_text = default_export_folder(scenario)
                .to_string_lossy()
                .into_owned();
        }
    }

    #[must_use]
    pub fn profiles(&self) -> &[Profile] {
        &self.profiles
    }

    #[must_use]
    pub fn is_selected(&self, profile_id: &str) -> bool {
        self.selected_ids.contains(profile_id)
    }

    pub fn set_selected(&mut self, profile_id: &str, selected: bool) {
        if selected {
            self.selected_ids.insert(profile_id.to_string());
        } else {
            self.selected_ids.remove(profile_id);
        }
    }

    #[must_use]
    pub fn folder(&self) -> PathBuf {
        expand_tilde(&self.folder_text)
    }

    pub fn set_folder(&mut self, path: impl AsRef<Path>) {
        self.folder_text = path.as_ref().to_string_lossy().into_owned();
    }

    #[must_use]
    pub fn results(&self) -> &[SavedProfileResult] {
        &self.results
    }

    #[must_use]
    pub fn has_saved(&self) -> bool {
        self.results.iter().any(|r| r.outcome.is_ok())
    }

    /// Test hook: save `correction` for every ticked app instead of the solved one
    /// (e.g. to give Left and Right different levels so EasyEffects refuses).
    #[doc(hidden)]
    pub fn set_override_correction(&mut self, correction: Option<flatfield_dsp::correction::Correction>) {
        self.override_correction = correction;
    }

    /// The realization of the solved correction under one app's limits, once worked out.
    #[must_use]
    pub fn realization(&self, profile_id: &str) -> Option<&Realized> {
        self.realized.get(profile_id)
    }

    /// True while the per-app numbers for the current correction are being worked out.
    #[must_use]
    pub fn is_preparing(&self) -> bool {
        self.pending.is_some()
    }

    /// True when every app's realization matches this solve.
    #[must_use]
    pub fn is_ready_for(&self, solved: &SolvedReview) -> bool {
        self.realized_for == Some(solved.generation)
    }

    /// Collect a finished background realization and start one when the correction changed.
    /// Runs on the Export screen only, so Review's own solve never competes with it.
    pub fn poll(&mut self, ctx: &egui::Context, solved: &SolvedReview) {
        if let Some((generation, slot)) = &self.pending {
            let done = slot.lock().ok().and_then(|mut g| g.take());
            if let Some(map) = done {
                if *generation == solved.generation {
                    self.realized = map;
                    self.realized_for = Some(*generation);
                }
                self.pending = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(50));
                return;
            }
        }
        if self.realized_for == Some(solved.generation) {
            return;
        }
        let solved = solved.clone();
        let profiles = self.profiles.clone();
        let generation = solved.generation;
        let slot = Arc::new(Mutex::new(None));
        let slot_tx = Arc::clone(&slot);
        let ctx_tx = ctx.clone();
        std::thread::spawn(move || {
            lower_thread_priority();
            let map = realize_profiles(&solved, &profiles);
            if let Ok(mut g) = slot_tx.lock() {
                *g = Some(map);
            }
            ctx_tx.request_repaint();
        });
        self.pending = Some((generation, slot));
        ctx.request_repaint_after(Duration::from_millis(50));
    }

    /// Save all ticked export profiles into `self.folder()` and verify each one.
    /// Does nothing until each app's realization for this `solved` is ready.
    pub fn save_files(&mut self, solved: &SolvedReview) {
        if !self.is_ready_for(solved) {
            return;
        }
        let out_dir = self.folder();
        self.results.clear();
        self.folder_open_note = None;

        for profile in &self.profiles {
            if !self.selected_ids.contains(&profile.id) {
                continue;
            }
            let plain = plain_profile_name(profile).to_string();
            let corr = if let Some(ov) = &self.override_correction {
                ov.clone()
            } else if let Some(realized) = self.realized.get(&profile.id) {
                realized.correction.clone()
            } else {
                solved.primary.correction.clone()
            };

            let outcome = match flatfield_export::export(&corr, profile, &out_dir) {
                Ok(written_files) => {
                    let verification = flatfield_export::verify(&corr, profile, &written_files)
                        .map_err(|e| e.to_string());
                    let instructions_markdown =
                        flatfield_export::instructions(&corr, profile, &written_files);
                    Ok(SavedProfileSuccess {
                        written_files,
                        verification,
                        instructions_markdown,
                    })
                }
                Err(err) => Err(err.to_string()),
            };

            self.results.push(SavedProfileResult {
                profile_id: profile.id.clone(),
                profile_name: profile.name.clone(),
                plain_name: plain,
                outcome,
            });
        }

        // Default the instruction tab to the first succeeded export.
        self.active_instruction_tab = self
            .results
            .iter()
            .position(|r| r.outcome.is_ok())
            .unwrap_or(0);
    }

    /// How close an app can get to the best possible correction, from `realize` with that
    /// app's own limits. Reads "Working it out…" until the background job has it.
    #[must_use]
    pub fn closeness_line(&self, solved: &SolvedReview, profile: &Profile) -> String {
        if !self.is_ready_for(solved) {
            return "Working it out…".to_string();
        }
        let Some(realized) = self.realized.get(&profile.id) else {
            return "Working it out…".to_string();
        };
        let worst = realized
            .channels
            .iter()
            .map(|c| c.error_vs_ideal_db)
            .fold(0.0f64, f64::max);
        format!("Within ±{worst:.1} dB of the best possible correction")
    }

    /// Draw the Export step screen.
    pub fn draw(
        &mut self,
        ui: &mut egui::Ui,
        tokens: &Tokens,
        solved: Option<&SolvedReview>,
        compact: bool,
    ) {
        let pad = if compact { 12 } else { CARD_PADDING as i8 };
        let gutter = if compact { 8.0 } else { CARD_GUTTER };

        let Some(solved) = solved else {
            card_frame(tokens, pad).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_min_height(160.0);
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("Measure at least one spot and review your correction before exporting.")
                            .color(tokens.text_muted),
                    );
                });
            });
            return;
        };

        self.poll(ui.ctx(), solved);

        // 1. Checklist of export profiles.
        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Apps and formats")
                    .text_style(heading_style())
                    .color(tokens.text),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "Pick the app you use for sound. Flatfield optimizes a separate file for each one's exact limits.",
                )
                .text_style(TextStyle::Small)
                .color(tokens.text_muted),
            );
            ui.add_space(SPACE_SM);

            for (idx, profile) in self.profiles.iter().enumerate() {
                if idx > 0 {
                    ui.add_space(SPACE_XS);
                }
                let mut ticked = self.selected_ids.contains(&profile.id);
                let plain = plain_profile_name(profile);
                let desc = plain_profile_description(profile);
                let closeness = self.closeness_line(solved, profile);

                let changed = draw_profile_row(
                    ui,
                    tokens,
                    &mut ticked,
                    plain,
                    desc,
                    &closeness,
                );
                if changed {
                    if ticked {
                        self.selected_ids.insert(profile.id.clone());
                    } else {
                        self.selected_ids.remove(&profile.id);
                    }
                }
            }
        });

        ui.add_space(gutter);

        // 2. Folder picker + "Save files" button.
        let mut trigger_save = false;
        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Where to save")
                    .text_style(heading_style())
                    .color(tokens.text),
            );
            ui.add_space(SPACE_XS);

            ui.horizontal(|ui| {
                let lbl = ui.label(
                    RichText::new("Folder")
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                );
                let edit_w = (ui.available_width() - PRIMARY_BTN_MIN_WIDTH - SPACE_MD).max(200.0);
                ui.add_sized(
                    vec2(edit_w, MIN_HIT_TARGET + 4.0),
                    TextEdit::singleline(&mut self.folder_text),
                )
                .labelled_by(lbl.id);

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let can_save = !self.selected_ids.is_empty()
                        && !self.folder_text.trim().is_empty()
                        && self.is_ready_for(solved);
                    let save_btn = egui::Button::new(
                        RichText::new("Save files").color(tokens.accent_on).strong(),
                    )
                    .fill(tokens.accent)
                    .corner_radius(CornerRadius::same(RADIUS_CARD))
                    .min_size(vec2(PRIMARY_BTN_MIN_WIDTH, PRIMARY_BTN_HEIGHT));
                    if ui.add_enabled(can_save, save_btn).clicked() {
                        trigger_save = true;
                    }
                });
            });
        });

        if trigger_save {
            self.save_files(solved);
        }

        // 3. After saving: files written, round-trip check results, refusals, Open folder,
        // and the instruction sheet.
        if !self.results.is_empty() {
            ui.add_space(gutter);
            self.draw_saved_results(ui, tokens, pad, gutter);
        }
    }

    fn draw_saved_results(&mut self, ui: &mut egui::Ui, tokens: &Tokens, pad: i8, gutter: f32) {
        let out_dir = self.folder();
        let mut open_clicked = false;

        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Saved files")
                        .text_style(heading_style())
                        .color(tokens.text),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let open_btn =
                        egui::Button::new("Open folder").min_size(vec2(120.0, MIN_HIT_TARGET));
                    if ui.add(open_btn).clicked() {
                        open_clicked = true;
                    }
                });
            });
            ui.add_space(SPACE_XS);
            ui.label(
                RichText::new(format!("Folder: {}", out_dir.display()))
                    .text_style(TextStyle::Small)
                    .monospace()
                    .color(tokens.text_muted),
            );
            if let Some(note) = &self.folder_open_note {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(note)
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                );
            }
            ui.add_space(SPACE_SM);

            for (idx, res) in self.results.iter().enumerate() {
                if idx > 0 {
                    ui.add_space(SPACE_XS);
                }
                match &res.outcome {
                    Ok(ok) => {
                        Frame::new()
                            .fill(tokens.surface_input)
                            .stroke(Stroke::new(1.0, tokens.border))
                            .corner_radius(CornerRadius::same(RADIUS_CHIP))
                            .inner_margin(Margin::symmetric(12, 10))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    let passed = ok.verification.as_ref().is_ok_and(|v| v.passed);
                                    paint_status_dot(
                                        ui,
                                        8.0,
                                        if passed { tokens.ok } else { tokens.warn },
                                    );
                                    ui.label(
                                        RichText::new(&res.plain_name).strong().color(tokens.text),
                                    );
                                    ui.label(RichText::new("—").color(tokens.text_muted));
                                    let check_text = plain_verification_text(&ok.verification);
                                    ui.label(
                                        RichText::new(check_text)
                                            .text_style(TextStyle::Small)
                                            .color(tokens.text),
                                    );
                                });
                                ui.add_space(4.0);
                                for path in &ok.written_files {
                                    let file_name = path.file_name().map_or_else(
                                        || path.display().to_string(),
                                        |n| n.to_string_lossy().into_owned(),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "• {file_name}  ({})",
                                            path.display()
                                        ))
                                        .text_style(TextStyle::Small)
                                        .monospace()
                                        .color(tokens.text_muted),
                                    );
                                }
                            });
                    }
                    Err(refusal) => {
                        Frame::new()
                            .fill(tokens.accent_tint)
                            .stroke(Stroke::new(1.0, tokens.border))
                            .corner_radius(CornerRadius::same(RADIUS_CHIP))
                            .inner_margin(Margin::symmetric(12, 10))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    paint_warn_glyph(ui, 16.0, tokens.warn);
                                    ui.vertical(|ui| {
                                        ui.label(
                                            RichText::new(format!(
                                                "{} — not saved",
                                                res.plain_name
                                            ))
                                            .strong()
                                            .color(tokens.text),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(refusal).color(tokens.text),
                                            )
                                            .wrap(),
                                        );
                                    });
                                });
                            });
                    }
                }
            }
        });

        if open_clicked {
            self.folder_open_note = Some(format!("Folder path: {}", out_dir.display()));
            // The OS file manager (eframe handles the URL natively; the offscreen
            // test harness discards it, so tests never pop up a window).
            ui.ctx().open_url(egui::OpenUrl::new_tab(format!(
                "file://{}",
                out_dir.display()
            )));
        }

        // 4. Instruction sheet card for succeeded exports.
        let succeeded: Vec<(usize, &SavedProfileResult, &SavedProfileSuccess)> = self
            .results
            .iter()
            .enumerate()
            .filter_map(|(i, r)| r.outcome.as_ref().ok().map(|ok| (i, r, ok)))
            .collect();

        if !succeeded.is_empty() {
            ui.add_space(gutter);
            card_frame(tokens, pad).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("How to turn it on")
                            .text_style(heading_style())
                            .color(tokens.text),
                    );
                    if succeeded.len() > 1 {
                        ui.add_space(SPACE_SM);
                        for &(idx, r, _) in &succeeded {
                            let selected = self.active_instruction_tab == idx;
                            if ui
                                .selectable_label(selected, format!("{} steps", r.plain_name))
                                .clicked()
                            {
                                self.active_instruction_tab = idx;
                            }
                        }
                    }
                });
                ui.add_space(SPACE_SM);

                let active = succeeded
                    .iter()
                    .find(|&&(idx, _, _)| idx == self.active_instruction_tab)
                    .copied()
                    .unwrap_or(succeeded[0]);

                draw_readable_markdown(ui, tokens, &active.2.instructions_markdown);
            });
        }
    }
}

fn draw_profile_row(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    ticked: &mut bool,
    plain_name: &str,
    description: &str,
    closeness: &str,
) -> bool {
    let mut changed = false;
    let fill = if *ticked {
        tokens.accent_tint
    } else {
        tokens.surface_input
    };
    let stroke = if *ticked {
        Stroke::new(1.5, tokens.accent)
    } else {
        Stroke::new(1.0, tokens.border)
    };

    Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let cb = ui.checkbox(
                    ticked,
                    RichText::new(plain_name).strong().color(tokens.text),
                );
                if cb.changed() {
                    changed = true;
                }
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("— {description}")).color(tokens.text_muted),
                    )
                    .truncate(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(closeness)
                            .text_style(TextStyle::Small)
                            .monospace()
                            .color(if *ticked {
                                tokens.accent_text
                            } else {
                                tokens.text_muted
                            }),
                    );
                });
            });
        });
    changed
}

/// Render the Markdown instruction sheet cleanly into readable headings, bullet points,
/// numbered steps, and code blocks without raw Markdown clutter.
fn draw_readable_markdown(ui: &mut egui::Ui, tokens: &Tokens, md: &str) {
    let mut in_code_block = false;
    let mut code_lines: Vec<&str> = Vec::new();

    for raw_line in md.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") {
            if in_code_block {
                let code = code_lines.join("\n");
                code_lines.clear();
                in_code_block = false;
                Frame::new()
                    .fill(tokens.surface_input)
                    .stroke(Stroke::new(1.0, tokens.border))
                    .corner_radius(CornerRadius::same(RADIUS_CHIP))
                    .inner_margin(Margin::symmetric(12, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new(code)
                                .monospace()
                                .size(13.0)
                                .color(tokens.text),
                        );
                    });
                ui.add_space(4.0);
            } else {
                in_code_block = true;
            }
            continue;
        }

        if in_code_block {
            code_lines.push(trimmed);
            continue;
        }

        if trimmed.is_empty() {
            ui.add_space(4.0);
            continue;
        }

        let clean = strip_inline_markdown(trimmed);
        if let Some(h1) = clean.strip_prefix("# ") {
            ui.label(
                RichText::new(h1)
                    .text_style(heading_style())
                    .color(tokens.text),
            );
            ui.add_space(4.0);
        } else if let Some(h2) = clean.strip_prefix("## ") {
            ui.add_space(4.0);
            ui.label(RichText::new(h2).strong().color(tokens.text));
            ui.add_space(2.0);
        } else if let Some(bullet) = clean.strip_prefix("- ") {
            ui.horizontal_top(|ui| {
                ui.label(RichText::new("•").color(tokens.accent_text));
                ui.add(egui::Label::new(RichText::new(bullet).color(tokens.text)).wrap());
            });
        } else {
            ui.add(egui::Label::new(RichText::new(clean).color(tokens.text)).wrap());
        }
    }
}

fn strip_inline_markdown(s: &str) -> String {
    s.replace("**", "").replace('`', "")
}

/// Plain name for an export profile (no platform or technical parentheticals).
#[must_use]
pub fn plain_profile_name(profile: &Profile) -> &str {
    match profile.format {
        FormatId::Pipewire => "PipeWire",
        FormatId::Easyeffects => "EasyEffects",
        FormatId::EqualizerApo => "Equalizer APO",
        FormatId::Camilladsp => "CamillaDSP",
        FormatId::GenericPeq => "Filter text file",
        FormatId::GraphicEq => "GraphicEQ curve",
    }
}

/// Plain one-line description of what an export profile is for.
#[must_use]
pub fn plain_profile_description(profile: &Profile) -> &'static str {
    match profile.format {
        FormatId::Pipewire => "built into Linux, works with every app",
        FormatId::Easyeffects => "desktop sound effects app for Linux",
        FormatId::EqualizerApo => "system-wide sound equalizer for Windows (and Peace)",
        FormatId::Camilladsp => "flexible audio processor for Linux, macOS, and Raspberry Pi",
        FormatId::GenericPeq => "numbered filter list for apps that import text filters",
        FormatId::GraphicEq => "127-band curve for Wavelet, Poweramp, and Equalizer APO",
    }
}

fn plain_verification_text(ver: &Result<VerificationReport, String>) -> String {
    match ver {
        Ok(rep) if rep.passed => format!(
            "Checked: saved file matches the correction within ±{:.2} dB",
            rep.max_error_db
        ),
        Ok(rep) => format!(
            "Saved file differs from the prediction by up to ±{:.2} dB (limit ±{:.2} dB)",
            rep.max_error_db, rep.tolerance_db
        ),
        Err(e) => format!("Check failed: {e}"),
    }
}

/// Default export folder: `~/Documents/Flatfield/<date> <scenario>/`.
#[must_use]
pub fn default_export_folder(scenario: Scenario) -> PathBuf {
    let base = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map_or_else(|| PathBuf::from("."), PathBuf::from);
    let date = today_ymd();
    let sc_name = scenario.title().to_ascii_lowercase();
    base.join("Documents")
        .join("Flatfield")
        .join(format!("{date} {sc_name}"))
}

fn expand_tilde(path_str: &str) -> PathBuf {
    let trimmed = path_str.trim();
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(trimmed)
}

fn today_ymd() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let days = (secs / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02}")
}

fn card_frame(tokens: &Tokens, pad: i8) -> Frame {
    Frame::new()
        .fill(tokens.surface_card)
        .stroke(Stroke::new(1.0, tokens.border))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin::same(pad))
}
