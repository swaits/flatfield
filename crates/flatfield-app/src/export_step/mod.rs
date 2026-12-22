//! Export step screen (SPEC §4 step 7, §8, §8.1).
//!
//! One action: "Save all formats". Every built-in export profile is written into its
//! own subfolder of `<parent>/<Name>/` (default `~/Documents/Flatfield/<date> <Scenario>/`),
//! each one round-trip checked, plus ONE `README.md` at the top of the folder: what this
//! is, the summary result, and one section per app (what it is for, how close it gets to
//! the best possible correction, its files, the install steps, the check result, or the
//! plain reason it was not saved). The same is written as a small web site
//! (`flatfield_export::site`): `index.html` at the top and one page in each app folder.
//! The README is also shown on screen. An app that refuses
//! (e.g. EasyEffects with a left/right level difference too big for it) says so while the
//! others still save.
//! If the folder already exists the person is asked before anything is overwritten; the
//! files Flatfield saved there last time (listed in `.flatfield-files`) are removed first,
//! so no stale file survives, and nothing else is deleted. Writing and checking happen on
//! a background thread while the screen says "Saving…".

use crate::icons::{paint_status_dot, paint_warn_glyph};
use crate::review::{
    SolvedReview, WORK_ROW_H, WORKING_TITLE, lower_thread_priority, one_eq_for_save,
    realize_one_eq_until, realize_profiles_until, working_label,
};
use crate::theme::{
    CARD_GUTTER, CARD_PADDING, MIN_HIT_TARGET, PRIMARY_BTN_HEIGHT, PRIMARY_BTN_MIN_WIDTH,
    RADIUS_CARD, RADIUS_CHIP, SPACE_MD, SPACE_SM, SPACE_XS, Tokens, heading_style,
};
use crate::views::chrome::card_frame;
use crate::worker::Worker;
use egui::{
    Align, CornerRadius, Frame, Layout, Margin, RichText, Stroke, TextEdit, TextStyle, UiBuilder,
    vec2,
};
use flatfield_dsp::correction::Correction;
use flatfield_dsp::curves::HouseCurve;
use flatfield_dsp::optimize::{Realized, Stop};
use flatfield_export::{ExportError, FormatId, Profile, VerificationReport, WHICH_KIND, site};
use flatfield_session::ScenarioKind;
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod readme;
mod save;
#[cfg(test)]
mod tests;

use readme::*;
pub use save::*;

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
    /// Output gain written for this app, dB.
    pub output_gain_db: f64,
}

/// Everything the background save needs, copied off the UI thread.
pub(crate) struct SaveJob {
    root: PathBuf,
    /// The device every file is named for.
    device: String,
    /// The README's opening, up to where the files are named.
    readme_intro: String,
    curve: HouseCurve,
    high_pass: Option<Vec<HighPassGate>>,
    speaker: Option<flatfield_dsp::volume::Speaker>,
    apps: Vec<AppJob>,
    delay: Duration,
}

struct AppJob {
    profile: Profile,
    folder_name: String,
    correction: Correction,
    /// One EQ for every speaker, if the per-speaker correction differs and the format
    /// supports a separate one-EQ file.
    one_eq: Option<Correction>,
    closeness: String,
}

pub(crate) struct SaveOutcome {
    root: PathBuf,
    results: Vec<SavedProfileResult>,
    readme: String,
    readme_written: bool,
    /// The folder's web pages (`index.html`) were written.
    pages_written: bool,
    problems: Vec<String>,
    took: Duration,
}

/// What the last finished save left behind.
struct Saved {
    dir: PathBuf,
    readme_written: bool,
    /// The folder's web pages (`index.html`) were written.
    pages_written: bool,
    /// Things that went wrong around the app files, in plain words.
    problems: Vec<String>,
    took: Duration,
}

/// Realizations under each app's limits, keyed by profile id.
#[derive(Clone, Debug, Default)]
struct ExportFits {
    per_app: BTreeMap<String, Realized>,
    /// One EQ for every speaker under each app's limits (`None` for one speaker).
    one_eq: Option<BTreeMap<String, Correction>>,
}

