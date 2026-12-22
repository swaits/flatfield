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
    CurveSet, SolvedReview, WORK_ROW_H, WORKING_TITLE, lower_thread_priority, one_eq_for_save,
    realize_one_eq_until, realize_profiles_until, working_label,
};
use crate::theme::{
    CARD_GUTTER, CARD_PADDING, MIN_HIT_TARGET, PRIMARY_BTN_HEIGHT, PRIMARY_BTN_MIN_WIDTH,
    RADIUS_CARD, RADIUS_CHIP, SPACE_MD, SPACE_SM, SPACE_XS, Tokens, heading_style,
};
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
    /// Curves that could not be saved for this app: `(curve name, plain reason)`.
    pub refused_curves: Vec<(String, String)>,
    /// Name of the curve whose file(s) `instructions_markdown` uses.
    pub steps_curve: String,
    /// The output gain each saved sound was written at for this app, dB:
    /// `(curve name, gain)` ([`flatfield_export::with_output_gain`]).
    pub output_gains_db: Vec<(String, f64)>,
}

/// Everything the background save needs, copied off the UI thread.
struct SaveJob {
    root: PathBuf,
    /// The device every file is named for.
    device: String,
    /// The README's opening, up to where the recommended file is named, and the list of
    /// sounds after it.
    readme_intro: String,
    readme_sounds: String,
    apps: Vec<AppJob>,
    delay: Duration,
}

struct AppJob {
    profile: Profile,
    folder_name: String,
    /// One correction per house curve, the recommended one first.
    corrections: Vec<(HouseCurve, Correction)>,
    /// One EQ for every speaker, per house curve, for the curves whose per-speaker
    /// correction differs between speakers (written beside it, see
    /// [`flatfield_export::export_one_eq`]).
    one_eq: BTreeMap<HouseCurve, Correction>,
    /// Each speaker's high-pass evidence per house curve, for every format's
    /// steep high-pass; the low ends are decided in the save from the gain
    /// actually written ([`written_low_ends`]).
    high_pass: BTreeMap<HouseCurve, Vec<HighPassGate>>,
    /// The measured speakers per house curve ([`measured_speaker`]): each sound's
    /// loudness is judged through them.
    speakers: BTreeMap<HouseCurve, flatfield_dsp::volume::Speaker>,
    closeness: String,
}

