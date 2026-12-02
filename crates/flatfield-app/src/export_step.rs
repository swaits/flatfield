//! Export step screen (SPEC §4 step 7, §8, §8.1).
//!
//! One action: "Save all formats". Every built-in export profile is written into its
//! own subfolder of `<parent>/<Name>/` (default `~/Documents/Flatfield/<date> <Scenario>/`),
//! each one round-trip checked, plus ONE `README.md` at the top of the folder: what this
//! is, the summary result, and one section per app (what it is for, how close it gets to
//! the best possible correction, its files, the install steps, the check result, or the
//! plain reason it was not saved). The README is also shown on screen. An app that refuses
//! (e.g. EasyEffects with a left/right level difference too big for it) says so while the
//! others still save.
//! If the folder already exists the person is asked before anything is overwritten; the
//! files Flatfield saved there last time (listed in `.flatfield-files`) are removed first,
//! so no stale file survives, and nothing else is deleted. Writing and checking happen on
//! a background thread while the screen says "Saving…".

use crate::Scenario;
use crate::icons::{paint_status_dot, paint_warn_glyph};
use crate::review::{
    SolvedReview, WORK_ROW_H, WORKING_TITLE, lower_thread_priority, realize_profiles, working_label,
};
use crate::theme::{
    CARD_GUTTER, CARD_PADDING, MIN_HIT_TARGET, PRIMARY_BTN_HEIGHT, PRIMARY_BTN_MIN_WIDTH,
    RADIUS_CARD, RADIUS_CHIP, SPACE_MD, SPACE_SM, SPACE_XS, Tokens, heading_style,
};
use egui::{
    Align, CornerRadius, Frame, Layout, Margin, RichText, Stroke, TextEdit, TextStyle, vec2,
};
use flatfield_dsp::optimize::Realized;
use flatfield_export::{ExportError, FormatId, Profile, VerificationReport};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// File at the top of a saved folder naming every file Flatfield put in the app
/// folders, one `App folder/file` per line.
const SAVED_LIST: &str = ".flatfield-files";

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

/// Files, round-trip check report, and install steps for one saved profile.
#[derive(Clone, Debug)]
pub struct SavedProfileSuccess {
    pub written_files: Vec<PathBuf>,
    pub verification: Result<VerificationReport, String>,
    pub instructions_markdown: String,
}

/// Everything the background save needs, copied off the UI thread.
struct SaveJob {
    root: PathBuf,
    readme_head: String,
    apps: Vec<AppJob>,
    delay: Duration,
}

struct AppJob {
    profile: Profile,
    folder_name: String,
    correction: flatfield_dsp::correction::Correction,
    closeness: String,
}

struct SaveOutcome {
    root: PathBuf,
    results: Vec<SavedProfileResult>,
    readme: String,
    readme_written: bool,
    problems: Vec<String>,
    took: Duration,
}

/// What the last finished save left behind.
struct Saved {
    dir: PathBuf,
    readme_written: bool,
    /// Things that went wrong around the app files, in plain words.
    problems: Vec<String>,
    took: Duration,
}

