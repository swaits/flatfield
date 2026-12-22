//! Session files: open, save, autosave, recents, and session files to app state and back.

pub(crate) mod support;
pub(crate) mod trash;
pub use support::install_crash_hook;
pub(crate) use trash::RemovedRecent;

use crate::review::Decisions;
use crate::spots::{LAPTOP_SPOTS, SpeakerCurve, SpotMeasurement, spot_table_for, spot_weights};
use crate::worker::Worker;
use flatfield_session::{
    AutosaveSession, CalibrationCopy, CaptureEntry, ChannelLayout, ChannelSpec, DeviceRecord,
    LevelRecord, Manifest, RecentEntry, RecentSessions, ScenarioKind, Session, SessionCapture,
    SessionDevices, SessionError, SessionLock, SpotSpec, SubwooferQuestion, lock_path_for,
    work_dir_for,
};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::app::*;
use crate::views::measure::level::*;
use crate::views::measure::run::*;

impl FlatfieldApp {
    /// Where autosaved `.flatfield` sessions and `recent.json` are kept
    /// (`sessions_dir` and `recent_sessions`). Used by tests to isolate disk
    /// storage and by real runs via `$XDG_DATA_HOME/flatfield`.
    pub fn set_session_store(
        &mut self,
        sessions_dir: Option<PathBuf>,
        recents: Option<RecentSessions>,
    ) {
        self.sessions_dir = sessions_dir;
        self.recent_sessions = recents;
        self.refresh_recents();
    }

    /// Reload the recent sessions list (and scan `sessions_dir` for any
    /// `.flatfield` / `.flatfield.work` measurements not yet listed).
    pub fn refresh_recents(&mut self) {
        let (mut list, set_aside) = self
            .recent_sessions
            .as_ref()
            .and_then(|r| r.list_or_set_aside().ok())
            .unwrap_or_default();
        if set_aside.is_some() && self.recovery_notice.is_none() {
            self.recovery_notice =
                Some("Your saved history file was damaged, set aside safely, and rebuilt.".into());
        }

        if let Some(dir) = &self.sessions_dir {
            if let Some(note) = trash::finish_interrupted_restore(dir) {
                self.recovery_notice = Some(note);
            }
            trash::prune_expired_trash(dir);
            if let Ok(rd) = std::fs::read_dir(dir) {
                for item in rd.flatten() {
                    let path = item.path();
                    let name = item.file_name().to_string_lossy().into_owned();
                    if name.starts_with('.') {
                        continue;
                    }
                    let target_path = if path.is_dir() && name.ends_with(".flatfield.work") {
                        dir.join(name.trim_end_matches(".work"))
                    } else if path.is_file() && name.ends_with(".flatfield") {
                        path
                    } else {
                        continue;
                    };
                    if list.iter().any(|e| e.path == target_path) {
                        continue;
                    }
                    let Ok(manifest) = Session::peek_manifest(&target_path) else {
                        continue;
                    };
                    if let Some(r) = &self.recent_sessions {
                        let _ = r.record(&target_path, &Session::new(manifest));
                    }
                }
            }
            if let Some(r) = &self.recent_sessions
                && let Ok((updated, _)) = r.list_or_set_aside()
            {
                list = updated;
            }
        }
        list.retain(|e| e.spots_measured > 0);
        self.recent_list = list;
    }

    /// Hide `path` from the Home list (moving files inside `sessions_dir` to trash with Undo).
    pub(crate) fn remove_recent(&mut self, path: &Path) {
        let Some(entry) = self.recent_list.iter().find(|e| e.path == path).cloned() else {
            return;
        };
        if self.active_session_path.as_deref() == Some(path) {
            self.wait_for_packing(None);
            self.session_lock = None;
            self.autosave = None;
            self.active_session_path = None;
            self.has_active_session = false;
            self.opened_from_disk = false;
        }
        let (moved, left) = match &self.sessions_dir {
            Some(dir) if trash::is_in_sessions_dir(path, dir) => {
                match trash::move_to_trash(&entry, dir) {
                    Ok(m) => m,
                    Err(message) => return self.show_error(message, None),
                }
            }
            _ => (Vec::new(), None),
        };
        if let Some(r) = &self.recent_sessions {
            let _ = r.remove(path);
        }
        self.removed_notice = left;
        self.removed_undo = Some(RemovedRecent {
            entry,
            inside_sessions_dir: !moved.is_empty(),
            moved,
        });
        self.refresh_recents();
    }