struct SaveOutcome {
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

/// One curve's realizations under every app's limits, keyed by profile id.
#[derive(Clone, Debug, Default)]
struct CurveFits {
    per_app: BTreeMap<String, Realized>,
    /// One EQ for every speaker under each app's limits (`None` for one speaker).
    one_eq: Option<BTreeMap<String, Correction>>,
}

/// Each curve's realizations under every app's limits.
type CurveRealizations = BTreeMap<HouseCurve, CurveFits>;

/// A background realization in flight. Dropping it (the correction changed, the person
/// left Export or started afresh) tells its threads to stop.
struct Pending {
    /// The Review solve it belongs to.
    generation: u64,
    job: Worker<Option<CurveRealizations>>,
    cancel: Arc<AtomicBool>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Fit every one of `curves` to each app's limits, with its one EQ for both speakers:
/// two threads per curve, since each realization is independent. `None` once `stop`
/// returns true (every thread looks at it inside the solver's loops).
fn fit_curves(
    curves: &[SolvedReview],
    profiles: &[Profile],
    stop: Stop<'_>,
) -> Option<CurveRealizations> {
    let map: CurveRealizations = std::thread::scope(|sc| {
        let handles: Vec<_> = curves
            .iter()
            .map(|c| {
                let one_eq = sc.spawn(move || {
                    lower_thread_priority();
                    realize_one_eq_until(c, profiles, stop)
                });
                let per_app = sc.spawn(move || {
                    lower_thread_priority();
                    realize_profiles_until(c, profiles, stop)
                });
                (c.curve(), per_app, one_eq)
            })
            .collect();
        handles
            .into_iter()
            .map(|(curve, per_app, one_eq)| {
                // Propagate either panic to the worker. Cancellation is
                // separate: no partial map may reach Save in either case.
                let per_app = per_app.join().expect("per-app fit failed");
                let one_eq = one_eq.join().expect("one-EQ fit failed");
                Some((
                    curve,
                    CurveFits {
                        per_app: per_app?,
                        one_eq: one_eq?,
                    },
                ))
            })
            .collect::<Option<_>>()
    })?;
    (!stop()).then_some(map)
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
    /// Each app's own realization of the solved correction (its limits, §7.5), with the
    /// Review solve it belongs to.
    realized: BTreeMap<String, Realized>,
    /// Every curve's realizations (the shown curve's are also in `realized`), the
    /// recommended curve first in `curve_order`.
    all_realized: CurveRealizations,
    curve_order: Vec<HouseCurve>,
    /// The curve set `all_realized` belongs to: switching curves within it reuses them.
    realized_set: Option<Arc<CurveSet>>,
    /// The curve whose entry in `all_realized` is Refine's fine-tuned version (and the
    /// same for the realization in flight).
    refined_curve: Option<HouseCurve>,
    pending_refined: Option<HouseCurve>,
    realized_for: Option<u64>,
    /// A background realization in flight.
    pending: Option<Pending>,
    failed_fit: Option<u64>,
    /// Test hook: extra level on the last speaker of every app's correction, dB.
    level_difference_db: f64,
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
            confirm_overwrite: false,
            results: Vec::new(),
            saved: None,
            saving: None,
            save_delay: Duration::ZERO,
            readme: String::new(),
            readme_blocks: Vec::new(),
            readme_heights: None,
            readme_measuring: None,
            realized: BTreeMap::new(),
            all_realized: BTreeMap::new(),
            curve_order: Vec::new(),
            realized_set: None,
            refined_curve: None,
            pending_refined: None,
            realized_for: None,
            pending: None,
            failed_fit: None,
            level_difference_db: 0.0,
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

    /// True when the last save wrote the README and every curve of every app with no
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
                r.outcome.as_ref().is_ok_and(|o| {
                    o.refused_curves.is_empty() && o.verification.as_ref().is_ok_and(|v| v.passed)
                })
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
    /// Waits until Review has solved every house curve, then realizes all of them.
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
            let Some(map) = result else {
                return;
            };
            self.realized = map
                .get(&solved.curve())
                .map(|f| f.per_app.clone())
                .unwrap_or_default();
            self.all_realized = map;
            self.curve_order = export_curves(solved);
            self.realized_set = Some(Arc::clone(&solved.curves));
            self.refined_curve = self.pending_refined;
            self.realized_for = Some(solved.generation);
        }
        if self.is_ready_for(solved) {
            return;
        }
        if !solved.curves.order.is_empty() && !solved.curves.all_ready() {
            // Review is still working out the other curves.
            ctx.request_repaint_after(Duration::from_millis(50));
            return;
        }
        // Within the same curve set only the shown curve can have changed (a switch, or
        // Refine's fine-tuning): keep every other curve's realizations, except one that
        // was Refine's version of a curve no longer shown.
        let same_set = self
            .realized_set
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(s, &solved.curves));
        let mut keep = if same_set {
            self.all_realized.clone()
        } else {
            CurveRealizations::new()
        };
        let shown = solved.curve();
        let refined_now = !solved
            .curves
            .get(shown)
            .is_some_and(|c| c.primary.correction == solved.primary.correction);
        if refined_now {
            keep.remove(&shown);
        }
        if let Some(c) = self.refined_curve
            && (c != shown || !refined_now)
        {
            keep.remove(&c);
        }
        self.pending_refined = refined_now.then_some(shown);
        if same_set && export_curves(solved).iter().all(|c| keep.contains_key(c)) {
            self.realized = keep
                .get(&shown)
                .map(|f| f.per_app.clone())
                .unwrap_or_default();
            self.all_realized = keep;
            self.refined_curve = None;
            self.realized_for = Some(solved.generation);
            return;
        }
        let curves: Vec<SolvedReview> = export_curves(solved)
            .into_iter()
            .filter(|c| !keep.contains_key(c))
            .filter_map(|c| solved.for_curve(c))
            .collect();
        let profiles = self.profiles.clone();
        let generation = solved.generation;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::clone(&cancel);
        let job = Worker::start(ctx, move || {
            lower_thread_priority();
            let stop = || cancelled.load(Ordering::Relaxed);
            let mut map = fit_curves(&curves, &profiles, &stop)?;
            map.extend(keep);
            Some(map)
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
                let corrections: Vec<(HouseCurve, Correction)> = self
                    .export_order(solved)
                    .into_iter()
                    .filter_map(|curve| {
                        let mut correction = self
                            .all_realized
                            .get(&curve)
                            .and_then(|m| m.per_app.get(&profile.id))
                            .map(|r| r.correction.clone())
                            .or_else(|| solved.for_curve(curve).map(|s| s.primary.correction))?;
                        if profile.takes_one_eq_only() {
                            // One EQ for both speakers: the level difference is not written
                            // (it is said in the guide), so the file stays one EQ.
                            let joint = self
                                .all_realized
                                .get(&curve)
                                .and_then(|m| m.one_eq.as_ref())
                                .and_then(|m| m.get(&profile.id));
                            return Some((curve, one_eq_for_save(&correction, joint)));
                        }
                        if correction.channels.len() > 1
                            && let Some(last) = correction.channels.last_mut()
                        {
                            last.gain_db += self.level_difference_db;
                        }
                        Some((curve, correction))
                    })
                    .collect();
                // Only where the per-speaker file is not already one EQ for every speaker,
                // and the app gets one-EQ files at all.
                let one_eq = corrections
                    .iter()
                    .filter(|_| flatfield_export::has_one_eq_file(profile.format))
                    .filter(|(_, c)| !flatfield_export::is_one_eq(c))
                    .filter_map(|(curve, _)| {
                        let c = self
                            .all_realized
                            .get(curve)?
                            .one_eq
                            .as_ref()?
                            .get(&profile.id)?;
                        Some((*curve, c.clone()))
                    })
                    .collect();
                // No evidence, no high-pass: with a subwoofer the low end belongs to
                // the speaker system and is never cut; otherwise every format gets the
                // same steep high-pass below the evidenced playable low edge when
                // out-of-band or real low-end strain is measured ([`written_low_ends`]).
                let high_pass = corrections
                    .iter()
                    .filter(|_| !self.has_subwoofer)
                    .filter_map(|(curve, _)| {
                        let s = solved.for_curve(*curve)?;
                        let gates: Vec<HighPassGate> = s
                            .regions
                            .iter()
                            .map(|r| {
                                let limits = s.decisions.limits_for(&r.name);
                                high_pass_gate(&s.freqs, r, &limits)
                            })
                            .collect();
                        Some((*curve, gates))
                    })
                    .collect();
                let speakers = corrections
                    .iter()
                    .filter_map(|(curve, _)| {
                        let s = solved.for_curve(*curve)?;
                        Some((*curve, measured_speaker(&s.freqs, &s.regions)?))
                    })
                    .collect();
                AppJob {
                    profile: profile.clone(),
                    folder_name,
                    corrections,
                    one_eq,
                    high_pass,
                    speakers,
                    closeness: self.closeness_text(solved, profile),
                }
            })
            .collect();
        let speakers: Vec<&str> = solved
            .speaker_plots
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        let curve = solved.curve();
        let curves_intro = format!(
            "## Target curve\n\nThis correction was measured and tuned to **{}** for your {}. \
             Every app's folder contains the files for this measured target curve.",
            curve.name(),
            self.kind.title().to_lowercase(),
        );
        let curves_md = format!("- **{}**: {}.\n", curve.name(), curve.sounds_like());
        let sub_md = if self.has_subwoofer {
            "Keep your subwoofer on with the same volume and crossover settings you used \
             during measurement. The exported presets have **no high-pass filter** here.\n\n"
        } else {
            ""
        };
        let readme_intro = format!(
            "# Flatfield correction: {}\n\nMade on {} for your {} ({}), from {}.\n\n{}\n\n\
             Every app below gets the same correction, fitted to what that app can do. \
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
            readme_sounds: curves_md,
            apps,
            delay: self.save_delay,
        }
    }

    /// The single measured target curve to save.
    fn export_order(&self, solved: &SolvedReview) -> Vec<HouseCurve> {
        let _ = &self.curve_order;
        export_curves(solved)
    }

    /// How close an app can get to the best possible correction, from `realize` with that
    /// app's own limits.
    #[must_use]
    pub fn closeness_text(&self, solved: &SolvedReview, profile: &Profile) -> String {
        if profile.takes_one_eq_only() {
            return "One EQ for both speakers: a compromise when they measure differently".into();
        }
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
            ui.label(
                RichText::new(
                    "Flatfield saves a version for every sound app it supports, plus a README \
                     and an index.html page. Open index.html in your web browser for \
                     step-by-step instructions.",
                )
                .text_style(TextStyle::Small)
                .color(tokens.text_muted),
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
                    let can_save = ready
                        && !saving
                        && self.has_parent()
                        && !clean_name(&self.name_text).is_empty();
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
            let clean_ok = self.all_saved_cleanly();
            let refused = self.results.iter().filter(|r| r.outcome.is_err()).count();
            let partial_curves: usize = self
                .results
                .iter()
                .filter_map(|r| r.outcome.as_ref().ok())
                .map(|o| o.refused_curves.len())
                .sum();
            let partial_apps = self
                .results
                .iter()
                .filter(|r| {
                    r.outcome
                        .as_ref()
                        .is_ok_and(|o| !o.refused_curves.is_empty())
                })
                .count();
            ui.add_space(gutter);
            card_frame(tokens, pad).show(ui, |ui| {
                ui.set_width(ui.available_width());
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
                            let name = dir.file_name().unwrap_or_default().to_string_lossy();
                            let text = if clean_ok {
                                format!("Saved to the folder \"{name}\"")
                            } else if ok {
                                format!("Saved to the folder \"{name}\" with warnings")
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
                if saved.pages_written {
                    ui.label(
                        RichText::new(
                            "Open index.html there in your web browser for step-by-step instructions.",
                        )
                        .color(tokens.text),
                    );
                }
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
                if partial_curves > 0 {
                    ui.label(
                        RichText::new(if partial_curves == 1 {
                            "1 sound could not be saved. The reason is in its section below."
                                .to_string()
                        } else if partial_apps == 1 {
                            format!(
                                "{partial_curves} sounds could not be saved for 1 app. The reasons are in its section below."
                            )
                        } else {
                            format!(
                                "{partial_curves} sounds could not be saved across {partial_apps} apps. The reasons are in their sections below."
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
            if open_clicked
                && let Ok(path) = std::path::absolute(&dir)
                && let Ok(url) = url::Url::from_directory_path(path)
            {
                // Encode drive letters, spaces and # in the native folder path.
                // The offscreen harness discards this event.
                ui.ctx().open_url(egui::OpenUrl::new_tab(url.as_str()));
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

/// The single empirically measured target curve to export (never unmeasured curves).
fn export_curves(solved: &SolvedReview) -> Vec<HouseCurve> {
    vec![solved.curve()]
}

/// Write every app's files, check each, then write the web pages and the README. Runs off
/// the UI thread.
fn run_save(job: SaveJob) -> SaveOutcome {
    let started = Instant::now();
    std::thread::sleep(job.delay);
    let root = job.root;
    let mut problems = Vec::new();
    let mut listed = remove_previous_files(&root, &mut problems);
    let mut results = Vec::with_capacity(job.apps.len());
    // One section per app, put after the opening once it is known what saved.
    let mut readme = String::new();
    let mut sounds: Vec<site::Sound> = Vec::new();
    let mut page_apps: Vec<site::App> = Vec::with_capacity(job.apps.len());
    // The recommended sound, and the EasyEffects preset to load for it.
    let mut recommended: Option<&str> = None;
    let mut recommended_preset: Option<String> = None;

    for app in job.apps {
        let dir = root.join(&app.folder_name);
        readme.push_str(&format!(
            "\n## {}\n\nWhat it is: {}.\n\n{}.\n\n",
            app.folder_name,
            plain_profile_description(&app.profile),
            app.closeness,
        ));
        // One file (or preset) per curve; the recommended curve's steps go in the README
        // (or the first curve that saved if the recommended one failed).
        let mut files: Vec<PathBuf> = Vec::new();
        let mut reports: Vec<VerificationReport> = Vec::new();
        let mut check_problem: Option<String> = None;
        let mut steps: Option<site::Sheet> = None;
        let mut page_files: Vec<(String, Vec<String>)> = Vec::new();
        let mut steps_curve: Option<(String, bool)> = None;
        let mut refused_curves: Vec<(String, String)> = Vec::new();
        let mut output_gains_db: Vec<(String, f64)> = Vec::new();
        let mut curve_lines = String::new();
        let mut both_kinds = false;
        let single = app.corrections.len() == 1;
        for (idx, (curve, correction)) in app.corrections.iter().enumerate() {
            let name = curve.name();
            let file_name = flatfield_export::export_name(&job.device, name);
            if !sounds.iter().any(|s| s.name == name) {
                sounds.push(site::Sound {
                    name: name.to_string(),
                    sounds_like: curve.sounds_like().to_string(),
                });
            }
            // The sound's one volume setting: every format is written at its output gain
            // (computed once per sound and kept). The high-pass low ends are decided
            // here, from that written gain.
            let speaker = app.speakers.get(curve);
            let low_ends = written_low_ends(app.high_pass.get(curve), correction, speaker);
            let correction =
                &flatfield_export::with_output_gain(correction, &app.profile, &low_ends, speaker);
            match flatfield_export::export_preset(
                correction,
                &app.profile,
                &dir,
                Some(&file_name),
                &low_ends,
                speaker,
            ) {
                Ok(written) => {
                    output_gains_db.push((name.to_string(), correction.preamp_db));
                    // Named at the top only once a file of it is really there.
                    if idx == 0 {
                        recommended.get_or_insert(name);
                    }
                    let verification = flatfield_export::verify_with_high_pass(
                        correction,
                        &app.profile,
                        &written,
                        &low_ends,
                    )
                    .map_err(|e| e.to_string());
                    // The one-EQ file beside it, checked the same way (its steps are not
                    // the per-speaker file's: `written` stays the per-speaker files).
                    let mut one_eq_files = Vec::new();
                    if let Some(one) = app.one_eq.get(curve) {
                        let one_low_ends = written_low_ends(app.high_pass.get(curve), one, speaker);
                        let one = &flatfield_export::with_output_gain(
                            one,
                            &app.profile,
                            &one_low_ends,
                            speaker,
                        );
                        let check = flatfield_export::export_one_eq_preset(
                            one,
                            &app.profile,
                            &dir,
                            Some(&file_name),
                            &one_low_ends,
                        )
                        .and_then(|files| {
                            one_eq_files = files;
                            flatfield_export::verify_with_high_pass(
                                one,
                                &app.profile,
                                &one_eq_files,
                                &one_low_ends,
                            )
                        })
                        .map_err(|e| e.to_string());
                        match check {
                            Ok(r) => reports.push(r),
                            Err(e) => {
                                check_problem.get_or_insert(e);
                            }
                        }
                    }
                    if steps.is_none() {
                        steps = Some(site::sheet(
                            correction,
                            &app.profile,
                            &written,
                            Some(&file_name),
                        ));
                        steps_curve = Some((name.to_string(), idx == 0));
                    }
                    both_kinds |= !one_eq_files.is_empty();
                    if idx == 0 && app.profile.format == FormatId::Easyeffects {
                        recommended_preset = written
                            .first()
                            .and_then(|f| f.file_name())
                            .map(|f| format!("{}/{}", app.folder_name, f.to_string_lossy()));
                    }
                    let listing: Vec<&PathBuf> = written.iter().chain(&one_eq_files).collect();
                    page_files.push((
                        name.to_string(),
                        listing
                            .iter()
                            .filter_map(|f| f.file_name())
                            .map(|f| f.to_string_lossy().into_owned())
                            .collect(),
                    ));
                    let rels: Vec<String> = listing
                        .iter()
                        .map(|f| f.strip_prefix(&root).unwrap_or(f).display().to_string())
                        .collect();
                    curve_lines.push_str(&format!(
                        "- {name}{}: {} (check: {})\n",
                        if !single && idx == 0 {
                            " (recommended)"
                        } else {
                            ""
                        },
                        rels.iter()
                            .map(|r| format!("`{r}`"))
                            .collect::<Vec<_>>()
                            .join(", "),
                        plain_verification_text(&verification),
                    ));
                    for rel in rels {
                        if !listed.contains(&rel) {
                            listed.push(rel);
                        }
                    }
                    match verification {
                        Ok(r) => reports.push(r),
                        Err(e) => {
                            check_problem.get_or_insert(e);
                        }
                    }
                    files.extend(written);
                    files.extend(one_eq_files);
                }
                Err(e) => {
                    let reason = match e {
                        ExportError::UnsupportedCorrection { reason, .. } => reason,
                        other => other.to_string(),
                    };
                    curve_lines.push_str(&format!("- {name}: not saved: {reason}\n"));
                    refused_curves.push((name.to_string(), reason));
                }
            }
        }
        let outcome = if files.is_empty() {
            match refused_curves.first() {
                Some((_, refusal)) => Err(refusal.clone()),
                None => Err("No correction to save.".to_string()),
            }
        } else {
            let verification = match check_problem {
                Some(e) => Err(e),
                None => Ok(combine_reports(reports)),
            };
            Ok(SavedProfileSuccess {
                written_files: files,
                verification,
                instructions_markdown: steps
                    .as_ref()
                    .map(site::Sheet::to_markdown)
                    .unwrap_or_default(),
                refused_curves,
                steps_curve: steps_curve
                    .as_ref()
                    .map(|(c, _)| c.clone())
                    .unwrap_or_default(),
                output_gains_db,
            })
        };
        let saved_page = match &outcome {
            Ok(ok) => {
                readme.push_str("Files:\n");
                readme.push_str(&curve_lines);
                if both_kinds {
                    readme.push_str(&format!("\n{WHICH_KIND}\n"));
                }
                let check_note = if ok.refused_curves.is_empty() {
                    plain_verification_text(&ok.verification)
                } else {
                    let failed: Vec<&str> =
                        ok.refused_curves.iter().map(|(c, _)| c.as_str()).collect();
                    format!(
                        "{}; could not save: {}",
                        plain_verification_text(&ok.verification),
                        failed.join(", ")
                    )
                };
                let steps_note = match &steps_curve {
                    Some((c, true)) if single => {
                        format!("The steps below use your measured **{c}** target curve.")
                    }
                    Some((c, true)) => format!(
                        "The steps below use **{c}** (recommended); for another sound, use its file instead in the same way."
                    ),
                    Some((c, false)) => format!(
                        "The steps below use **{c}** (the recommended sound could not be saved for this app); for another sound, use its file instead in the same way."
                    ),
                    None => String::new(),
                };
                readme.push_str(&format!("\nCheck: {check_note}.\n\n{steps_note}\n\n"));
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
                match steps {
                    Some(sheet) => Ok(site::Saved {
                        sheet,
                        steps_note,
                        check: check_note,
                        files: page_files,
                        not_saved: ok.refused_curves.clone(),
                    }),
                    None => Err("No correction to save.".to_string()),
                }
            }
            Err(refusal) => {
                readme.push_str(&format!("Not saved: {refusal}\n"));
                Err(refusal.clone())
            }
        };
        page_apps.push(site::App {
            folder: app.folder_name.clone(),
            format: app.profile.format,
            what_it_is: plain_profile_description(&app.profile).to_string(),
            closeness: app.closeness,
            saved: saved_page,
        });
        results.push(SavedProfileResult {
            profile_id: app.profile.id,
            profile_name: app.profile.name,
            plain_name: app.folder_name,
            dir,
            outcome,
        });
    }

    let mut head = job.readme_intro;
    if let Some(sound) = recommended {
        let start = flatfield_export::export_name(&job.device, sound);
        head.push_str(&format!(
            " Its files are the ones whose names start with `{start}`."
        ));
        if let Some(preset) = recommended_preset
            .as_deref()
            .and_then(|p| p.split_once('/'))
        {
            head.push_str(&format!(
                " With EasyEffects, load `{}` from the {} folder.",
                preset.1, preset.0
            ));
        }
    }
    head.push_str("\n\n");
    head.push_str(&job.readme_sounds);
    readme.insert_str(0, &head);
    let pages = site::Site {
        readme_head: &head,
        sounds,
        apps: page_apps,
    };

    // The apps' pages are Flatfield's own files too: listed, so the next save removes them.
    for app in pages.apps.iter().filter(|a| a.saved.is_ok()) {
        let page = site::page_path(&app.folder);
        if !listed.contains(&page) {
            listed.push(page);
        }
    }
    let prepared = std::fs::create_dir_all(&root).and_then(|()| write_saved_list(&root, &listed));
    // Last but for the README: the pages list what the app folders hold by now.
    let mut pages_written = false;
    match prepared.as_ref().map(|()| site::write(&root, &pages)) {
        Ok(Ok(())) => {
            pages_written = true;
            let after_title = readme.find('\n').map_or(readme.len(), |i| i + 1);
            readme.insert_str(
                after_title,
                "\nFor the same steps laid out one page per app, open `index.html` in this \
                 folder in your web browser.\n",
            );
        }
        Ok(Err(e)) => problems.push(format!("Could not write the web pages: {e}")),
        // Reported below, with the README.
        Err(_) => {}
    }
    let written = prepared.and_then(|()| std::fs::write(root.join("README.md"), &readme));
    let readme_written = written.is_ok();
    if let Err(e) = written {
        problems.push(format!("Could not write README.md: {e}"));
    }
    SaveOutcome {
        root,
        results,
        readme,
        readme_written,
        pages_written,
        problems,
        took: started.elapsed(),
    }
}

/// One report for all of an app's files: passed only when every file passed, with the
/// largest error of any of them.
fn combine_reports(reports: Vec<VerificationReport>) -> VerificationReport {
    let passed = reports.iter().all(|r| r.passed);
    let worst = reports
        .into_iter()
        .max_by(|a, b| a.max_error_db.total_cmp(&b.max_error_db));
    match worst {
        Some(mut r) => {
            r.passed = passed;
            r
        }
        None => VerificationReport {
            passed,
            tolerance_db: flatfield_export::ROUND_TRIP_TOLERANCE_DB,
            max_error_db: 0.0,
            channels: Vec::new(),
        },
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

/// A folder name that is safe to create on any system (see [`flatfield_export::folder_name`]).
fn clean_name(name: &str) -> String {
    flatfield_export::folder_name(name)
}

fn default_name(title: &str) -> String {
    format!("{} {title}", today_ymd())
}

fn home_from(windows: bool, var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    let dir = |key| var(key).filter(|v| !v.is_empty()).map(PathBuf::from);
    if windows {
        ["USERPROFILE", "HOME"]
            .into_iter()
            .filter_map(dir)
            .find(|p| p.is_absolute())
    } else {
        dir("HOME")
    }
}

fn default_parent_folder(
    windows: bool,
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let base = home_from(windows, var).or_else(|| (!windows).then(|| PathBuf::from(".")))?;
    Some(base.join("Documents").join("Flatfield"))
}

/// One block of the README as the Export screen shows it.
#[derive(Debug, Clone, PartialEq)]
enum MdBlock {
    Space,
    Code(String),
    Title(String),
    Section(String),
    Subhead(String),
    Bullet(String),
    Para(String),
}

impl MdBlock {
    fn text(&self) -> Option<&str> {
        match self {
            Self::Space => None,
            Self::Code(t)
            | Self::Title(t)
            | Self::Section(t)
            | Self::Subhead(t)
            | Self::Bullet(t)
            | Self::Para(t) => Some(t),
        }
    }
}

/// Parse the Markdown instruction sheet into readable headings, bullet points,
/// numbered steps and code blocks, without raw Markdown clutter.
fn parse_readme(md: &str) -> Vec<MdBlock> {
    let mut blocks = Vec::new();
    let mut code_lines: Option<Vec<&str>> = None;
    for raw_line in md.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") {
            match code_lines.take() {
                Some(lines) => blocks.push(MdBlock::Code(lines.join("\n"))),
                None => code_lines = Some(Vec::new()),
            }
            continue;
        }
        if let Some(lines) = &mut code_lines {
            lines.push(trimmed);
            continue;
        }
        if trimmed.is_empty() {
            blocks.push(MdBlock::Space);
            continue;
        }
        let clean = strip_inline_markdown(trimmed);
        blocks.push(if let Some(h1) = clean.strip_prefix("# ") {
            MdBlock::Title(h1.to_string())
        } else if let Some(h3) = clean
            .strip_prefix("### ")
            .or_else(|| clean.strip_prefix("#### "))
        {
            MdBlock::Subhead(h3.to_string())
        } else if let Some(h2) = clean.strip_prefix("## ") {
            MdBlock::Section(h2.to_string())
        } else if let Some(bullet) = clean.strip_prefix("- ") {
            MdBlock::Bullet(bullet.to_string())
        } else {
            MdBlock::Para(clean)
        });
    }
    blocks
}

/// UI-thread time spent measuring README heights in one frame.
const README_MEASURE_BUDGET: Duration = Duration::from_millis(6);

/// Draw the parsed README. Blocks outside the visible area are skipped as plain
/// space of their measured height, so the text is laid out only where it shows.
/// Heights are measured once per width (fonts, not colours, decide them), off screen
/// and a few blocks per frame, so no frame lays out the whole README; nothing is drawn
/// until the first full set is known.
fn draw_readme(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    blocks: &[MdBlock],
    heights: &mut Option<(f32, Vec<f32>)>,
    measuring: &mut Option<(f32, Vec<f32>)>,
) {
    let width = ui.available_width();
    let current = heights
        .as_ref()
        .is_some_and(|(w, h)| (*w - width).abs() < 0.5 && h.len() == blocks.len());
    if current {
        *measuring = None;
    } else {
        measure_readme(ui, tokens, blocks, width, heights, measuring);
    }
    let Some((_, h)) = heights.as_ref().filter(|(_, h)| h.len() == blocks.len()) else {
        return;
    };
    let clip = ui.clip_rect();
    for (i, block) in blocks.iter().enumerate() {
        let top = ui.cursor().top();
        let h = h[i];
        if top > clip.bottom() || top + h < clip.top() {
            // Out of view: no layout, but its words stay readable to assistive
            // technology (an accesskit label over the space it takes).
            if let Some(text) = block.text() {
                let rect = egui::Rect::from_min_size(ui.cursor().min, vec2(width, h));
                ui.interact(
                    rect,
                    ui.scope_id().with(("readme", i)),
                    egui::Sense::hover(),
                )
                .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text));
            }
            ui.add_space(h);
            continue;
        }
        draw_block(ui, tokens, block);
    }
}

/// Lay out the next README blocks in an invisible child (same width and layout, so the
/// same heights) until the frame's budget is spent; store the set once complete.
fn measure_readme(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    blocks: &[MdBlock],
    width: f32,
    heights: &mut Option<(f32, Vec<f32>)>,
    measuring: &mut Option<(f32, Vec<f32>)>,
) {
    let m = measuring.get_or_insert_with(|| (width, Vec::new()));
    if (m.0 - width).abs() >= 0.5 {
        *m = (width, Vec::new());
    }
    let start = Instant::now();
    let mut child = ui.new_child(
        UiBuilder::new()
            .max_rect(ui.available_rect_before_wrap())
            .layout(*ui.layout())
            .id_salt("readme-measure")
            .invisible(),
    );
    while let Some(block) = blocks.get(m.1.len()) {
        let top = child.cursor().top();
        draw_block(&mut child, tokens, block);
        m.1.push(child.cursor().top() - top);
        if start.elapsed() >= README_MEASURE_BUDGET {
            break;
        }
    }
    if m.1.len() == blocks.len() {
        *heights = measuring.take();
    }
    ui.ctx().request_repaint();
}

fn draw_block(ui: &mut egui::Ui, tokens: &Tokens, block: &MdBlock) {
    match block {
        MdBlock::Space => ui.add_space(4.0),
        MdBlock::Code(code) => {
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
        }
        MdBlock::Title(h1) => {
            ui.label(
                RichText::new(h1)
                    .text_style(heading_style())
                    .color(tokens.text),
            );
            ui.add_space(4.0);
        }
        MdBlock::Subhead(h3) => {
            ui.add_space(2.0);
            ui.label(RichText::new(h3).strong().color(tokens.text_muted));
        }
        MdBlock::Section(h2) => {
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
        }
        MdBlock::Bullet(bullet) => {
            ui.horizontal_top(|ui| {
                ui.label(RichText::new("•").color(tokens.accent_text));
                ui.add(egui::Label::new(RichText::new(bullet).color(tokens.text)).wrap());
            });
        }
        MdBlock::Para(text) => {
            ui.add(egui::Label::new(RichText::new(text).color(tokens.text)).wrap());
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
        FormatId::GenericPeq => "Other equalizer apps (text list)",
        FormatId::GraphicEq => "Graphic EQ (Wavelet, Poweramp)",
        FormatId::SoundSource => "SoundSource (Mac)",
        FormatId::Convolver => "Convolver",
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

fn expand_tilde(path_str: &str) -> PathBuf {
    let trimmed = path_str.trim();
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = home_from(cfg!(windows), |key| std::env::var_os(key))
    {
        return home.join(rest);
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
    let (year, month, day, _, _) = local_datetime(unix_secs);
    format!("{year:04}-{month:02}-{day:02}")
}

/// The file-name-safe timestamp, `YYYY-MM-DD HH-MM`, that the person's clock shows at
/// `unix_secs`.
#[doc(hidden)]
#[must_use]
pub fn local_timestamp_hm(unix_secs: i64) -> String {
    let (year, month, day, hour, minute) = local_datetime(unix_secs);
    format!("{year:04}-{month:02}-{day:02} {hour:02}-{minute:02}")
}

fn local_datetime(unix_secs: i64) -> (i32, u32, u32, u32, u32) {
    #[cfg(any(unix, windows))]
    {
        let time = unix_secs as libc::time_t;
        // SAFETY: `tm` is a plain C struct for which all-zero bytes are valid, and both
        // pointers are valid for the duration of the call.
        let tm = unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            #[cfg(unix)]
            let ok = !libc::localtime_r(&raw const time, &raw mut tm).is_null();
            #[cfg(windows)]
            let ok = time >= 0 && libc::localtime_s(&raw mut tm, &raw const time) == 0;
            ok.then_some(tm)
        };
        if let Some(tm) = tm {
            return (
                tm.tm_year + 1900,
                (tm.tm_mon + 1) as u32,
                tm.tm_mday as u32,
                tm.tm_hour as u32,
                tm.tm_min as u32,
            );
        }
    }
    utc_datetime(unix_secs)
}

/// Fallback where the local time zone is not available.
fn utc_datetime(unix_secs: i64) -> (i32, u32, u32, u32, u32) {
    let days = unix_secs.div_euclid(86_400);
    let rem = unix_secs.rem_euclid(86_400) as u64;
    let hour = (rem / 3_600) as u32;
    let minute = ((rem % 3_600) / 60) as u32;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = (if m <= 2 { y + 1 } else { y }) as i32;
    (year, m, d, hour, minute)
}

fn card_frame(tokens: &Tokens, pad: i8) -> Frame {
    Frame::new()
        .fill(tokens.surface_card)
        .stroke(Stroke::new(1.0, tokens.border))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin::same(pad))
}

/// The measured speakers as the volume search hears them: each spot's response per
/// speaker (its deviation from the target plus the target, so level-normalized) with the
/// spot weights. `None` when the speakers were not measured at the same spots.
#[must_use]
pub fn measured_speaker(
    freqs: &[f64],
    regions: &[flatfield_dsp::target::ChannelRegion],
) -> Option<flatfield_dsp::volume::Speaker> {
    let first = regions.first()?;
    let spots = first.position_weights.len();
    if spots == 0 || regions.iter().any(|r| r.deviation_db.len() != spots) {
        return None;
    }
    Some(flatfield_dsp::volume::Speaker {
        freqs_hz: freqs.to_vec(),
        spots: (0..spots)
            .map(|p| flatfield_dsp::volume::Spot {
                weight: first.position_weights[p],
                response_db: regions
                    .iter()
                    .map(|r| {
                        r.deviation_db[p]
                            .iter()
                            .zip(&r.target_db)
                            .map(|(d, t)| d + t)
                            .collect()
                    })
                    .collect(),
            })
            .collect(),
    })
}

/// Real low-end drive over the plain sweep, dB: the correction's actual EQ boost at the
/// low-end band (`boost_db`, preamp excluded) plus the written output gain
/// (`written_gain_db`), floored at 0 dB. Overall headroom/preamp alone (`-written_gain_db`)
/// never counts as extra bass drive when the low end is not boosted.
#[must_use]
pub fn low_end_drive_db(boost_db: f64, written_gain_db: f64) -> f64 {
    (boost_db + written_gain_db).max(0.0)
}

/// Channel `ch`'s EQ gain (filters and channel trim, preamp excluded) at `freq_hz`, dB.
fn channel_eq_gain_db(correction: &Correction, ch: usize, freq_hz: f64) -> f64 {
    let idx = ch.min(correction.channels.len().saturating_sub(1));
    let filters = if correction.channels.is_empty() {
        correction.shared.clone()
    } else {
        correction.filters_for(idx)
    };
    let trim = correction.channels.get(idx).map_or(0.0, |c| c.gain_db);
    let cascade = flatfield_dsp::biquad::Cascade::from_specs(&filters, 48_000.0);
    flatfield_dsp::response::db(cascade.response(freq_hz)) + trim
}

/// The evidenced playable low edge a preset may put its steep high-pass under, for one
/// speaker (`None`: no high-pass). The high-pass takes away deep bass, so it requires
/// clean evidence (owner 2026-12-05, 2026-12-07):
///
/// 1. the mid-band is measured and the roll-off at and above `playable_low_hz` was
///    measured at ≥ 10 dB over the noise (`playable_low_hz` itself is not too quiet to
///    measure, and at least two-thirds of the 1/3-octave window `[playable_low_hz,
///    playable_low_hz * 2^(1/3)]` is clean, without requiring signal below
///    `playable_low_hz` where a band-limited speaker naturally falls into room noise);
///    and
/// 2. either the speaker has an evidenced out-of-bounds low-frequency range it cannot play
///    (`playable_low_hz` above [`flatfield_export::NO_HIGH_PASS_AT_OR_BELOW_HZ`] and above
///    the sweep floor, so the measured response genuinely fell ≥ 20 dB under mid-band), or
///    a band at or below `lf_cutoff_hz` was measured to distort or stop rising within the
///    real low-end drive `drive_db` ([`low_end_drive_db`]).
#[must_use]
pub fn high_pass_low_end(
    freqs: &[f64],
    region: &flatfield_dsp::target::ChannelRegion,
    limits: &flatfield_dsp::push::Limits,
    drive_db: f64,
) -> Option<f64> {
    let gate = high_pass_gate(freqs, region, limits);
    let strain_exceeded = gate.strained.iter().any(|&(_, bad)| bad <= drive_db);
    (gate.measured && (gate.out_of_band || strain_exceeded)).then_some(gate.low_hz)
}

/// One speaker's high-pass evidence, gathered where the measurement is at hand; the
/// decision itself waits for the gain actually written ([`written_low_ends`]).
#[derive(Clone, Debug, PartialEq)]
struct HighPassGate {
    /// Evidenced playable low edge (`region.playable_low_hz`), Hz.
    low_hz: f64,
    /// Mid-band is measured, `low_hz` itself is cleanly measured, and the 1/3-octave band
    /// `[low_hz, low_hz * 2^(1/3)]` establishing the roll-off is predominantly clean
    /// (not noise-induced).
    measured: bool,
    /// Cleanly measured out-of-bounds low-frequency range above the full-range threshold.
    out_of_band: bool,
    /// Bands `(hz, bad_db)` at or below `lf_cutoff_hz` that distorted or stopped rising.
    strained: Vec<(f64, f64)>,
}

fn high_pass_gate(
    freqs: &[f64],
    region: &flatfield_dsp::target::ChannelRegion,
    limits: &flatfield_dsp::push::Limits,
) -> HighPassGate {
    let low = region.playable_low_hz;
    // Check at and above `playable_low_hz` (a 1/3-octave window `[low, low * 2^(1/3)]`
    // plus a measured mid-band and a clean point at `low` itself): confirms the 20 dB
    // roll-off is genuine without failing when sub-bass below `playable_low_hz` is
    // buried in room noise or a narrow notch just above `low` dips into noise.
    let third = 2f64.powf(1.0 / 3.0);
    let has_mid = freqs.iter().zip(&region.quiet).any(|(&f, &q)| {
        !q && f >= flatfield_dsp::target::MID_BAND_HZ.0 && f <= flatfield_dsp::target::MID_BAND_HZ.1
    });
    let edge_clean = freqs
        .iter()
        .zip(&region.quiet)
        .find(|(f, _)| **f >= low)
        .is_some_and(|(_, &q)| !q);
    let (mut total, mut clean) = (0usize, 0usize);
    for (&f, &q) in freqs.iter().zip(&region.quiet) {
        if f >= low && f <= low * third {
            total += 1;
            if !q {
                clean += 1;
            }
        }
    }
    let measured = has_mid && edge_clean && total > 0 && clean * 3 >= total * 2;
    let out_of_band = measured
        && low > flatfield_export::NO_HIGH_PASS_AT_OR_BELOW_HZ
        && low > freqs.first().copied().unwrap_or(0.0);
    let strained = limits
        .bands
        .iter()
        .filter(|b| {
            b.hz <= region.lf_cutoff_hz
                && matches!(
                    b.why,
                    flatfield_dsp::push::Why::Distorts | flatfield_dsp::push::Why::NoRise
                )
        })
        .filter_map(|b| b.bad_db.map(|d| (b.hz, d)))
        .collect();
    HighPassGate {
        low_hz: low,
        measured,
        out_of_band,
        strained,
    }
}

/// Every speaker's evidenced playable low edge for the high-pass, or none (every speaker
/// or none): decided in the background save from the output gain actually written.
/// A high-pass changes that gain (either way: its phase turn can raise a loud
/// master's peaks), so strain evidence must hold both at the gain without one and at the
/// gain written with it; both reads are kept, so the save does not compute them again.
fn written_low_ends(
    gates: Option<&Vec<HighPassGate>>,
    correction: &Correction,
    speaker: Option<&flatfield_dsp::volume::Speaker>,
) -> Vec<f64> {
    let Some(gates) = gates.filter(|g| !g.is_empty()) else {
        return Vec::new();
    };
    if gates
        .iter()
        .any(|g| !g.measured || (!g.out_of_band && g.strained.is_empty()))
    {
        return Vec::new();
    }
    let low_ends: Vec<f64> = gates.iter().map(|g| g.low_hz).collect();
    if gates.iter().all(|g| g.out_of_band) {
        return low_ends;
    }
    let needed_at = |high_pass: &[f64]| {
        let written = flatfield_export::output_gain(correction, high_pass, speaker).limited_db;
        gates.iter().enumerate().all(|(ch, g)| {
            g.out_of_band
                || g.strained.iter().any(|&(hz, bad)| {
                    let boost = channel_eq_gain_db(correction, ch, hz);
                    bad <= low_end_drive_db(boost, written)
                })
        })
    };
    if needed_at(&[]) && needed_at(&low_ends) {
        low_ends
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::{Decisions, compute_solve};
    use flatfield_dsp::biquad::FilterSpec;
    use flatfield_dsp::correction::{ChannelCorrection, ChannelMode};
    use flatfield_dsp::target::ChannelMeasurements;

    #[test]
    fn explorer_exports_under_userprofile_without_home() {
        let profile = std::env::temp_dir().join("A B");
        let env = |k: &str| (k == "USERPROFILE").then(|| profile.clone().into());
        assert_eq!(
            default_parent_folder(true, env),
            Some(profile.join("Documents/Flatfield"))
        );
        assert_eq!(default_parent_folder(true, |_| None), None);
        assert_eq!(
            default_parent_folder(false, env),
            Some("./Documents/Flatfield".into())
        );
    }

    fn make_correction(right_gain_db: f64) -> Correction {
        Correction {
            mode: ChannelMode::PerChannel,
            preamp_db: -3.5,
            shared: vec![],
            channels: vec![
                ChannelCorrection {
                    name: "Left".into(),
                    gain_db: 0.0,
                    delay_ms: 0.0,
                    filters: vec![FilterSpec::Peaking {
                        f0: 500.0,
                        q: 2.0,
                        gain_db: -2.0,
                    }],
                },
                ChannelCorrection {
                    name: "Right".into(),
                    gain_db: right_gain_db,
                    delay_ms: 0.0,
                    filters: vec![FilterSpec::Peaking {
                        f0: 500.0,
                        q: 2.0,
                        gain_db: -2.0,
                    }],
                },
            ],
        }
    }

    /// B7: When one curve fails to save (e.g. recommended Laptop refused by EasyEffects
    /// while Flat succeeds), saving must report the refusal (not a green success) and the
    /// README must name which curve its install steps use instead of mislabelling Flat as
    /// the recommended sound.
    #[test]
    fn partial_curve_failure_is_reported_and_readme_names_steps_curve() {
        let profile = flatfield_export::builtin_profiles()
            .into_iter()
            .find(|p| p.id == "easyeffects")
            .expect("easyeffects profile");
        let root = std::env::temp_dir().join(format!("flatfield-b7-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        // Curve 0 (Laptop, recommended) has a 40 dB L/R level diff so EasyEffects refuses
        // it; Curve 1 (Flat) has 0 dB diff and saves cleanly.
        let job = SaveJob {
            root: root.clone(),
            device: "Test".to_string(),
            readme_intro: "# Test\n".to_string(),
            readme_sounds: String::new(),
            apps: vec![AppJob {
                profile,
                folder_name: "EasyEffects".to_string(),
                corrections: vec![
                    (HouseCurve::Laptop, make_correction(40.0)),
                    (HouseCurve::Flat, make_correction(0.0)),
                ],
                one_eq: BTreeMap::new(),
                high_pass: BTreeMap::new(),
                speakers: BTreeMap::new(),
                closeness: "Within ±0.1 dB of the best possible correction".to_string(),
            }],
            delay: Duration::ZERO,
        };

        let outcome = run_save(job);
        let _ = std::fs::remove_dir_all(&root);
        let ex_readme = outcome.readme.clone();
        let outcome_head_names_a_file =
            |r: &str| r.contains("names start with") || r.contains("With EasyEffects, load");

        // README must name Flat (not claim "the recommended sound") and must flag Laptop.
        assert!(
            outcome.readme.contains("The steps below use **Flat**"),
            "README must name Flat as the curve used for install steps:\n{}",
            outcome.readme
        );
        assert!(
            !outcome
                .readme
                .contains("The steps below use the recommended sound"),
            "README must not falsely claim Flat is the recommended sound:\n{}",
            outcome.readme
        );
        assert!(
            outcome.readme.contains("could not save: Laptop"),
            "README Check line must report the failed Laptop curve:\n{}",
            outcome.readme
        );

        let ok = outcome.results[0]
            .outcome
            .as_ref()
            .expect("Flat still saved");
        assert!(
            !outcome_head_names_a_file(&ex_readme),
            "the refused recommended sound has no file to name:\n{ex_readme}"
        );
        assert_eq!(ok.steps_curve, "Flat");
        assert_eq!(ok.refused_curves.len(), 1);
        assert_eq!(ok.refused_curves[0].0, "Laptop");

        let mut ex = ExportState::new(ScenarioKind::Laptop);
        ex.results = outcome.results;
        ex.readme = outcome.readme;
        ex.saved = Some(Saved {
            dir: outcome.root,
            readme_written: outcome.readme_written,
            pages_written: outcome.pages_written,
            problems: outcome.problems,
            took: outcome.took,
        });
        assert!(
            !ex.all_saved_cleanly(),
            "partial curve refusal must not report a clean green success"
        );

        // Normal case (recommended Laptop succeeds): clean green success, README names Laptop.
        let profile = flatfield_export::builtin_profiles()
            .into_iter()
            .find(|p| p.id == "easyeffects")
            .expect("easyeffects profile");
        let root_ok = std::env::temp_dir().join(format!("flatfield-b7-ok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root_ok);
        let outcome_ok = run_save(SaveJob {
            root: root_ok.clone(),
            device: "Test".to_string(),
            readme_intro: "# Test\n".to_string(),
            readme_sounds: String::new(),
            apps: vec![AppJob {
                profile,
                folder_name: "EasyEffects".to_string(),
                corrections: vec![
                    (HouseCurve::Laptop, make_correction(0.0)),
                    (HouseCurve::Flat, make_correction(0.0)),
                ],
                one_eq: BTreeMap::new(),
                high_pass: BTreeMap::new(),
                speakers: BTreeMap::new(),
                closeness: "Within ±0.1 dB of the best possible correction".to_string(),
            }],
            delay: Duration::ZERO,
        });
        let _ = std::fs::remove_dir_all(&root_ok);
        assert!(
            outcome_ok
                .readme
                .contains("The steps below use **Laptop** (recommended)"),
            "README must name Laptop when recommended succeeds:\n{}",
            outcome_ok.readme
        );
        assert!(
            outcome_ok.readme.contains(
                "With EasyEffects, load `Test – Laptop sound.json` from the EasyEffects folder."
            ),
            "{}",
            outcome_ok.readme
        );
        let mut ex_ok = ExportState::new(ScenarioKind::Laptop);
        ex_ok.results = outcome_ok.results;
        ex_ok.readme = outcome_ok.readme;
        ex_ok.saved = Some(Saved {
            dir: outcome_ok.root,
            readme_written: outcome_ok.readme_written,
            pages_written: outcome_ok.pages_written,
            problems: outcome_ok.problems,
            took: outcome_ok.took,
        });
        assert!(ex_ok.all_saved_cleanly());
    }

    /// The export is named for the session's own setup: a Stereo room (which shares its
    /// measuring steps with desktop speakers) says "Stereo room" in the default folder
    /// name and the README, a desktop never does.
    #[test]
    fn stereo_room_export_is_named_stereo_room() {
        use crate::review::ReviewState;
        use crate::spots::{SpeakerCurve, SpotMeasurement};

        let freqs = flatfield_dsp::target::grid();
        let curve = crate::plot::MeasuredCurve {
            uncalibrated_db: vec![80.0; freqs.len()],
            freqs_hz: freqs,
            points: Vec::new(),
            calibrated: false,
            f_lo: crate::plot::NEARFIELD_F1_HZ,
            quiet: Vec::new(),
            room_free_from_hz: None,
            adjust_db: Vec::new(),
        };
        let speaker = |label: &str| SpeakerCurve {
            label: label.to_string(),
            curve: curve.clone(),
            ir: None,
        };
        let spots = vec![Some(SpotMeasurement {
            curves: vec![speaker("Left"), speaker("Right")],
            targets: Vec::new(),
        })];
        let _pool_guard = crate::review::pool_test_read();
        let ctx = egui::Context::default();
        for (kind, want, never) in [
            (ScenarioKind::Stereo, "Stereo", "Desktop"),
            (ScenarioKind::StereoRoom, "Stereo room", "Desktop"),
            (ScenarioKind::Desktop, "Desktop speakers", "Stereo room"),
            (
                ScenarioKind::DesktopWorkstation,
                "Desktop workstation",
                "Stereo room",
            ),
            (ScenarioKind::HomeTheater, "Home theater", "Stereo room"),
        ] {
            let mut review = ReviewState::new();
            review.set_scenario(kind);
            let mut ex = ExportState::new(ScenarioKind::Laptop);
            ex.sync_scenario(kind);
            let start = Instant::now();
            while review.solved().is_none() {
                assert!(start.elapsed() < Duration::from_secs(120), "never solved");
                review.poll(&ctx, &spots, &[1.0], None);
                std::thread::sleep(Duration::from_millis(20));
            }
            let solved = review.solved().expect("solved");
            ex.poll(&ctx, solved);
            let name = ex.name().to_string();
            assert!(name.contains(want), "{kind:?}: default name {name:?}");
            assert!(!name.contains(never), "{kind:?}: default name {name:?}");
            let readme = ex.save_job(solved).readme_intro;
            let word = want.to_lowercase();
            assert!(
                readme.contains(&format!("for your {word}")),
                "{kind:?}: {readme}"
            );
            assert!(
                !readme.contains(&never.to_lowercase()),
                "{kind:?}: {readme}"
            );
            // A name the person typed is theirs.
            ex.set_name("My den");
            ex.sync_scenario(ScenarioKind::Car);
            ex.poll(&ctx, solved);
            assert_eq!(ex.name(), "My den");
            while !review.all_curves_ready() {
                assert!(
                    start.elapsed() < Duration::from_secs(120),
                    "curves never finished"
                );
                review.poll(&ctx, &spots, &[1.0], None);
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    #[test]
    fn a_panicking_fit_never_publishes_a_partial_map() {
        let _pool_guard = crate::review::pool_test_read();
        let solved = compute_solve(
            &Decisions::for_scenario(ScenarioKind::Laptop),
            &two_speakers(),
        );
        // With no profiles only the one-EQ thread calls stop. If both
        // panic the unjoined second thread would also unwind the scope.
        let caller = std::thread::current().id();
        let result = std::panic::catch_unwind(|| {
            fit_curves(&[solved], &[], &|| {
                assert_eq!(std::thread::current().id(), caller, "forced fit failure");
                false
            })
        });
        assert!(result.is_err(), "child panic swallowed: {result:?}");
    }

    /// Leaving, a changed correction or a new measurement stops Export's fitting: the
    /// flag its threads look at is set, and a fit told to stop gives nothing back after
    /// a few checks, not after the seconds of a whole fit.
    #[test]
    fn dropping_a_fit_in_flight_stops_it() {
        let _pool_guard = crate::review::pool_test_read();
        use std::sync::atomic::AtomicUsize;
        let cancel = Arc::new(AtomicBool::new(false));
        let mut ex = ExportState::new(ScenarioKind::Laptop);
        ex.pending = Some(Pending {
            generation: 1,
            job: Worker::start(&egui::Context::default(), || None),
            cancel: Arc::clone(&cancel),
        });
        ex.leave();
        assert!(cancel.load(Ordering::Relaxed));
        assert!(!ex.is_preparing());

        let solved = compute_solve(
            &Decisions::for_scenario(ScenarioKind::Laptop),
            &two_speakers(),
        );
        let profiles = flatfield_export::builtin_profiles();
        let checks = AtomicUsize::new(0);
        let stop = || checks.fetch_add(1, Ordering::SeqCst) >= 10;
        assert!(fit_curves(std::slice::from_ref(&solved), &profiles, &stop).is_none());
        // Two speaker threads plus outer profile/fit_curves checks on the way out.
        let after = checks.load(Ordering::SeqCst) - 10;
        assert!(after <= 12, "{after} checks after the stop");
    }

    /// Owner 2026-12-05, 2026-12-07: the steep high-pass requires clean evidence (not
    /// room noise) and either an evidenced out-of-bounds low-frequency range or measured
    /// strain under real low-end drive; a clean full-range speaker gets none.
    #[test]
    fn high_pass_needs_clean_bass_and_a_reason() {
        let freqs = flatfield_dsp::target::grid();
        let roll = |knee_hz: f64, quiet_below: f64| {
            let positions = vec![
                freqs
                    .iter()
                    .map(|&f| {
                        if f < quiet_below {
                            f64::NAN
                        } else {
                            80.0 - 12.0 * (knee_hz / f).log2().max(0.0)
                        }
                    })
                    .collect(),
            ];
            let ch = ChannelMeasurements {
                name: "Left".into(),
                positions,
                weights: vec![1.0],
            };
            flatfield_dsp::target::prepare(
                &freqs,
                &[ch],
                &flatfield_dsp::target::Target::nearfield(),
                &flatfield_dsp::target::Rules::nearfield(),
            )
            .remove(0)
        };
        let mut distorts = flatfield_dsp::push::Limits::new();
        for b in &mut distorts.bands {
            if (150.0..=300.0).contains(&b.hz) {
                b.bad_db = Some(0.0);
                b.why = flatfield_dsp::push::Why::Distorts;
            }
        }
        let clean = flatfield_dsp::push::Limits::new();
        let noisy = roll(450.0, 200.0);
        let measured = roll(450.0, 40.0);
        let full_range = roll(35.0, 10.0);
        // Too quiet to measure below the edge: never high-pass, even if distorting.
        assert_eq!(high_pass_low_end(&freqs, &noisy, &distorts, 6.0), None);
        // Evidenced out-of-bounds low end (measured cleanly below playable_low_hz): gets
        // high-pass below playable_low_hz.
        assert_eq!(
            high_pass_low_end(&freqs, &measured, &distorts, 6.0),
            Some(measured.playable_low_hz)
        );
        assert_eq!(
            high_pass_low_end(&freqs, &measured, &clean, 0.0),
            Some(measured.playable_low_hz)
        );
        // Clean full-range speaker (plays near full range, no strain): never high-passed.
        assert_eq!(high_pass_low_end(&freqs, &full_range, &clean, 0.0), None);
        assert_eq!(
            flatfield_export::high_pass_for(&[full_range.playable_low_hz]),
            None
        );
    }

    /// Bug 3: a band-limited speaker whose 20 dB roll-off (`playable_low_hz ~ 134 Hz`) is
    /// cleanly established above the noise floor still gets the 24 dB/oct high-pass at
    /// `playable_low_hz / 2.2` even when sub-bass below 80 Hz falls into the noise floor.
    #[test]
    fn high_pass_enables_when_sub_bass_below_playable_low_falls_into_noise() {
        let freqs = flatfield_dsp::target::grid();
        // Roll off at 24 dB/oct below 238 Hz so playable_low_hz sits around ~134 Hz,
        // and mark below 80 Hz as too quiet to measure (under noise floor).
        let positions = vec![
            freqs
                .iter()
                .map(|&f| {
                    if f < 80.0 {
                        f64::NAN
                    } else {
                        80.0 - 24.0 * (238.0 / f).log2().max(0.0)
                    }
                })
                .collect(),
        ];
        let ch = ChannelMeasurements {
            name: "Left".into(),
            positions,
            weights: vec![1.0],
        };
        let region = flatfield_dsp::target::prepare(
            &freqs,
            &[ch],
            &flatfield_dsp::target::Target::nearfield(),
            &flatfield_dsp::target::Rules::nearfield(),
        )
        .remove(0);
        assert!(
            region.playable_low_hz > 120.0 && region.playable_low_hz < 150.0,
            "expected playable_low_hz ~ 134 Hz, got {}",
            region.playable_low_hz
        );
        let clean = flatfield_dsp::push::Limits::new();
        assert_eq!(
            high_pass_low_end(&freqs, &region, &clean, 0.0),
            Some(region.playable_low_hz),
            "sub-bass buried in noise below 80 Hz must not suppress the 24 dB/oct high-pass"
        );
        let hp = flatfield_export::high_pass_for(&[region.playable_low_hz])
            .expect("high-pass corner enabled");
        assert!(
            hp > 50.0 && hp < 70.0,
            "expected HP corner near 61 Hz, got {hp}"
        );
    }

    /// A band-limited speaker whose roll-off is cleanly established at and above
    /// `playable_low_hz` (~135 Hz) still gets its high-pass even when points immediately
    /// below `playable_low_hz` are `quiet` (buried in room noise) or a narrow notch
    /// inside `[playable_low_hz, playable_low_hz * 2^(1/3)]` dips into noise.
    #[test]
    fn high_pass_enables_when_points_immediately_below_playable_low_are_quiet() {
        let freqs = flatfield_dsp::target::grid();
        let clean = flatfield_dsp::push::Limits::new();

        // Speaker plays down to ~135 Hz (where it is 20 dB below mid-band), and everything
        // immediately below 135 Hz falls into room noise (`quiet`).
        let positions = vec![
            freqs
                .iter()
                .map(|&f| {
                    if f < 134.0 {
                        f64::NAN
                    } else {
                        80.0 - 24.0 * (240.0 / f).log2().max(0.0)
                    }
                })
                .collect(),
        ];
        let ch = ChannelMeasurements {
            name: "Left".into(),
            positions,
            weights: vec![1.0],
        };
        let mut region = flatfield_dsp::target::prepare(
            &freqs,
            &[ch],
            &flatfield_dsp::target::Target::nearfield(),
            &flatfield_dsp::target::Rules::nearfield(),
        )
        .remove(0);
        // Force the exact boundary case: playable_low_hz = 135 Hz, points immediately below
        // 135 Hz are quiet, points at and above 135 Hz are clean.
        region.playable_low_hz = 135.0;
        region.quiet = freqs.iter().map(|&f| f < 135.0).collect();
        assert_eq!(
            high_pass_low_end(&freqs, &region, &clean, 0.0),
            Some(135.0),
            "quiet points immediately below playable_low_hz must not suppress HPF"
        );

        // Also mirror 21-41 Left: quiet below 120 Hz plus a narrow 3-point quiet notch
        // right above playable_low_hz (135 Hz), with the rest of [135, 170] clean.
        region.quiet = freqs
            .iter()
            .map(|&f| f < 120.0 || (138.0..=143.0).contains(&f))
            .collect();
        assert_eq!(
            high_pass_low_end(&freqs, &region, &clean, 0.0),
            Some(135.0),
            "a narrow quiet notch above playable_low_hz must not suppress HPF"
        );
    }

    /// The strain gate uses real low-end drive (actual low-end boost + written output
    /// gain), NEVER headroom/preamp (`-written_gain`) alone: a +12 dB mid-band boost with
    /// negative preamp gives 0 dB low-end drive (no high-pass), while an actual low-end
    /// boost that pushes `boost + written_gain` past `bad_db` triggers it.
    #[test]
    fn high_pass_gates_on_real_low_end_drive_not_headroom() {
        assert_eq!(low_end_drive_db(0.0, -6.0), 0.0);
        assert_eq!(low_end_drive_db(10.0, -6.0), 4.0);
        assert_eq!(low_end_drive_db(2.0, -6.0), 0.0);
        assert_eq!(low_end_drive_db(0.0, 1.0), 1.0);

        // Mid-band +12 dB boost only (0 dB boost at 55 Hz): negative written gain must
        // NOT count as extra bass drive!
        let mut mid_only = make_correction(0.0);
        mid_only.preamp_db = -12.0;
        for c in &mut mid_only.channels {
            c.filters = vec![FilterSpec::Peaking {
                f0: 1_000.0,
                q: 1.0,
                gain_db: 12.0,
            }];
        }
        let gates = |bad: f64| {
            vec![HighPassGate {
                low_hz: 60.0,
                measured: true,
                out_of_band: false,
                strained: vec![(55.0, bad)],
            }]
        };
        assert!(
            written_low_ends(Some(&gates(1.0)), &mid_only, None).is_empty(),
            "negative preamp/headroom alone must never trigger high-pass"
        );

        // Real low-end boost at 55 Hz (+10 dB): drive = boost + written_gain > 0.
        let mut bass_boost = make_correction(0.0);
        bass_boost.preamp_db = -10.0;
        for c in &mut bass_boost.channels {
            c.filters = vec![FilterSpec::Peaking {
                f0: 55.0,
                q: 1.0,
                gain_db: 10.0,
            }];
        }
        let written_no_hp = flatfield_export::output_gain(&bass_boost, &[], None).limited_db;
        let written_with_hp = flatfield_export::output_gain(&bass_boost, &[60.0], None).limited_db;
        let boost = channel_eq_gain_db(&bass_boost, 0, 55.0);
        let drive_min =
            low_end_drive_db(boost, written_no_hp).min(low_end_drive_db(boost, written_with_hp));
        assert!(
            drive_min > 0.5,
            "expected real low-end drive > 0.5 dB, got {drive_min}"
        );
        assert!(written_low_ends(Some(&gates(drive_min + 1.0)), &bass_boost, None).is_empty());
        assert_eq!(
            written_low_ends(Some(&gates(drive_min - 0.5)), &bass_boost, None),
            vec![60.0]
        );
    }

    /// The save's decision ([`written_low_ends`]): every speaker must qualify cleanly;
    /// one noisy or unstrained non-out-of-band speaker gives none.
    #[test]
    fn written_low_ends_needs_every_speaker() {
        let correction = make_correction(0.0);
        let gate =
            |low_hz: f64, measured: bool, out_of_band: bool, bad: Option<f64>| HighPassGate {
                low_hz,
                measured,
                out_of_band,
                strained: bad.map(|d| (low_hz, d)).into_iter().collect(),
            };
        let both = vec![
            gate(300.0, true, false, Some(0.0)),
            gate(320.0, true, false, Some(0.0)),
        ];
        assert_eq!(
            written_low_ends(Some(&both), &correction, None),
            vec![300.0, 320.0]
        );
        let far = vec![
            gate(300.0, true, false, Some(0.0)),
            gate(320.0, true, false, Some(12.0)),
        ];
        assert!(written_low_ends(Some(&far), &correction, None).is_empty());
        let quiet = vec![
            gate(300.0, true, true, Some(0.0)),
            gate(320.0, false, false, Some(0.0)),
        ];
        assert!(written_low_ends(Some(&quiet), &correction, None).is_empty());
        let oob = vec![gate(300.0, true, true, None), gate(320.0, true, true, None)];
        assert_eq!(
            written_low_ends(Some(&oob), &correction, None),
            vec![300.0, 320.0]
        );
        assert!(written_low_ends(None, &correction, None).is_empty());
    }

    fn two_speakers() -> Vec<ChannelMeasurements> {
        let freqs = flatfield_dsp::target::grid();
        ["Left", "Right"]
            .into_iter()
            .map(|name| ChannelMeasurements {
                name: name.into(),
                positions: vec![
                    freqs
                        .iter()
                        .map(|f| 80.0 + 4.0 * (-((f / 800.0).log2()).powi(2)).exp())
                        .collect(),
                ],
                weights: vec![1.0],
            })
            .collect()
    }
}