/// A background realization in flight. Dropping it (the correction changed, the person
/// left Export or started afresh) tells its threads to stop.
struct Pending {
    /// The Review solve it belongs to.
    generation: u64,
    job: Worker<Option<ExportFits>>,
    cancel: Arc<AtomicBool>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Fit the correction to each app's limits, in parallel with the one-EQ fit.
fn fit_export(solved: &SolvedReview, profiles: &[Profile], stop: Stop<'_>) -> Option<ExportFits> {
    std::thread::scope(|sc| {
        let one_eq = sc.spawn(|| {
            lower_thread_priority();
            realize_one_eq_until(solved, profiles, stop)
        });
        let per_app = sc.spawn(|| {
            lower_thread_priority();
            realize_profiles_until(solved, profiles, stop)
        });
        // Both workers must finish. A cancelled or panicking fit cannot reach Save.
        let per_app = per_app.join().expect("per-app fit failed");
        let one_eq = one_eq.join().expect("one-EQ fit failed");
        let fits = ExportFits {
            per_app: per_app?,
            one_eq: one_eq?,
        };
        (!stop()).then_some(fits)
    })
}

/// State of the Export step screen.
pub struct ExportState {
    profiles: Vec<Profile>,
    name_text: String,
    /// Folder that holds the named folder (default `~/Documents/Flatfield`).
    parent_text: String,
    show_folder_edit: bool,
    /// The session's setup, which the default name and README name.
    kind: ScenarioKind,
    /// A subwoofer plays with this pair, so omit the protective high-pass.
    has_subwoofer: bool,
    mic_note: Option<String>,
    /// Asked before saving over an existing folder.
    confirm_overwrite: bool,
    results: Vec<SavedProfileResult>,
    saved: Option<Saved>,
    saving: Option<JoinHandle<SaveOutcome>>,
    /// Test hook: make the background save take at least this long.
    save_delay: Duration,
    readme: String,
    /// The README parsed once into blocks, and each block's height at a width, so a
    /// frame lays out only the blocks in view (a theme switch re-lays out all text).
    readme_blocks: Vec<MdBlock>,
    readme_heights: Option<(f32, Vec<f32>)>,
    /// Heights still being measured, a few blocks per frame, off screen.
    readme_measuring: Option<(f32, Vec<f32>)>,
    fits: ExportFits,
    realized_for: Option<u64>,
    /// A background realization in flight.
    pending: Option<Pending>,
    failed_fit: Option<u64>,
    /// Test hook: extra level on the last speaker of every app's correction, dB.
    level_difference_db: f64,
    /// Platform folder-opening action (stand-in in tests so no window opens).
    open_folder_fn: fn(&Path) -> Result<(), String>,
    open_error: Option<String>,
}

impl Default for ExportState {
    fn default() -> Self {
        Self::new(ScenarioKind::Laptop)
    }
}

impl ExportState {
    #[must_use]
    pub fn new(kind: ScenarioKind) -> Self {
        let profiles = flatfield_export::list_profiles()
            .unwrap_or_else(|_| flatfield_export::builtin_profiles());
        let parent = default_parent_folder(cfg!(windows), |key| std::env::var_os(key));
        Self {
            profiles,
            name_text: default_name(kind.title()),
            show_folder_edit: parent.is_none(),
            parent_text: parent.unwrap_or_default().to_string_lossy().into_owned(),
            kind,
            has_subwoofer: false,
            mic_note: None,
            confirm_overwrite: false,
            results: Vec::new(),
            saved: None,
            saving: None,
            save_delay: Duration::ZERO,
            readme: String::new(),
            readme_blocks: Vec::new(),
            readme_heights: None,
            readme_measuring: None,
            fits: ExportFits::default(),
            realized_for: None,
            pending: None,
            failed_fit: None,
            level_difference_db: 0.0,
            open_folder_fn: open_folder_system,
            open_error: None,
        }
    }

    /// Follow the session's setup in the default name, unless the person already typed
    /// their own.
    pub fn sync_scenario(&mut self, kind: ScenarioKind) {
        if self.name_text == default_name(self.kind.title()) {
            self.name_text = default_name(kind.title());
        }
        self.kind = kind;
    }

    /// Whether the system being exported for has a subwoofer.
    pub fn set_subwoofer(&mut self, has_subwoofer: bool) {
        self.has_subwoofer = has_subwoofer;
    }