    /// Restore the most recently removed session from `.flatfield-removed` / Undo bar.
    pub(crate) fn undo_remove_recent(&mut self) {
        let Some(removed) = self.removed_undo.take() else {
            return;
        };
        let outcome = match trash::restore_from_trash(&removed.entry, &removed.moved) {
            Ok(o) => o,
            Err(e) => {
                self.removed_undo = Some(removed);
                return self.show_error(save_error(&SessionError::Io(e)), None);
            }
        };
        self.removed_notice = outcome.renamed.then(|| {
            format!(
                "The old name was taken — restored as {}.",
                outcome.entry.title
            )
        });
        if let Some(r) = &self.recent_sessions {
            let _ = r.restore(outcome.entry);
        }
        self.refresh_recents();
    }

    /// Record `session` in the recents list. An autosave's in-memory
    /// manifest does not list its captures (they are synced only when
    /// written to disk), so sync the capture entries first — otherwise
    /// Home would say "0 spots measured" for a session in progress.
    pub(crate) fn record_recent(&self, path: &Path, session: &Session) {
        if let Some(recents) = &self.recent_sessions {
            let mut manifest = session.manifest.clone();
            manifest.captures = session.captures.iter().map(|c| c.entry.clone()).collect();
            let _ = recents.record(path, &Session::new(manifest));
        }
    }

    /// Recent sessions currently listed on Home.
    #[must_use]
    pub fn recent_entries(&self) -> &[RecentEntry] {
        &self.recent_list
    }

    /// Active or most recently saved/opened `.flatfield` session path.
    #[must_use]
    pub fn active_session_path(&self) -> Option<&Path> {
        self.active_session_path.as_deref()
    }

    /// Recovery notice from opening/resuming an interrupted measurement.
    #[must_use]
    pub fn recovery_notice(&self) -> Option<&str> {
        self.recovery_notice.as_deref()
    }

    /// What a session file stores for the subwoofer.
    pub(crate) fn stored_sub_answer(&self) -> Option<bool> {
        match self.kind.subwoofer_question() {
            SubwooferQuestion::Ask => self.sub_count.map(|n| n > 0),
            SubwooferQuestion::Assumed => Some(true),
            SubwooferQuestion::Skip => None,
        }
    }

    /// Note the answer to "Is there a subwoofer?" and save it with the measurement,
    /// if there is one on disk yet.
    pub(crate) fn set_sub_answer(&mut self, answer: bool) {
        if self.stored_sub_answer() == Some(answer) {
            return;
        }
        self.sub_count = Some(usize::from(answer));
        if self.read_only_session {
            return;
        }
        let stored = self.stored_sub_answer();
        if let Some(auto) = self.autosave.clone() {
            if let Ok(mut g) = auto.lock()
                && let Err(e) = store_sub_answer(&mut g, stored)
            {
                self.show_error(save_error(&e), Some(Retry::Save));
            }
            return;
        }
        let Some(path) = self.active_session_path.clone() else {
            return;
        };
        if !path.is_file() && !work_dir_for(&path).is_dir() && self.packing.is_none() {
            return;
        }
        // A finished file: rewritten in the background (unpacking and encoding the
        // recordings takes seconds).
        self.pack_file(None, (path, stored, None));
    }

    pub(crate) fn pack_file(&mut self, active: Option<AutosaveSession>, request: PackRequest) {
        let saved_decisions = request
            .2
            .as_deref()
            .map(|(d, _)| d.clone())
            .or_else(|| Some(self.decisions().clone()));
        let again = request.clone();
        let (path, sub, settings) = request;
        // The writer that resumes takes over this copy's hold on the file.
        let held = (active.is_none() && self.active_session_path.as_ref() == Some(&path))
            .then(|| self.session_lock.take())
            .flatten();
        let earlier = self.packing.take();
        let job = Worker::start(&self.repaint_ctx, move || {
            let earlier = earlier.and_then(Packing::wait);
            let packed = (|| {
                let mut auto = match active {
                    Some(auto) => auto,
                    None => AutosaveSession::resume_holding(&path, held)?.0,
                };
                store_sub_answer(&mut auto, sub)?;
                if let Some((d, score)) = settings.as_deref() {
                    let d = serde_json::to_value(d)?;
                    // The score saved is the one of the solve these settings made.
                    if auto.session().decisions != d || score.is_some() {
                        auto.set_scored_decisions(d, *score)?;
                    }
                }
                let session = without_samples(auto.session());
                auto.finish().map(|p| (path.clone(), p, session))
            })();
            let result = packed.map_err(|e| (e, Retry::Pack((path, sub, settings))));
            earlier.filter(Result::is_err).or(Some(result))
        });
        self.packing = Some(Packing(job, again));
        self.last_saved_decisions = saved_decisions;
    }