/// Where the background realization leaves its result.
type RealizedSlot = Arc<Mutex<Option<BTreeMap<String, Realized>>>>;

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
    saved: Option<Saved>,
    saving: Option<JoinHandle<SaveOutcome>>,
    /// Test hook: make the background save take at least this long.
    save_delay: Duration,
    readme: String,
    /// Each app's own realization of the solved correction (its limits, §7.5), with the
    /// Review solve it belongs to.
    realized: BTreeMap<String, Realized>,
    realized_for: Option<u64>,
    /// A background realization in flight, for the Review solve with this generation.
    pending: Option<(u64, RealizedSlot)>,
    /// Test hook: extra level on the last speaker of every app's correction, dB.
    level_difference_db: f64,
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
            saved: None,
            saving: None,
            save_delay: Duration::ZERO,
            readme: String::new(),
            realized: BTreeMap::new(),
            realized_for: None,
            pending: None,
            level_difference_db: 0.0,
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

    /// True while the files are being written and checked in the background.
    #[must_use]
    pub fn is_saving(&self) -> bool {
        self.saving.is_some()
    }

    /// How long the last finished save took (writing and checking every format).
    #[must_use]
    pub fn last_save_duration(&self) -> Option<Duration> {
        self.saved.as_ref().map(|s| s.took)
    }

    /// The realization of the solved correction under one app's limits, once worked out.
    #[must_use]
    pub fn realization(&self, profile_id: &str) -> Option<&Realized> {
        self.realized.get(profile_id)
    }

    /// Test hook: add `db` to the last speaker's level in every app's own fitted
    /// correction (so Left and Right differ; a big enough difference makes EasyEffects
    /// refuse).
    #[doc(hidden)]
    pub fn set_level_difference_db(&mut self, db: f64) {
        self.level_difference_db = db;
    }

    /// Test hook: make the background save take at least `ms` milliseconds.
    #[doc(hidden)]
    pub fn set_save_delay_ms(&mut self, ms: u64) {
        self.save_delay = Duration::from_millis(ms);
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
    /// Returns true when saving started.
    pub fn request_save(&mut self, ctx: &egui::Context, solved: &SolvedReview) -> bool {
        if self.is_saving() {
            return false;
        }
        let dir = self.folder();
        let occupied = std::fs::read_dir(&dir).is_ok_and(|mut d| d.next().is_some());
        if occupied {
            self.confirm_overwrite = true;
            return false;
        }
        self.save_all(ctx, solved)
    }

    /// Start writing every format into `self.folder()` (one subfolder per app), checking
    /// each one and writing the README, on a background thread. Does nothing until every
    /// app's realization is ready. Returns true when saving started.
    pub fn save_all(&mut self, ctx: &egui::Context, solved: &SolvedReview) -> bool {
        self.confirm_overwrite = false;
        if self.is_saving() || !self.is_ready_for(solved) {
            return false;
        }
        let job = self.save_job(solved);
        self.results.clear();
        self.readme.clear();
        self.saved = None;
        let ctx_tx = ctx.clone();
        self.saving = Some(std::thread::spawn(move || {
            let outcome = run_save(job);
            ctx_tx.request_repaint();
            outcome
        }));
        ctx.request_repaint_after(Duration::from_millis(50));
        true
    }

    /// Collect a finished background save. Cheap; called every frame.
    pub fn poll_save(&mut self, ctx: &egui::Context) {
        let Some(handle) = &self.saving else {
            return;
        };
        if !handle.is_finished() {
            ctx.request_repaint_after(Duration::from_millis(50));
            return;
        }
        let Some(handle) = self.saving.take() else {
            return;
        };
        match handle.join() {
            Ok(done) => {
                self.results = done.results;
                self.readme = done.readme;
                self.saved = Some(Saved {
                    dir: done.root,
                    readme_written: done.readme_written,
                    problems: done.problems,
                    took: done.took,
                });
            }
            Err(_) => {
                self.saved = Some(Saved {
                    dir: self.folder(),
                    readme_written: false,
                    problems: vec!["Saving stopped unexpectedly. Please try again.".to_string()],
                    took: Duration::ZERO,
                });
            }
        }
    }

    fn save_job(&self, solved: &SolvedReview) -> SaveJob {
        let mut used: Vec<String> = Vec::new();
        let apps = self
            .profiles
            .iter()
            .map(|profile| {
                let mut folder_name = plain_profile_name(profile).to_string();
                // A person's own profile can share a format with a built-in one.
                if used.contains(&folder_name) {
                    folder_name = format!("{folder_name} ({})", clean_name(&profile.id));
                }
                used.push(folder_name.clone());
                let mut correction = self
                    .realized
                    .get(&profile.id)
                    .map_or_else(|| &solved.primary.correction, |r| &r.correction)
                    .clone();
                if correction.channels.len() > 1
                    && let Some(last) = correction.channels.last_mut()
                {
                    last.gain_db += self.level_difference_db;
                }
                AppJob {
                    profile: profile.clone(),
                    folder_name,
                    correction,
                    closeness: self.closeness_text(solved, profile),
                }
            })
            .collect();
        let speakers: Vec<&str> = solved
            .speaker_plots
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        let readme_head = format!(
            "# Flatfield correction: {}\n\nMade on {} for your {} ({}), from {}.\n\n{}\n\n\
             Every app below gets the same correction, fitted to what that app can do. \
             Pick the one you use, open its folder and follow its steps.\n",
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
        SaveJob {
            root: self.folder(),
            readme_head,
            apps,
            delay: self.save_delay,
        }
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

    /// Draw the Export step screen. `review_busy` is true while Review is still working
    /// out the correction: nothing can be saved until it is done.
    pub fn draw(
        &mut self,
        ui: &mut egui::Ui,
        tokens: &Tokens,
        solved: Option<&SolvedReview>,
        review_busy: bool,
        compact: bool,
    ) {
        let pad = if compact { 12 } else { CARD_PADDING as i8 };
        let gutter = if compact { 8.0 } else { CARD_GUTTER };

        self.poll_save(ui.ctx());
        let Some(solved) = solved else {
            if review_busy {
                card_frame(tokens, pad).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    status_row(
                        ui,
                        tokens,
                        Some((WORKING_TITLE, "This can take a few seconds.")),
                    );
                });
                return;
            }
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
        if review_busy {
            // The correction on screen is about to change: don't fit or save the old one.
            self.confirm_overwrite = false;
        } else {
            self.poll(ui.ctx(), solved);
        }
        let ready = !review_busy && self.is_ready_for(solved);
        let saving = self.is_saving();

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
                    .add_enabled_ui(!saving, |ui| {
                        ui.add_sized(
                            vec2(edit_w, MIN_HIT_TARGET + 4.0),
                            TextEdit::singleline(&mut self.name_text),
                        )
                    })
                    .inner
                    .labelled_by(lbl.id);
                if resp.changed() {
                    self.confirm_overwrite = false;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let can_save = ready && !saving && !clean_name(&self.name_text).is_empty();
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
            let row = vec2(ui.available_width(), MIN_HIT_TARGET);
            ui.allocate_ui_with_layout(row, Layout::right_to_left(Align::Center), |ui| {
                if ui.link("Change folder…").clicked() {
                    self.show_folder_edit = !self.show_folder_edit;
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    // Cut off, never widening the page; hovering shows it all.
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Folder: {}", self.folder().display()))
                                .text_style(TextStyle::Small)
                                .monospace()
                                .color(tokens.text_muted),
                        )
                        .truncate(),
                    );
                });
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
            ui.add_space(SPACE_XS);
            let working = if saving {
                Some(("Saving…", "Writing every format and checking each one."))
            } else if !ready {
                Some((
                    WORKING_TITLE,
                    "Fitting it to what each app can do. This can take a few seconds.",
                ))
            } else {
                None
            };
            status_row(ui, tokens, working);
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
                            "The files Flatfield saved there last time are removed, and files with the same names are replaced. Anything else you put there stays.",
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
            self.request_save(ui.ctx(), solved);
        }
        if overwrite_ok {
            self.save_all(ui.ctx(), solved);
        }
        if overwrite_cancel {
            self.confirm_overwrite = false;
        }

        if let Some(saved) = &self.saved {
            let dir = saved.dir.clone();
            let ok = saved.readme_written && self.has_saved();
            let refused = self.results.iter().filter(|r| r.outcome.is_err()).count();
            ui.add_space(gutter);
            card_frame(tokens, pad).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    if ok {
                        paint_status_dot(ui, 8.0, tokens.ok);
                    } else {
                        paint_warn_glyph(ui, 16.0, tokens.warn);
                    }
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
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            let name = dir.file_name().unwrap_or_default().to_string_lossy();
                            let text = if ok {
                                format!("Saved to the folder \"{name}\"")
                            } else {
                                format!("Saving to \"{name}\" did not finish")
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(text)
                                        .text_style(heading_style())
                                        .color(tokens.text),
                                )
                                .truncate(),
                            );
                        });
                    });
                });
                ui.add(
                    egui::Label::new(
                        RichText::new(dir.display().to_string())
                            .text_style(TextStyle::Small)
                            .monospace()
                            .color(tokens.text_muted),
                    )
                    .wrap(),
                );
                if refused > 0 {
                    ui.label(
                        RichText::new(if refused == 1 {
                            "1 app could not be saved. The reason is in its section below."
                                .to_string()
                        } else {
                            format!(
                                "{refused} apps could not be saved. The reasons are in their sections below."
                            )
                        })
                        .color(tokens.accent_text),
                    );
                }
                for problem in &saved.problems {
                    ui.label(RichText::new(problem).color(tokens.accent_text));
                }
            });
            if !self.readme.is_empty() {
                ui.add_space(gutter);
                card_frame(tokens, pad).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    draw_readable_markdown(ui, tokens, &self.readme);
                });
            }
            if open_clicked {
                // The OS file manager (eframe handles the URL natively; the offscreen
                // test harness discards it, so tests never pop up a window).
                ui.ctx()
                    .open_url(egui::OpenUrl::new_tab(format!("file://{}", dir.display())));
            }
        }
    }
}