    /// Plain microphone/calibration note included in the saved README.
    pub fn set_mic_note(&mut self, note: Option<String>) {
        self.mic_note = note;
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

    // If Windows has no profile, ask for a folder instead of using the working directory.
    fn has_parent(&self) -> bool {
        !cfg!(windows) || !self.parent_text.trim().is_empty()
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

    /// True once the saved README is on screen: every block's height is measured (a few
    /// blocks per frame) and the card is drawn at its final height. False before a save.
    #[must_use]
    pub fn readme_shown(&self) -> bool {
        !self.readme.is_empty()
            && self
                .readme_heights
                .as_ref()
                .is_some_and(|(_, h)| h.len() == self.readme_blocks.len())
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

    /// True when the last save wrote the README and every app with no
    /// refusals, check failures, or problems.
    #[must_use]
    pub fn all_saved_cleanly(&self) -> bool {
        let Some(saved) = &self.saved else {
            return false;
        };
        saved.readme_written
            && self.has_saved()
            && saved.problems.is_empty()
            && self.results.iter().all(|r| {
                r.outcome
                    .as_ref()
                    .is_ok_and(|o| o.verification.as_ref().is_ok_and(|v| v.passed))
            })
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
        self.fits.per_app.get(profile_id)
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

    /// Replace the system folder opener (used in tests so no window opens).
    pub fn set_open_folder_fn(&mut self, opener: fn(&Path) -> Result<(), String>) {
        self.open_folder_fn = opener;
    }

    /// Latest error from clicking "Open folder", if any.
    #[must_use]
    pub fn open_folder_error(&self) -> Option<&str> {
        self.open_error.as_deref()
    }

    /// The person left the Export screen: stop any fitting still running. Coming back
    /// starts it again.
    pub fn leave(&mut self) {
        self.pending = None;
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
        // A fit for a correction that is no longer shown: stop it.
        self.pending.take_if(|p| p.generation != solved.generation);
        if self.failed_fit == Some(solved.generation) {
            return;
        }
        if let Some(pending) = &self.pending {
            let Some(result) = pending.job.poll() else {
                ctx.request_repaint_after(Duration::from_millis(50));
                return;
            };
            self.pending = None;
            // A fit thread that panicked: say so and offer Try again.
            let Ok(result) = result else {
                self.failed_fit = Some(solved.generation);
                self.confirm_overwrite = false;
                return;
            };
            // Cancelled: a later poll starts the fit again.
            let Some(fits) = result else {
                return;
            };
            self.fits = fits;
            self.realized_for = Some(solved.generation);
        }
        if self.is_ready_for(solved) {
            return;
        }
        let solved = solved.clone();
        let profiles = self.profiles.clone();
        let generation = solved.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::clone(&cancel);
        let job = Worker::start(ctx, move || {
            lower_thread_priority();
            fit_export(&solved, &profiles, &|| cancelled.load(Ordering::Relaxed))
        });
        self.pending = Some(Pending {
            generation,
            job,
            cancel,
        });
        ctx.request_repaint_after(Duration::from_millis(50));
    }

    /// Ask to save: if the folder already has something in it, ask first.
    /// Returns true when saving started.
    pub fn request_save(&mut self, ctx: &egui::Context, solved: &SolvedReview) -> bool {
        if self.is_saving() || !self.has_parent() {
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
        if self.is_saving() || !self.has_parent() || !self.is_ready_for(solved) {
            return false;
        }
        let job = self.save_job(solved);
        self.results.clear();
        self.readme.clear();
        self.readme_blocks.clear();
        self.readme_heights = None;
        self.readme_measuring = None;
        self.saved = None;
        self.open_error = None;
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
                self.readme_blocks = parse_readme(&self.readme);
                self.readme_heights = None;
                self.readme_measuring = None;
                self.saved = Some(Saved {
                    dir: done.root,
                    readme_written: done.readme_written,
                    pages_written: done.pages_written,
                    problems: done.problems,
                    took: done.took,
                });
            }
            Err(_) => {
                self.saved = Some(Saved {
                    dir: self.folder(),
                    readme_written: false,
                    pages_written: false,
                    problems: vec!["Saving stopped unexpectedly. Please try again.".to_string()],
                    took: Duration::ZERO,
                });
            }
        }
    }

    fn save_job(&self, solved: &SolvedReview) -> SaveJob {
        let mut used: Vec<String> = Vec::new();
        let curve = solved.curve();
        let speaker = measured_speaker(&solved.freqs, &solved.regions);
        // With a subwoofer the low end belongs to the speaker system and is never cut.
        let high_pass = (!self.has_subwoofer).then(|| {
            solved
                .regions
                .iter()
                .map(|r| high_pass_gate(&solved.freqs, r, &solved.decisions.limits_for(&r.name)))
                .collect::<Vec<_>>()
        });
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
                    .realization(&profile.id)
                    .unwrap_or(&solved.primary)
                    .correction
                    .clone();
                let joint = self.fits.one_eq.as_ref().and_then(|m| m.get(&profile.id));
                if profile.takes_one_eq_only() {
                    // A one-EQ-only file cannot apply a different gain to each speaker.
                    correction = one_eq_for_save(&correction, joint);
                } else if correction.channels.len() > 1
                    && let Some(last) = correction.channels.last_mut()
                {
                    last.gain_db += self.level_difference_db;
                }
                let one_eq = joint
                    .filter(|_| flatfield_export::has_one_eq_file(profile.format))
                    .filter(|_| !flatfield_export::is_one_eq(&correction))
                    .cloned();
                AppJob {
                    profile: profile.clone(),
                    folder_name,
                    correction,
                    one_eq,
                    closeness: self.closeness_text(solved, profile),
                }
            })
            .collect();
        let speakers: Vec<&str> = solved
            .speaker_plots
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        let curves_intro = format!(
            "## Target curve\n\nThis correction was measured and tuned to **{}** for your {}. \
             Every app's folder contains the files for this measured target curve.",
            curve.name(),
            self.kind.title().to_lowercase(),
        );
        let sub_md = if self.has_subwoofer {
            "Keep your subwoofer on with the same volume and crossover settings you used \
             during measurement. The exported presets have **no high-pass filter** here.\n\n"
        } else {
            ""
        };
        let mic_md = self
            .mic_note
            .as_deref()
            .map_or(String::new(), |n| format!("{n}\n\n"));
        let readme_intro = format!(
            "# Flatfield correction: {}\n\nMade on {} for your {} ({}), from {}.\n\n{}\n\n\
             {mic_md}Every app below gets the same correction, fitted to what that app can do. \
             Pick the one you use, open its folder and follow its steps.\n\n{sub_md}{curves_intro}",
            clean_name(&self.name_text),
            today_ymd(),
            self.kind.title().to_lowercase(),
            speakers.join(" and "),
            if solved.spot_count == 1 {
                "1 listening spot".to_string()
            } else {
                format!("{} listening spots", solved.spot_count)
            },
            solved.summary_sentence,
        );
        let mut device = flatfield_export::device_name(&self.name_text);
        if device.is_empty() {
            // A name that is only a date.
            device = self.kind.title().to_string();
        }
        SaveJob {
            root: self.folder(),
            device,
            readme_intro,
            curve,
            high_pass,
            speaker,
            apps,
            delay: self.save_delay,
        }
    }

    /// How close an app can get to the best possible correction, from `realize` with that
    /// app's own limits.
    #[must_use]
    pub fn closeness_text(&self, solved: &SolvedReview, profile: &Profile) -> String {
        if profile.takes_one_eq_only() {
            return "One EQ for both speakers: a compromise when they measure differently".into();
        }
        let Some(realized) = self
            .fits
            .per_app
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
            self.pending = None;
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
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Flatfield saves a version for every sound app it supports, plus a README \
                         and an index.html page. Open index.html in your web browser for \
                         step-by-step instructions.",
                    )
                    .text_style(TextStyle::Small)
                    .color(tokens.text_muted),
                )
                .wrap(),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                paint_status_dot(ui, 6.0, tokens.ok);
                ui.label(
                    RichText::new(format!("Target: {}", solved.curve().name()))
                        .text_style(TextStyle::Small)
                        .color(tokens.text),
                );
            });
            ui.add_space(SPACE_SM);

            let can_save =
                ready && !saving && self.has_parent() && !clean_name(&self.name_text).is_empty();
            let btn_h = PRIMARY_BTN_HEIGHT.max(ui.text_style_height(&TextStyle::Button) + 12.0);
            let save_btn = egui::Button::new(
                RichText::new("Save all formats")
                    .color(tokens.accent_on)
                    .strong(),
            )
            .fill(tokens.accent)
            .corner_radius(CornerRadius::same(RADIUS_CARD))
            .min_size(vec2(PRIMARY_BTN_MIN_WIDTH, btn_h));
            if ui.available_width() < 440.0 {
                ui.horizontal(|ui| {
                    let lbl = ui.label(
                        RichText::new("Name")
                            .text_style(TextStyle::Small)
                            .color(tokens.text_muted),
                    );
                    let edit_w = (ui.available_width() - SPACE_XS).max(80.0);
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
                });
                ui.add_space(SPACE_XS);
                ui.horizontal(|ui| {
                    if ui.add_enabled(can_save, save_btn).clicked() {
                        trigger_save = true;
                    }
                });
            } else {
                ui.horizontal(|ui| {
                    let lbl = ui.label(
                        RichText::new("Name")
                            .text_style(TextStyle::Small)
                            .color(tokens.text_muted),
                    );
                    let edit_w =
                        (ui.available_width() - PRIMARY_BTN_MIN_WIDTH - SPACE_MD - 48.0).max(120.0);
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
                        if ui.add_enabled(can_save, save_btn).clicked() {
                            trigger_save = true;
                        }
                    });
                });
            }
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
            if !review_busy && self.failed_fit == Some(solved.generation) {
                ui.horizontal(|ui| {
                    if crate::worker::retry(ui, "Couldn't prepare the files.") {
                        self.failed_fit = None;
                    }
                });
            } else {
                status_row(ui, tokens, working);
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
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "The files Flatfield saved there last time are removed, and files with the same names are replaced. Anything else you put there stays.",
                            )
                            .color(tokens.text),
                        )
                        .wrap(),
                    );
                    ui.add_space(SPACE_SM);
                    ui.horizontal_wrapped(|ui| {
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
            let clean_ok = self.all_saved_cleanly();
            let refused = self.results.iter().filter(|r| r.outcome.is_err()).count();
            ui.add_space(gutter);
            card_frame(tokens, pad).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let name = dir.file_name().unwrap_or_default().to_string_lossy();
                let text = if clean_ok {
                    format!("Saved to the folder \"{name}\"")
                } else if ok {
                    format!("Saved to the folder \"{name}\" with warnings")
                } else {
                    format!("Saving to \"{name}\" did not finish")
                };
                if ui.available_width() < 440.0 {
                    ui.horizontal_top(|ui| {
                        if clean_ok {
                            paint_status_dot(ui, 8.0, tokens.ok);
                        } else {
                            paint_warn_glyph(ui, 16.0, tokens.warn);
                        }
                        ui.add(
                            egui::Label::new(
                                RichText::new(&text)
                                    .text_style(heading_style())
                                    .color(tokens.text),
                            )
                            .wrap(),
                        );
                    });
                    ui.add_space(SPACE_XS);
                    ui.horizontal(|ui| {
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
                } else {
                    ui.horizontal(|ui| {
                        if clean_ok {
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
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&text)
                                            .text_style(heading_style())
                                            .color(tokens.text),
                                    )
                                    .truncate(),
                                );
                            });
                        });
                    });
                }
                ui.add(
                    egui::Label::new(
                        RichText::new(dir.display().to_string())
                            .text_style(TextStyle::Small)
                            .monospace()
                            .color(tokens.text_muted),
                    )
                    .wrap(),
                );
                if saved.pages_written {
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Open index.html there in your web browser for step-by-step instructions.",
                            )
                            .color(tokens.text),
                        )
                        .wrap(),
                    );
                }
                if let Some(err) = &self.open_error {
                    ui.add(
                        egui::Label::new(RichText::new(err).color(tokens.danger)).wrap(),
                    );
                }
                if refused > 0 {
                    ui.add(
                        egui::Label::new(
                            RichText::new(if refused == 1 {
                                "1 app could not be saved. The reason is in its section below."
                                    .to_string()
                            } else {
                                format!(
                                    "{refused} apps could not be saved. The reasons are in their sections below."
                                )
                            })
                            .color(tokens.accent_text),
                        )
                        .wrap(),
                    );
                }
                for problem in &saved.problems {
                    ui.add(
                        egui::Label::new(RichText::new(problem).color(tokens.accent_text)).wrap(),
                    );
                }
            });
            if !self.readme.is_empty() {
                // The README card shows only once every block's height is known, so the
                // page never grows as it fills in; until then it is laid out off screen,
                // a few blocks per frame.
                let ready = self
                    .readme_heights
                    .as_ref()
                    .is_some_and(|(_, h)| h.len() == self.readme_blocks.len());
                let mut card = |ui: &mut egui::Ui| {
                    card_frame(tokens, pad).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        draw_readme(
                            ui,
                            tokens,
                            &self.readme_blocks,
                            &mut self.readme_heights,
                            &mut self.readme_measuring,
                        );
                    });
                };
                if ready {
                    ui.add_space(gutter);
                    card(ui);
                } else {
                    let mut hidden = ui.new_child(
                        UiBuilder::new()
                            .max_rect(ui.available_rect_before_wrap())
                            .id_salt("readme-hidden")
                            .invisible(),
                    );
                    card(&mut hidden);
                }
            }
            if open_clicked {
                self.open_error = (self.open_folder_fn)(&dir).err().map(|why| {
                    format!(
                        "Couldn't open the folder automatically ({why}). You can open it \
                         yourself at the path above."
                    )
                });
            }
        }
    }
}