    /// Open a `.flatfield` session (or resume an unfinished `.flatfield.work`
    /// autosave directory). Finished sessions jump straight to Review with the
    /// measurement steps marked done and curves rebuilt from the raw captures;
    /// unfinished sessions resume autosave. Returns once it is open; the app
    /// itself uses [`Self::begin_open_session`].
    pub fn open_session(&mut self, path: impl AsRef<Path>) {
        let Some(path) = self.prepare_open(path.as_ref()) else {
            return;
        };
        self.wait_for_packing(None);
        let loaded = read_session(path);
        self.show_session(loaded);
    }

    /// As [`Self::open_session`], reading on a background thread so the screen
    /// keeps drawing; Home says "Opening…" until it is ready.
    pub fn begin_open_session(&mut self, path: impl AsRef<Path>) {
        let Some(path) = self.prepare_open(path.as_ref()) else {
            return;
        };
        self.set_screen(Screen::Home);
        self.start_packing();
        // The file being opened may be the one still being written.
        let packing = self.packing.take();
        let target = path.clone();
        let job = Worker::start(&self.repaint_ctx, move || {
            let packed = packing.and_then(Packing::wait);
            (packed, read_session(target))
        });
        self.opening = Some(Opening { path, job });
    }

    /// Whether a saved session is still being read.
    #[must_use]
    pub fn is_opening(&self) -> bool {
        self.opening.is_some()
    }

    /// Whether a measurement is still being written to its `.flatfield` file.
    #[must_use]
    pub fn is_saving_session(&self) -> bool {
        self.packing.is_some()
    }

