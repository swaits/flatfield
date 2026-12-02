//! Export step screen (SPEC §4 step 7, §8, §8.1).
//!
//! One action: "Save all formats". Every built-in export profile is written into its
//! own subfolder of `<parent>/<Name>/` (default `~/Documents/Flatfield/<date> <Scenario>/`),
//! each one round-trip checked, plus ONE `README.md` at the top of the folder: what this
//! is, the summary result, and one section per app (what it is for, how close it gets to
//! the best possible correction, its files, the install steps, the check result, or the
//! plain reason it was not saved). The README is also shown on screen. An app that refuses
//! (e.g. EasyEffects with separate left/right levels) says so while the others still save.
//! If the folder already exists the person is asked before anything is overwritten.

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
    /// Subfolder this app's files went into (only created when it saved).
    pub dir: PathBuf,
    /// `Ok` when exported; `Err` with a plain refusal message when refused.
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
    name_text: String,
    /// Folder that holds the named folder (default `~/Documents/Flatfield`).
    parent_text: String,
    show_folder_edit: bool,
    scenario_in_name: Scenario,
    /// Asked before saving over an existing folder.
    confirm_overwrite: bool,
    results: Vec<SavedProfileResult>,
    saved_dir: Option<PathBuf>,
    readme: String,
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
        Self {
            profiles,
            name_text: default_name(scenario),
            parent_text: default_parent_folder().to_string_lossy().into_owned(),
            show_folder_edit: false,
            scenario_in_name: scenario,
            confirm_overwrite: false,
            results: Vec::new(),
            saved_dir: None,
            readme: String::new(),
            realized: BTreeMap::new(),
            realized_for: None,
            pending: None,
            override_correction: None,
        }
    }

    /// Follow the scenario in the default name, unless the person already typed their own.
    pub fn sync_scenario(&mut self, scenario: Scenario) {
        if self.scenario_in_name != scenario
            && self.name_text == default_name(self.scenario_in_name)
        {
            self.name_text = default_name(scenario);
        }
        self.scenario_in_name = scenario;
    }

    #[must_use]
    pub fn profiles(&self) -> &[Profile] {
        &self.profiles
    }

    /// The name of the folder the files go into.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name_text
    }

    pub fn set_name(&mut self, name: &str) {
        self.name_text = name.to_string();
    }

    /// Change the folder that holds the named folder.
    pub fn set_parent_folder(&mut self, path: impl AsRef<Path>) {
        self.parent_text = path.as_ref().to_string_lossy().into_owned();
    }

    /// The full folder the files are saved into: `<parent>/<name>`.
    #[must_use]
    pub fn folder(&self) -> PathBuf {
        expand_tilde(&self.parent_text).join(clean_name(&self.name_text))
    }

    #[must_use]
    pub fn results(&self) -> &[SavedProfileResult] {
        &self.results
    }

    /// The README written (and shown) after saving; empty before.
    #[must_use]
    pub fn readme(&self) -> &str {
        &self.readme
    }

    /// True while the question "save over the existing folder?" is showing.
    #[must_use]
    pub fn is_asking_to_overwrite(&self) -> bool {
        self.confirm_overwrite
    }

    #[must_use]
    pub fn has_saved(&self) -> bool {
        self.results.iter().any(|r| r.outcome.is_ok())
    }

    /// The realization of the solved correction under one app's limits, once worked out.
    #[must_use]
    pub fn realization(&self, profile_id: &str) -> Option<&Realized> {
        self.realized.get(profile_id)
    }

    /// Test hook: save `correction` for every app instead of the solved one
    /// (e.g. to give Left and Right different levels so EasyEffects refuses).
    #[doc(hidden)]
    pub fn set_override_correction(
        &mut self,
        correction: Option<flatfield_dsp::correction::Correction>,
    ) {
        self.override_correction = correction;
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

    /// Ask to save: if the folder already has something in it, ask first.
    /// Returns true when the files were saved.
    pub fn request_save(&mut self, solved: &SolvedReview) -> bool {
        let dir = self.folder();
        let occupied = std::fs::read_dir(&dir).is_ok_and(|mut d| d.next().is_some());
        if occupied {
            self.confirm_overwrite = true;
            return false;
        }
        self.save_all(solved)
    }

    /// Write every format into `self.folder()` (one subfolder per app), check each one,
    /// and write the README. Does nothing until every app's realization is ready.
    pub fn save_all(&mut self, solved: &SolvedReview) -> bool {
        self.confirm_overwrite = false;
        if !self.is_ready_for(solved) {
            return false;
        }
        let root = self.folder();
        self.results.clear();
        self.saved_dir = None;

        for profile in &self.profiles {
            let plain = plain_profile_name(profile).to_string();
            let dir = root.join(&plain);
            let corr = if let Some(ov) = &self.override_correction {
                ov.clone()
            } else if let Some(realized) = self.realized.get(&profile.id) {
                realized.correction.clone()
            } else {
                solved.primary.correction.clone()
            };
            let outcome = match flatfield_export::export(&corr, profile, &dir) {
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
                dir,
                outcome,
            });
        }

        self.readme = self.build_readme(solved, &root);
        if let Err(e) = std::fs::create_dir_all(&root)
            .and_then(|()| std::fs::write(root.join("README.md"), &self.readme))
        {
            self.readme
                .push_str(&format!("\n\n(Could not write README.md: {e})\n"));
        }
        self.saved_dir = Some(root);
        self.has_saved()
    }

    /// The one README: what this is, the result, and a section per app.
    fn build_readme(&self, solved: &SolvedReview, root: &Path) -> String {
        let speakers: Vec<&str> = solved
            .speaker_plots
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        let mut md = format!(
            "# Flatfield correction: {}\n\nMade on {} for your {} ({}), from {}.\n\n{}\n\n\
             Every folder below is the same correction, fitted to what that app can do. \
             Pick the one for the app you use and follow its steps.\n",
            clean_name(&self.name_text),
            today_ymd(),
            self.scenario_in_name.title().to_lowercase(),
            speakers.join(" and "),
            if solved.spot_count == 1 {
                "1 listening spot".to_string()
            } else {
                format!("{} listening spots", solved.spot_count)
            },
            solved.summary_sentence,
        );
        for res in &self.results {
            let profile = self.profiles.iter().find(|p| p.id == res.profile_id);
            md.push_str(&format!("\n## {}\n\n", res.plain_name));
            if let Some(p) = profile {
                md.push_str(&format!(
                    "What it is: {}.\n\n",
                    plain_profile_description(p)
                ));
                md.push_str(&format!("{}.\n\n", self.closeness_text(solved, p)));
            }
            match &res.outcome {
                Ok(ok) => {
                    md.push_str("Files:\n");
                    for f in &ok.written_files {
                        let rel = f.strip_prefix(root).unwrap_or(f);
                        md.push_str(&format!("- {}\n", rel.display()));
                    }
                    md.push_str(&format!(
                        "\nCheck: {}.\n\n",
                        plain_verification_text(&ok.verification)
                    ));
                    md.push_str(&demote_headings(&ok.instructions_markdown));
                }
                Err(refusal) => {
                    md.push_str(&format!("Not saved: {refusal}\n"));
                }
            }
        }
        md
    }

    /// How close an app can get to the best possible correction, from `realize` with that
    /// app's own limits.
    #[must_use]
    pub fn closeness_text(&self, solved: &SolvedReview, profile: &Profile) -> String {
        let Some(realized) = self
            .realized
            .get(&profile.id)
            .filter(|_| self.is_ready_for(solved))
        else {
            return "Still working out how close it gets".to_string();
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
                        RichText::new(
                            "Measure at least one spot and review your correction before exporting.",
                        )
                        .color(tokens.text_muted),
                    );
                });
            });
            return;
        };
        self.poll(ui.ctx(), solved);
        let ready = self.is_ready_for(solved);

        let mut trigger_save = false;
        let mut overwrite_ok = false;
        let mut overwrite_cancel = false;
        let mut open_clicked = false;

        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Save your correction")
                    .text_style(heading_style())
                    .color(tokens.text),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "Flatfield saves a version for every sound app it supports, plus one README \
                     that explains how to turn each one on. Pick the app you use.",
                )
                .text_style(TextStyle::Small)
                .color(tokens.text_muted),
            );
            ui.add_space(SPACE_SM);

            ui.horizontal(|ui| {
                let lbl = ui.label(
                    RichText::new("Name")
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                );
                let edit_w = (ui.available_width() - PRIMARY_BTN_MIN_WIDTH - SPACE_MD).max(200.0);
                let resp = ui
                    .add_sized(
                        vec2(edit_w, MIN_HIT_TARGET + 4.0),
                        TextEdit::singleline(&mut self.name_text),
                    )
                    .labelled_by(lbl.id);
                if resp.changed() {
                    self.confirm_overwrite = false;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let can_save = ready && !clean_name(&self.name_text).is_empty();
                    let save_btn = egui::Button::new(
                        RichText::new("Save all formats")
                            .color(tokens.accent_on)
                            .strong(),
                    )
                    .fill(tokens.accent)
                    .corner_radius(CornerRadius::same(RADIUS_CARD))
                    .min_size(vec2(PRIMARY_BTN_MIN_WIDTH, PRIMARY_BTN_HEIGHT));
                    if ui.add_enabled(can_save, save_btn).clicked() {
                        trigger_save = true;
                    }
                });
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("Folder: {}", self.folder().display()))
                        .text_style(TextStyle::Small)
                        .monospace()
                        .color(tokens.text_muted),
                );
                if ui.link("Change folder…").clicked() {
                    self.show_folder_edit = !self.show_folder_edit;
                }
            });
            if self.show_folder_edit {
                ui.add_space(4.0);
                let lbl = ui.label(
                    RichText::new("Save inside this folder")
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                );
                ui.add_sized(
                    vec2(ui.available_width(), MIN_HIT_TARGET),
                    TextEdit::singleline(&mut self.parent_text),
                )
                .labelled_by(lbl.id);
            }
            if !ready {
                ui.add_space(SPACE_XS);
                ui.label(
                    RichText::new("Working out the best settings for each app…")
                        .text_style(TextStyle::Small)
                        .color(tokens.accent_text),
                );
            }
        });

        if self.confirm_overwrite {
            ui.add_space(gutter);
            Frame::new()
                .fill(tokens.accent_tint)
                .stroke(Stroke::new(1.0, tokens.border))
                .corner_radius(CornerRadius::same(RADIUS_CARD))
                .inner_margin(Margin::same(pad))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        paint_warn_glyph(ui, 16.0, tokens.warn);
                        ui.label(
                            RichText::new(format!(
                                "A folder named \"{}\" already has files in it. Save over them?",
                                clean_name(&self.name_text)
                            ))
                            .strong()
                            .color(tokens.text),
                        );
                    });
                    ui.add_space(SPACE_XS);
                    ui.label(
                        RichText::new(
                            "Files with the same names will be replaced. Nothing else in the folder is touched.",
                        )
                        .color(tokens.text),
                    );
                    ui.add_space(SPACE_SM);
                    ui.horizontal(|ui| {
                        if ui
                            .add(egui::Button::new("Save over them").min_size(vec2(140.0, MIN_HIT_TARGET)))
                            .clicked()
                        {
                            overwrite_ok = true;
                        }
                        if ui
                            .add(egui::Button::new("Cancel").min_size(vec2(100.0, MIN_HIT_TARGET)))
                            .clicked()
                        {
                            overwrite_cancel = true;
                        }
                    });
                });
        }

        if trigger_save {
            self.request_save(solved);
        }
        if overwrite_ok {
            self.save_all(solved);
        }
        if overwrite_cancel {
            self.confirm_overwrite = false;
        }

        if let Some(dir) = self.saved_dir.clone() {
            ui.add_space(gutter);
            card_frame(tokens, pad).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    paint_status_dot(ui, 8.0, tokens.ok);
                    ui.label(
                        RichText::new(format!("Saved to {}", dir.display()))
                            .text_style(heading_style())
                            .color(tokens.text),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new("Open folder")
                                    .min_size(vec2(120.0, MIN_HIT_TARGET)),
                            )
                            .clicked()
                        {
                            open_clicked = true;
                        }
                    });
                });
            });
            ui.add_space(gutter);
            card_frame(tokens, pad).show(ui, |ui| {
                ui.set_width(ui.available_width());
                draw_readable_markdown(ui, tokens, &self.readme);
            });
            if open_clicked {
                // The OS file manager (eframe handles the URL natively; the offscreen
                // test harness discards it, so tests never pop up a window).
                ui.ctx()
                    .open_url(egui::OpenUrl::new_tab(format!("file://{}", dir.display())));
            }
        }
    }
}

/// Make every Markdown heading two levels deeper so the app's sheet sits under its own
/// `##` section of the README.
fn demote_headings(md: &str) -> String {
    let mut in_code = false;
    let mut out = String::new();
    for line in md.lines() {
        if line.trim_start().starts_with("```") {
            in_code = !in_code;
        }
        if !in_code && line.starts_with('#') {
            out.push_str("##");
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// A folder name that is safe to create: no path separators, no surrounding blanks.
fn clean_name(name: &str) -> String {
    name.trim().replace(['/', '\\'], "-")
}

fn default_name(scenario: Scenario) -> String {
    format!("{} {}", today_ymd(), scenario.title())
}

fn default_parent_folder() -> PathBuf {
    let base = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map_or_else(|| PathBuf::from("."), PathBuf::from);
    base.join("Documents").join("Flatfield")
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
        } else if let Some(h3) = clean.strip_prefix("### ") {
            ui.add_space(2.0);
            ui.label(RichText::new(h3).strong().color(tokens.text_muted));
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
        FormatId::GenericPeq => "Generic EQ list",
        FormatId::GraphicEq => "GraphicEQ",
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