/// Open `dir` in the platform's file manager.
pub(crate) fn open_folder_system(dir: &Path) -> Result<(), String> {
    if !dir.is_dir() {
        return Err("the folder is not on disk anymore".to_string());
    }
    let path = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    #[cfg(target_os = "linux")]
    let mut cmd = std::process::Command::new("xdg-open");
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(target_os = "windows")]
    let mut cmd = std::process::Command::new("explorer");
    cmd.arg(&path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The working state (tinted, with a spinner), or an empty row of the same height.
fn status_row(ui: &mut egui::Ui, tokens: &Tokens, working: Option<(&str, &str)>) {
    let fill = if working.is_some() {
        tokens.accent_tint
    } else {
        egui::Color32::TRANSPARENT
    };
    let min_h = WORK_ROW_H.max(ui.text_style_height(&TextStyle::Body) * 2.0);
    Frame::new()
        .fill(fill)
        .corner_radius(CornerRadius::same(RADIUS_CHIP))
        // Idle text lines up with the fields above; the tinted state is padded.
        .inner_margin(Margin::symmetric(if working.is_some() { 12 } else { 0 }, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(min_h);
            ui.horizontal_wrapped(|ui| {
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

/// Plain name for an export profile (no platform or technical parentheticals).
#[must_use]
pub fn plain_profile_name(profile: &Profile) -> &str {
    match profile.format {
        FormatId::Pipewire => "PipeWire",
        FormatId::Easyeffects => "EasyEffects",
        FormatId::EqualizerApo => "Equalizer APO",
        FormatId::Camilladsp => "CamillaDSP",
        FormatId::GenericPeq => "Other equalizer apps (text list)",
        FormatId::GraphicEq => "Graphic EQ (Wavelet, Poweramp)",
        FormatId::SoundSource => "SoundSource (Mac)",
        FormatId::Convolver => "Convolver",
    }
}

/// Plain one-line description of what an export profile is for.
#[must_use]
pub(crate) fn plain_profile_description(profile: &Profile) -> &'static str {
    match profile.format {
        FormatId::Pipewire => "built into Linux, works with every app",
        FormatId::Easyeffects => "desktop sound effects app for Linux",
        FormatId::EqualizerApo => "system-wide sound equalizer for Windows (and Peace)",
        FormatId::Camilladsp => "flexible audio processor for Linux, macOS, and Raspberry Pi",
        FormatId::GenericPeq => "numbered filter list for apps that import text filters",
        FormatId::GraphicEq => "127-band curve for Wavelet, Poweramp, and Equalizer APO",
        FormatId::SoundSource => "one EQ for the Mac app SoundSource's Headphone Equalizer",
        FormatId::Convolver => "correction filter files (WAV) for convolvers and music-app plugins",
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