    /// Stop sounds and name the session file for `path`, which may be the file
    /// or its `.flatfield.work` autosave directory. `None` while busy.
    pub(crate) fn prepare_open(&mut self, path: &Path) -> Option<PathBuf> {
        if self.is_measuring() || self.is_opening() {
            return None;
        }
        if let Some(active) = &self.active_level {
            active.stop.stop();
        }
        self.session_lock = None;
        let path = path.to_path_buf();
        if path.is_dir()
            && path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with(".flatfield.work"))
        {
            let s = path.to_string_lossy();
            Some(PathBuf::from(
                s.strip_suffix(".work").unwrap_or(&s).to_string(),
            ))
        } else {
            Some(path)
        }
    }

    /// Show a session that was just read, or say why it could not be.
    pub(crate) fn show_session(&mut self, loaded: Result<LoadedSession, String>) {
        let loaded = match loaded {
            Ok(l) => l,
            Err(msg) => {
                self.show_error(msg, None);
                return;
            }
        };
        let path = loaded.path;
        let session = loaded.session;
        self.error_message = None;
        self.retry = None;
        self.recovery_notice = loaded.recovery_notice;
        self.active_session_path = Some(path.clone());
        self.autosave = loaded.autosave.map(|a| Arc::new(Mutex::new(a)));
        self.from_work_dir = self.autosave.is_some();
        self.session_lock = loaded.session_lock;
        self.read_only_session = loaded.read_only;
        self.has_active_session = true;
        self.opened_from_disk = true;
        self.kind = session.manifest.scenario;
        self.sub_count = session.manifest.has_subwoofer.map(|on| {
            if on {
                session.manifest.subwoofer_count.unwrap_or(1).clamp(1, 999)
            } else {
                0
            }
        });
        self.seats = if self.kind == ScenarioKind::Stereo {
            session
                .manifest
                .spots
                .iter()
                .filter_map(|s| s.seat.as_deref())
                .collect::<std::collections::HashSet<_>>()
                .len()
                .max(1)
        } else {
            1
        };
        self.target_chosen = true;
        self.saved_level = session.manifest.level.clone();
        self.saved_level_history = session.manifest.level_history.clone();
        self.saved_devices = session.manifest.devices.clone();
        self.saved_channel_layout = Some(session.manifest.channel_layout.clone());
        self.error_db_noted = session.manifest.error_db;
        self.review.set_scenario(self.kind);
        self.review
            .set_decisions(Decisions::for_scenario(self.kind));
        self.export.sync_scenario(self.kind);
        self.export
            .set_subwoofer(self.stored_sub_answer().unwrap_or(false));
        self.scenario_confirmed = true;
        self.connect_confirmed = true;
        self.connected.clear_level();
        self.clear_level_ui();
        self.level_note = None;
        self.session_calibration = Some(loaded.calibration);
        if let Some(SessionCalibration::Calibrated(c)) = &self.session_calibration
            && let Some(s) = c.serial.as_deref()
        {
            support::note_serial(s);
        }
        let inp = session.manifest.devices.input.as_ref();
        self.session_mic_name = inp.and_then(|d| d.plain_name.clone());
        let labels: Vec<String> = session
            .manifest
            .spots
            .iter()
            .map(|s| s.label.clone())
            .collect();
        self.spot_table = spot_table_for(&labels).unwrap_or(&[]);
        self.spot_labels = labels;
        discard(
            &self.repaint_ctx,
            std::mem::replace(&mut self.spots, loaded.spots),
        );
        self.close_mic = loaded.close_mic;
        self.close_mic_note = (0, None);
        self.spot_weights = spot_weights(self.spot_table, self.spots.len());
        // Older files use the recognized placement table, or equal weights for
        // unknown layouts. Only Stereo records the active seat weights directly.
        if self.kind == ScenarioKind::Stereo {
            for (weight, spec) in self.spot_weights.iter_mut().zip(&session.manifest.spots) {
                if spec.weight.is_finite() && spec.weight > 0.0 {
                    *weight = spec.weight;
                }
            }
        }
        // Restore every Review setting (legacy files with `{}` keep defaults).
        if session.decisions != serde_json::json!({})
            && let Ok(saved) = serde_json::from_value::<Decisions>(session.decisions.clone())
        {
            self.review.set_decisions(saved);
        }
        self.last_saved_decisions = Some(self.decisions().clone());
        self.rebuild_overall();
        // Each measured spot's charts show its stored curves.
        self.loop_views = self
            .spots
            .iter()
            .map(|m| {
                Arc::new(Mutex::new(
                    m.as_ref()
                        .map(crate::measure_loop::view_of_measured)
                        .unwrap_or_default(),
                ))
            })
            .collect();
        self.current_spot = self.spots.iter().position(Option::is_none).unwrap_or(0);
        self.spot_status = None;
        let finished = self.is_measured();
        self.export_unlocked = finished || !self.from_work_dir;

        if let Some(recents) = &self.recent_sessions {
            let _ = recents.record(&path, &session);
        }
        self.refresh_recents();
        self.screen = if finished || !self.from_work_dir {
            Screen::Review
        } else {
            Screen::Measure
        };
    }

    /// Persist changed Review settings into an active autosave without packing.
    pub(crate) fn sync_decisions_to_autosave(&mut self) {
        if self.read_only_session {
            return;
        }
        let current = self.decisions().clone();
        if self.last_saved_decisions.as_ref() == Some(&current) {
            return;
        }
        if let Some(auto) = self.autosave.clone()
            && let Ok(mut g) = auto.lock()
        {
            match serde_json::to_value(&current).map_err(SessionError::from) {
                Ok(v) => {
                    if let Err(e) = g.set_decisions(v) {
                        self.show_error(save_error(&e), Some(Retry::Save));
                    } else {
                        self.last_saved_decisions = Some(current);
                    }
                }
                Err(e) => self.show_error(save_error(&e), Some(Retry::Save)),
            }
        }
    }

    /// Persist edited Review settings on a packed `.flatfield` session when changed.
    pub(crate) fn pack_changed_decisions(&mut self) {
        if self.read_only_session || self.autosave.is_some() {
            return;
        }
        let current = self.decisions().clone();
        if self.last_saved_decisions.as_ref() == Some(&current) {
            return;
        }
        let Some(path) = self.active_session_path.clone() else {
            return;
        };
        if !path.is_file() {
            return;
        }
        self.last_saved_decisions = Some(current);
        self.pack_file(None, (path, self.stored_sub_answer(), Some(self.scored())));
    }

    pub(crate) fn poll_session_files(&mut self, ctx: &egui::Context) {
        if !self.wait_for_packing(Some(Instant::now())) {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        let Some(done) = self.opening.as_ref().and_then(|o| o.job.poll()) else {
            if self.opening.is_some() {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
            return;
        };
        let Some(opening) = self.opening.take() else {
            return;
        };
        match done {
            Ok((packed, loaded)) => {
                self.show_session(loaded);
                self.note_packed(packed);
            }
            Err(()) => self.show_error(
                "Opening that measurement stopped unexpectedly. Press Try again.".to_string(),
                Some(Retry::Open(opening.path)),
            ),
        }
        ctx.request_repaint();
    }

    /// Package an active autosave `.work` directory into the final `.flatfield`
    /// zip, and return once it is written (closing the app).
    pub fn finish_autosave(&mut self) {
        self.start_packing();
        self.wait_for_packing(None);
    }

    /// Start zipping the active autosave in the background (leaving Review):
    /// encoding every recording takes seconds.
    pub(crate) fn start_packing(&mut self) {
        if self.autosave.is_none() || self.read_only_session {
            return;
        }
        self.wait_for_packing(None);
        let Some(arc) = self.autosave.take() else {
            return;
        };
        let auto = match Arc::try_unwrap(arc) {
            Ok(mutex) => mutex
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Err(shared) => {
                // Spot worker still holds a reference; keep it alive.
                self.autosave = Some(shared);
                return;
            }
        };
        let path = auto.target_path().to_owned();
        let settings = Some(self.scored());
        self.pack_file(Some(auto), (path, self.stored_sub_answer(), settings));
    }

    /// Wait until a background zip is written (needed before the file is read
    /// or measured into again), or `deadline` passes: false while it still writes.
    pub(crate) fn wait_for_packing(&mut self, deadline: Option<Instant>) -> bool {
        let Some(packing) = &self.packing else {
            return true;
        };
        let Some(done) = packing.0.wait(deadline) else {
            return false;
        };
        if let Some(Packing(_, request)) = self.packing.take() {
            self.note_packed(done.unwrap_or_else(|()| lost(request)));
        }
        true
    }

    /// Review's settings with the score of the solve that used exactly them, if it is done.
    fn scored(&self) -> Box<(Decisions, Option<f64>)> {
        let d = self.decisions().clone();
        let score = (self.review.solved())
            .filter(|s| s.decisions == d)
            .map(|s| s.session_miss().1)
            .filter(|e| e.is_finite());
        Box::new((d, score))
    }

    pub(crate) fn note_packed(&mut self, packed: Packed) {
        if let Some(Err((e, retry))) = packed {
            self.show_error(save_error(&e), Some(retry));
        } else if let Some(Ok((asked, path, session))) = packed {
            // Another file took the name meanwhile: this one went next to it.
            if asked != path {
                if self.active_session_path.as_ref() == Some(&asked) {
                    self.active_session_path = Some(path.clone());
                }
                if let Some(r) = &self.recent_sessions {
                    let _ = r.remove(&asked);
                }
                let name = |p: &Path| p.file_name().unwrap_or_default().display().to_string();
                self.recovery_notice = Some(format!(
                    "Another file took the name {}, so this measurement was saved as {}.",
                    name(&asked),
                    name(&path)
                ));
            }
            self.record_recent(&path, &session);
            self.refresh_recents();
            if self.active_session_path.as_deref() == Some(path.as_path())
                && self.session_lock.is_none()
                && !self.read_only_session
            {
                self.session_lock = SessionLock::acquire(lock_path_for(&path))
                    .ok()
                    .filter(SessionLock::is_locked);
            }
        }
    }

    pub(crate) fn build_calibration_copy(&self) -> Option<CalibrationCopy> {
        let loaded = self.connected.mic_calibration()?;
        let model = self
            .mic_model()
            .unwrap_or_else(|| "Measurement microphone".to_string());
        Some(loaded.build_copy(model, self.wants_ninety_deg()))
    }

    pub(crate) fn build_session_manifest(&self) -> Manifest {
        let chs = self.spot_channels();
        let layout = ChannelLayout {
            name: if chs.len() == 1 {
                "Mono".to_string()
            } else {
                "Stereo".to_string()
            },
            channels: chs
                .iter()
                .map(|c| ChannelSpec {
                    index: c.index,
                    id: c.label.to_ascii_lowercase().replace(' ', "-"),
                    label: c.label.clone(),
                })
                .collect(),
        };
        let mut m = Manifest::new(self.kind, layout);
        m.has_subwoofer = self.stored_sub_answer();
        let out_dev = self.connected.output_name().map(|name| {
            let dev = self.devices.iter().find(|d| d.is_output && d.name == name);
            let rate = dev
                .and_then(|d| d.default_output_config.as_ref().map(|c| c.sample_rate))
                .unwrap_or(48_000);
            let channels = dev.map(|d| d.max_channels.max(1));
            DeviceRecord {
                plain_name: Some(self.label_of(name, false)),
                technical_id: Some(name.to_string()),
                actual_sample_rate_hz: rate,
                channels,
            }
        });
        let in_dev = self.connected.input_name().map(|name| {
            let dev = self.devices.iter().find(|d| d.is_input && d.name == name);
            let rate = dev
                .and_then(|d| d.default_input_config.as_ref().map(|c| c.sample_rate))
                .unwrap_or(48_000);
            let channels = dev
                .and_then(|d| d.default_input_config.as_ref().map(|c| c.channels))
                .or(Some(1));
            DeviceRecord {
                plain_name: Some(self.label_of(name, true)),
                technical_id: Some(name.to_string()),
                actual_sample_rate_hz: rate,
                channels,
            }
        });
        m.devices = SessionDevices {
            output: out_dev.or_else(|| self.saved_devices.output.clone()),
            input: in_dev.or_else(|| self.saved_devices.input.clone()),
            host_model_id: self.saved_devices.host_model_id.clone(),
        };
        if let Some(lvl) = self.connected.level_setting().or(self.level_view.as_ref()) {
            m.level = Some(LevelRecord {
                digital_dbfs: lvl.digital_dbfs,
                target_spl: LEVEL_TARGETS.target_spl,
                measured_spl: lvl.assessment.as_ref().and_then(|a| a.reading_spl),
                band_centers_hz: lvl.bands.clone(),
                noise_floor_spl: lvl.noise_spl.clone(),
            });
        } else {
            m.level = self.saved_level.clone();
        }
        m.level_history = self.saved_level_history.clone();
        m.spots = if self.kind == ScenarioKind::Stereo {
            m.subwoofer_count = self.sub_count.filter(|&n| n > 1);
            crate::spots::stereo_plan(self.seats)
        } else {
            LAPTOP_SPOTS
                .iter()
                .enumerate()
                .map(|(i, s)| SpotSpec {
                    index: i + 1,
                    label: s.describe(),
                    seat: None,
                    weight: s.weight,
                    offset_cm: Some([s.out_cm, s.forward_cm, 0.0]),
                })
                .collect()
        };
        m
    }

    pub(crate) fn ensure_autosave(&mut self) -> Result<(), SessionError> {
        if self.read_only_session {
            return Err(SessionError::Locked(
                "Another copy of Flatfield has this measurement open — opened to look at only."
                    .into(),
            ));
        }
        self.wait_for_packing(None);
        if let Some(auto) = &self.autosave {
            if let Ok(mut g) = auto.lock() {
                if let Some(cal) = self.build_calibration_copy() {
                    g.set_calibration(Some(cal))?;
                }
                store_sub_answer(&mut g, self.stored_sub_answer())?;
                if let Some(level) = self.build_session_manifest().level
                    && g.session().manifest.level.as_ref() != Some(&level)
                {
                    g.update_manifest(|m| m.level_history.extend(m.level.replace(level)))?;
                }
            }
            return Ok(());
        }
        // Measuring again in a session that was already finished (zipped on
        // leaving Review) or opened from disk: unpack and keep going in the
        // same file instead of starting a second, half-empty one.
        if let Some(path) = self.active_session_path.clone()
            && (path.is_file() || work_dir_for(&path).is_dir())
        {
            let (auto, _) = AutosaveSession::resume_holding(&path, self.session_lock.take())?;
            self.autosave = Some(Arc::new(Mutex::new(auto)));
            return self.ensure_autosave();
        }
        if self.sessions_dir.is_none() && self.is_fake_audio {
            return Ok(());
        }
        let missing = || SessionError::Corrupt("No save folder is available.".into());
        let dir = self.sessions_dir.as_ref().ok_or_else(missing)?;
        std::fs::create_dir_all(dir)?;
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()) as i64;
        let stem = session_stem_at(secs, self.kind);
        let mut target_path = dir.join(format!("{stem}.flatfield"));
        let mut suffix = 2u32;
        while target_path.exists()
            || work_dir_for(&target_path).exists()
            || lock_path_for(&target_path).exists()
        {
            target_path = dir.join(format!("{stem} ({suffix}).flatfield"));
            suffix += 1;
        }
        let manifest = self.build_session_manifest();
        let mut attempt = 0u32;
        let mut auto = loop {
            match AutosaveSession::create(&target_path, manifest.clone()) {
                Ok(a) => break a,
                Err(SessionError::Io(e))
                    if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 32 =>
                {
                    attempt += 1;
                    target_path = dir.join(format!("{stem} ({suffix}).flatfield"));
                    suffix += 1;
                }
                Err(e) => return Err(e),
            }
        };
        auto.set_calibration(self.build_calibration_copy())?;
        auto.set_decisions(serde_json::to_value(self.review.decisions())?)?;
        if let Some(noise) = &self.noise_capture {
            let entry = CaptureEntry::noise_floor(None, 1, noise.input_sample_rate);
            let q = SessionCapture::from_f64_samples(entry.clone(), &noise.samples);
            auto.record_capture(entry, &q.samples)?;
        }
        self.record_recent(&target_path, auto.session());
        self.active_session_path = Some(target_path);
        self.autosave = Some(Arc::new(Mutex::new(auto)));
        self.refresh_recents();
        Ok(())
    }

    /// The session keeps Review's number ([`crate::review::SolvedReview::session_miss`])
    /// for the session list, whenever Review's solve changes it.
    pub(crate) fn note_error_db(&mut self) {
        let Some(e) = self.review.solved().map(|s| s.session_miss().1) else {
            return;
        };
        if !e.is_finite()
            || self.read_only_session
            || self.error_db_noted.is_some_and(|n| (n - e).abs() < 1e-9)
            || self.is_measuring()
        {
            return;
        }
        self.error_db_noted = Some(e);
        if let Some(auto) = self.autosave.clone()
            && let Ok(mut g) = auto.lock()
            && let Err(err) = g.update_manifest(|m| m.error_db = Some(e))
        {
            return self.show_error(save_error(&err), Some(Retry::Save));
        }
        if let (Some(path), Some(auto)) = (&self.active_session_path, &self.autosave)
            && let Ok(g) = auto.lock()
        {
            self.record_recent(path, g.session());
        }
    }
}