/// The working state (tinted, with a spinner), or an empty row of the same height.
fn status_row(ui: &mut egui::Ui, tokens: &Tokens, working: Option<(&str, &str)>) {
    let fill = if working.is_some() {
        tokens.accent_tint
    } else {
        egui::Color32::TRANSPARENT
    };
    Frame::new()
        .fill(fill)
        .corner_radius(CornerRadius::same(RADIUS_CHIP))
        // Idle text lines up with the fields above; the tinted state is padded.
        .inner_margin(Margin::symmetric(if working.is_some() { 12 } else { 0 }, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let row = vec2(ui.available_width(), WORK_ROW_H);
            ui.allocate_ui_with_layout(row, Layout::left_to_right(Align::Center), |ui| {
                if let Some((title, detail)) = working {
                    working_label(ui, tokens, title, detail);
                } else {
                    ui.label(
                        RichText::new("Ready to save.")
                            .text_style(TextStyle::Small)
                            .color(tokens.text_muted),
                    );
                }
            });
        });
}

/// Write every app's files, check each, and write the README. Runs off the UI thread.
fn run_save(job: SaveJob) -> SaveOutcome {
    let started = Instant::now();
    std::thread::sleep(job.delay);
    let root = job.root;
    let mut problems = Vec::new();
    let mut listed = remove_previous_files(&root, &mut problems);
    let mut results = Vec::with_capacity(job.apps.len());
    let mut readme = job.readme_head;

    for app in job.apps {
        let dir = root.join(&app.folder_name);
        let outcome =
            flatfield_export::export_without_instructions(&app.correction, &app.profile, &dir)
                .map(|written_files| {
                    let verification =
                        flatfield_export::verify(&app.correction, &app.profile, &written_files)
                            .map_err(|e| e.to_string());
                    let instructions_markdown = flatfield_export::instructions(
                        &app.correction,
                        &app.profile,
                        &written_files,
                    );
                    SavedProfileSuccess {
                        written_files,
                        verification,
                        instructions_markdown,
                    }
                })
                .map_err(|e| match e {
                    ExportError::UnsupportedCorrection { reason, .. } => reason,
                    other => other.to_string(),
                });

        readme.push_str(&format!(
            "\n## {}\n\nWhat it is: {}.\n\n{}.\n\n",
            app.folder_name,
            plain_profile_description(&app.profile),
            app.closeness,
        ));
        match &outcome {
            Ok(ok) => {
                readme.push_str("Files:\n");
                for f in &ok.written_files {
                    let rel = f.strip_prefix(&root).unwrap_or(f).display().to_string();
                    readme.push_str(&format!("- {rel}\n"));
                    if !listed.contains(&rel) {
                        listed.push(rel);
                    }
                }
                readme.push_str(&format!(
                    "\nCheck: {}.\n\n",
                    plain_verification_text(&ok.verification)
                ));
                readme.push_str(&demote_headings(&ok.instructions_markdown));
                // Recorded after every app, so an interrupted save can still be cleaned up.
                if let Err(e) = write_saved_list(&root, &listed) {
                    let msg = format!(
                        "Could not record which files were saved ({e}), so saving here again may leave old files behind."
                    );
                    if !problems.contains(&msg) {
                        problems.push(msg);
                    }
                }
            }
            Err(refusal) => {
                readme.push_str(&format!("Not saved: {refusal}\n"));
            }
        }
        results.push(SavedProfileResult {
            profile_id: app.profile.id,
            profile_name: app.profile.name,
            plain_name: app.folder_name,
            dir,
            outcome,
        });
    }

    let written = std::fs::create_dir_all(&root)
        .and_then(|()| write_saved_list(&root, &listed))
        .and_then(|()| std::fs::write(root.join("README.md"), &readme));
    let readme_written = written.is_ok();
    if let Err(e) = written {
        problems.push(format!("Could not write README.md: {e}"));
    }
    SaveOutcome {
        root,
        results,
        readme,
        readme_written,
        problems,
        took: started.elapsed(),
    }
}