/// Default `$XDG_DATA_HOME/flatfield/sessions` folder for autosaved measurements.
pub(crate) fn default_sessions_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".local").join("share"))
        })
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })?;
    Some(base.join("flatfield").join("sessions"))
}

/// Plain, file-name-safe session file stem (`YYYY-MM-DD HH-MM <Scenario>`) in local time.
pub(crate) fn session_stem_at(unix_secs: i64, kind: ScenarioKind) -> String {
    let ts = crate::export_step::local_timestamp_hm(unix_secs);
    let sc = kind.title();
    format!("{ts} {sc}")
}

/// Plain, file-name-safe session filename (`YYYY-MM-DD HH-MM <Scenario>.flatfield`) in local time.
#[doc(hidden)]
#[must_use]
pub fn session_filename_at(unix_secs: i64, kind: ScenarioKind) -> String {
    format!("{}.flatfield", session_stem_at(unix_secs, kind))
}

/// The date part of an ISO-8601 timestamp, for the Home list.
pub(crate) fn recent_date(iso: &str) -> &str {
    iso.get(..10).unwrap_or(iso)
}

/// A saved session read and analysed, ready to show.
pub(crate) struct LoadedSession {
    pub(crate) path: PathBuf,
    /// The session's description; the recordings stay on the reading thread.
    pub(crate) session: Session,
    pub(crate) recovery_notice: Option<String>,
    /// Set when the measurement was unfinished and goes on being autosaved.
    pub(crate) autosave: Option<AutosaveSession>,
    pub(crate) session_lock: Option<SessionLock>,
    pub(crate) read_only: bool,
    /// The session's own calibration state (strictly isolated from connected mic).
    pub(crate) calibration: SessionCalibration,
    pub(crate) spots: Vec<Option<SpotMeasurement>>,
    /// Each speaker's close-mic bass curve.
    pub(crate) close_mic: Vec<SpeakerCurve>,
}

/// A session being opened on a background thread: reading and analysing every
/// recording takes seconds, so it never happens on the UI thread.
pub(crate) struct Opening {
    pub(crate) path: PathBuf,
    pub(crate) job: Worker<(Packed, Result<LoadedSession, String>)>,
}

/// A measurement being zipped in the background, and what to try again.
pub(crate) struct Packing(pub(crate) Worker<Packed>, PackRequest);

impl Packing {
    fn wait(self) -> Packed {
        let Packing(job, request) = self;
        job.wait(None)?.unwrap_or_else(|()| lost(request))
    }
}

/// A zip that stopped unexpectedly: the unpacked measurement is still whole.
pub(crate) fn lost(request: PackRequest) -> Packed {
    let e = std::io::Error::other("saving stopped unexpectedly");
    Some(Err((e.into(), Retry::Pack(request))))
}

/// A finished autosave: the `.flatfield` file written and what it holds.
pub(crate) type Packed = Option<Result<(PathBuf, PathBuf, Session), (SessionError, Retry)>>;

/// The session file, the subwoofer answer, and Review's settings with their score.
pub(crate) type PackRequest = (PathBuf, Option<bool>, Option<Box<(Decisions, Option<f64>)>>);

pub(crate) fn save_error(e: &SessionError) -> String {
    match e {
        SessionError::Corrupt(message) => message.clone(),
        SessionError::Io(e) if e.kind() == std::io::ErrorKind::StorageFull => {
            "Couldn’t save. The disk is full. Free some space and try again.".into()
        }
        _ => "Couldn’t save. Check the save folder and free space, then try again.".into(),
    }
}