fn write_saved_list(root: &Path, listed: &[String]) -> std::io::Result<()> {
    let mut text = listed.join("\n");
    text.push('\n');
    std::fs::write(root.join(SAVED_LIST), text)
}

/// Remove the app files Flatfield saved into `root` last time, and their folders when
/// that leaves them empty. Only files named in the saved list are touched; anything the
/// person added stays. Returns the listed files that could not be removed.
fn remove_previous_files(root: &Path, problems: &mut Vec<String>) -> Vec<String> {
    let list = match std::fs::read_to_string(root.join(SAVED_LIST)) {
        Ok(list) => list,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            problems.push(format!(
                "Could not read the list of files saved last time ({e}), so none were removed."
            ));
            return Vec::new();
        }
    };
    let mut left = Vec::new();
    let mut folders: Vec<PathBuf> = Vec::new();
    for rel in list.lines() {
        // Exactly "<app folder>/<file>": never a path that could leave `root`.
        let parts: Vec<Component> = Path::new(rel).components().collect();
        let [Component::Normal(folder), Component::Normal(file)] = parts.as_slice() else {
            continue;
        };
        let folder = root.join(folder);
        let path = folder.join(file);
        let is_real_dir = std::fs::symlink_metadata(&folder).is_ok_and(|m| m.is_dir());
        let is_real_file = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file());
        if !is_real_dir || !is_real_file {
            continue;
        }
        if let Err(e) = std::fs::remove_file(&path) {
            problems.push(format!("Could not remove the old file {rel}: {e}"));
            left.push(rel.to_string());
        }
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    for folder in folders {
        // Fails, on purpose, when the person has something of their own in there.
        let _ = std::fs::remove_dir(folder);
    }
    left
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
    let name = name.trim().replace(['/', '\\'], "-");
    if name == "." || name == ".." {
        return String::new();
    }
    name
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
        } else if let Some(h3) = clean
            .strip_prefix("### ")
            .or_else(|| clean.strip_prefix("#### "))
        {
            ui.add_space(2.0);
            ui.label(RichText::new(h3).strong().color(tokens.text_muted));
        } else if let Some(h2) = clean.strip_prefix("## ") {
            // One section per app: a rule and an accent heading so it can be found.
            ui.add_space(SPACE_SM);
            ui.separator();
            ui.add_space(SPACE_XS);
            ui.label(
                RichText::new(h2)
                    .text_style(heading_style())
                    .color(tokens.accent_text),
            );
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
    local_date_ymd(secs as i64)
}

/// The date, `YYYY-MM-DD`, that the person's clock shows at `unix_secs`.
#[doc(hidden)]
#[must_use]
pub fn local_date_ymd(unix_secs: i64) -> String {
    #[cfg(unix)]
    {
        let time = unix_secs as libc::time_t;
        // SAFETY: `tm` is a plain C struct for which all-zero bytes are valid, and both
        // pointers are valid for the duration of the call.
        let tm = unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            (!libc::localtime_r(&raw const time, &raw mut tm).is_null()).then_some(tm)
        };
        if let Some(tm) = tm {
            return format!(
                "{:04}-{:02}-{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday
            );
        }
    }
    utc_date_ymd(unix_secs)
}

/// Fallback where the local time zone is not available.
fn utc_date_ymd(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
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