/// `session`'s manifest, listing its recordings, without their samples (all
/// the recents list needs).
pub(crate) fn without_samples(session: &Session) -> Session {
    let mut manifest = session.manifest.clone();
    manifest.captures = session.captures.iter().map(|c| c.entry.clone()).collect();
    let mut slim = Session::new(manifest);
    slim.decisions = session.decisions.clone();
    slim.captures = session
        .captures
        .iter()
        .map(|c| SessionCapture {
            entry: c.entry.clone(),
            samples: Vec::new(),
        })
        .collect();
    slim
}

/// Read the session at `path` (resuming its autosave if unfinished) and rebuild
/// every spot's curves from the raw recordings. Slow; the app calls it on a
/// background thread. Uses strictly the session's own calibration, never the
/// connected microphone's.
pub(crate) fn read_session(path: PathBuf) -> Result<LoadedSession, String> {
    let (opened, autosave, session_lock, read_only) = if path.is_dir()
        || work_dir_for(&path).is_dir()
    {
        match AutosaveSession::resume(&path) {
            Ok((auto, opened)) => (opened, Some(auto), None, false),
            Err(SessionError::Locked(notice)) => {
                let mut opened = Session::open(&path).map_err(|e| e.plain_message())?;
                let msg = match opened.recovery_notice.take() {
                    Some(r) => format!("{notice} {r}"),
                    None => notice,
                };
                opened.recovery_notice = Some(msg);
                (opened, None, None, true)
            }
            Err(e) => return Err(e.plain_message()),
        }
    } else {
        if !path.is_file() {
            return Err(Session::open(&path)
                .expect_err("non-file session must fail")
                .plain_message());
        }
        let (session_lock, read_only, notice) = match SessionLock::acquire(lock_path_for(&path)) {
            Ok(lock) => (lock.is_locked().then_some(lock), false, None),
            Err(SessionError::Locked(msg)) => (None, true, Some(msg)),
            Err(SessionError::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
                ) =>
            {
                (
                    None,
                    true,
                    Some(
                        "This measurement is in a read-only folder — opened to look at only."
                            .into(),
                    ),
                )
            }
            Err(e) => return Err(e.plain_message()),
        };
        let mut opened = Session::open(&path).map_err(|e| e.plain_message())?;
        if let Some(msg) = notice {
            opened.recovery_notice = Some(msg);
        }
        (opened, None, session_lock, read_only)
    };
    if opened.session.decisions != serde_json::json!({}) {
        serde_json::from_value::<Decisions>(opened.session.decisions.clone())
            .map_err(|_| "The saved measurement settings are damaged.")?;
    }
    let calibration = match opened.session.calibration.as_ref() {
        None => SessionCalibration::Uncalibrated,
        Some(copy) => match copy.active_calibration() {
            Ok(Some(cal)) => SessionCalibration::Calibrated(cal),
            Ok(None) => SessionCalibration::Uncalibrated,
            Err(err) => SessionCalibration::Damaged(err.to_string()),
        },
    };
    let cal = calibration.cal();
    let max_cap_spot = opened
        .session
        .captures
        .iter()
        .filter_map(|c| c.entry.spot_index)
        .max()
        .unwrap_or(0);
    let n_spots = if opened.session.manifest.spots.is_empty() {
        max_cap_spot.max(LAPTOP_SPOTS.len())
    } else {
        opened.session.manifest.spots.len().max(max_cap_spot)
    };
    // A laptop's curves are room-free with the close-mic bass joined below; every other
    // setup keeps the room (owner 2026-12-05).
    let kind = opened.session.manifest.scenario;
    let close_mic = crate::spots::close_mic_curves(&opened.session.captures, cal);
    let spots = analyse_spots(n_spots, &opened.session.captures, cal)
        .into_iter()
        .map(|m| m.map(|m| m.for_scenario(kind, &close_mic, cal)))
        .collect();
    Ok(LoadedSession {
        close_mic,
        path,
        session: without_samples(&opened.session),
        recovery_notice: opened.recovery_notice,
        autosave,
        session_lock,
        read_only,
        calibration,
        spots,
    })
}

/// Write the subwoofer answer into `auto`'s manifest, when it differs.
pub(crate) fn store_sub_answer(
    auto: &mut AutosaveSession,
    answer: Option<bool>,
) -> Result<(), SessionError> {
    if auto.session().manifest.has_subwoofer != answer {
        auto.update_manifest(|m| m.has_subwoofer = answer)?;
    }
    Ok(())
}

/// Free a replaced measurement's curves and impulse responses off the UI
/// thread: handing tens of megabytes back takes longer than a frame.
pub(crate) fn discard<T: Send + 'static>(ctx: &egui::Context, old: T) {
    Worker::start(ctx, move || drop(old));
}
