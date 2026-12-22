//! Measuring a spot and the close-mic bass sweeps, run in the background.

use crate::measure_loop::{LoopRequest, LoopView, RecordTake, RecordVerdicts};
use crate::spots::{SpeakerCurve, SpotMeasurement, SpotStatus};
use crate::worker::Worker;
use flatfield_audio::spot::{LevelCheck, SpotChannel, SpotEvent, TOGETHER_LABEL};
use flatfield_audio::{
    AudioError, Backend, MeasureError, MeasureRequest, MeasureResult, StopHandle, SweepPreset,
    dbfs_to_linear,
};
use flatfield_cal::Calibration;
use flatfield_dsp::repeats::{TakeReport, Verdict};
use flatfield_dsp::timing::{RefParams, TimingError};
use flatfield_session::{
    CaptureEntry, ScenarioKind, SessionCapture, StimulusParams, TimingObservation,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::views::measure::*;

impl FlatfieldApp {
    /// The speakers measured at each spot ("Left", "Right"; one "Speaker"
    /// on a mono output).
    pub(crate) fn spot_channels(&self) -> Vec<SpotChannel> {
        match self.selected_output_max_channels() {
            1 => vec![SpotChannel {
                index: 0,
                label: "Speaker".into(),
            }],
            _ => vec![
                SpotChannel {
                    index: 0,
                    label: "Left".into(),
                },
                SpotChannel {
                    index: 1,
                    label: "Right".into(),
                },
            ],
        }
    }

    pub(crate) fn spot_labels(&self) -> Vec<String> {
        let ch = self.spot_channels();
        let mut l: Vec<String> = ch.iter().map(|c| c.label.clone()).collect();
        if ch.len() > 1 {
            l.push(TOGETHER_LABEL.to_string());
        }
        l
    }

    /// Measure the current spot: countdown, each speaker ×3, all together.
    /// Requires a [`ReadyToMeasure`] proof from [`Connected::ready_to_measure`].
    pub(crate) fn start_spot(&mut self, ctx: &egui::Context) {
        if self.is_playing() || self.needs_sub_answer() {
            return;
        }
        if self.read_only_session {
            self.show_error(
                "Another copy of Flatfield has this measurement open — opened to look at only."
                    .into(),
                None,
            );
            return;
        }
        if let Some(problem) = self.stereo_output_problem() {
            self.show_error(problem.to_string(), None);
            return;
        }
        let ready = match self.connected.ready_to_measure() {
            Ok(r) => r,
            Err(why) => {
                let retry = matches!(why, NotReady::NoInput).then_some(Retry::Devices);
                self.show_error(why.plain_message(), retry);
                return;
            }
        };
        self.error_message = None;
        self.retry = None;
        self.disconnect_error = false;
        let stop = StopHandle::new();
        let preset = if self.kind == ScenarioKind::Stereo {
            SweepPreset::Room
        } else {
            SweepPreset::Laptop
        };
        let base = ready.measure_request(preset, stop.clone());
        let mut record = None;
        // This run's captures, kept apart until it finishes: only a finished run
        // replaces the spot's captures in the session, as a whole.
        let mut commit = None;
        if let Err(e) = self.ensure_autosave() {
            return self.show_error(save_error(&e), Some(Retry::Measure));
        }
        let failure = Arc::new(OnceLock::new());
        if let Some(autosave) = self.autosave.clone() {
            let failed = failure.clone();
            let spot_idx = self.current_spot + 1;
            let staged: Arc<Mutex<Vec<SessionCapture>>> = Arc::new(Mutex::new(Vec::new()));
            commit = Some((Arc::clone(&autosave), spot_idx, Arc::clone(&staged)));
            let auto_take = Arc::clone(&autosave);
            let staged_take = Arc::clone(&staged);
            let staged_verdicts = Arc::clone(&staged);
            let base_req = base.clone();
            let on_take: Arc<RecordTake> = Arc::new(
                move |label: &str,
                      played: &[usize],
                      take: usize,
                      res: &MeasureResult,
                      through: Option<flatfield_session::PlayedCorrection>| {
                    let fs = f64::from(res.output_sample_rate);
                    let eff = res.effective_level_dbfs;
                    let amp = dbfs_to_linear(eff);
                    let sweep = base_req.preset.params(fs, amp);
                    let mut ref_p = RefParams::default_at(fs);
                    ref_p.amplitude = amp;
                    let stim = StimulusParams::standard(
                        sweep,
                        ref_p,
                        base_req.tail_s,
                        eff,
                        base_req.ceiling_dbfs,
                    );
                    let mut entry = CaptureEntry::sweep(
                        spot_idx,
                        label,
                        played.to_vec(),
                        take,
                        res.input_sample_rate,
                        stim,
                    );
                    entry.played_through = through;
                    entry.output_sample_rate_hz = res.output_sample_rate;
                    entry.playback_start_sample = res.capture.playback_start;
                    entry.timing = Some(TimingObservation {
                        ref_arrivals_samples: None,
                        drift_ppm: Some(res.drift_ppm),
                        drift_corrected: res.drift_corrected,
                        latency_s: Some(res.latency_s),
                        arrival_s: Some(res.arrival_s),
                        snr_db: Some(res.snr_db),
                        peak_dbfs: Some(res.peak_dbfs),
                        clipping: res.clipping,
                    });
                    let mut q = SessionCapture::from_f64_samples(entry, &res.capture.samples);
                    let mut s = staged_take.lock().unwrap();
                    if let Err(e) = auto_take.lock().unwrap().stage_sweep(&mut q, s.is_empty()) {
                        failed.get_or_init(|| e);
                        base_req.stop.stop();
                        return;
                    }
                    s.push(q);
                },
            );
            let on_verdicts: Arc<RecordVerdicts> =
                Arc::new(move |label: &str, reports: &[TakeReport]| {
                    let Ok(mut g) = staged_verdicts.lock() else {
                        return;
                    };
                    // One take per round; a later round can change an earlier
                    // verdict, so sync the flag both ways (the last report wins).
                    for (i, rep) in reports.iter().enumerate() {
                        let take_num = i + 1;
                        let Some(cap) = g
                            .iter_mut()
                            .find(|c| c.entry.target_label == label && c.entry.take == take_num)
                        else {
                            continue;
                        };
                        let (spoiled, reason) = match rep.verdict {
                            Verdict::Spoiled { excess_db } => (
                                true,
                                Some(format!("noise {excess_db:.0} dB above the other sweeps")),
                            ),
                            Verdict::Kept => (false, None),
                        };
                        cap.entry.spoiled = spoiled;
                        cap.entry.spoiled_reason = reason;
                    }
                });
            record = Some((on_take, on_verdicts));
        }

        self.spot_status = Some(SpotStatus::new(&self.spot_labels(), 1, self.countdown_s));
        let run_cal = ready.calibration().cloned();
        let req = LoopRequest {
            base,
            channels: self.spot_channels(),
            countdown_s: self.countdown_s,
            spot: self.current_spot,
            spots: self.spots.clone(),
            weights: self.spot_weights.clone(),
            decisions: self.review.decisions().clone(),
            cal: run_cal.clone(),
            record,
            reading: Some(ready.reading().clone()),
            ceiling: self.safe_ceiling.clone(),
            room_free: self.kind == ScenarioKind::Laptop,
            close_mic: self.close_mic.clone(),
        };
        let view = self.loop_view(self.current_spot);
        if let Ok(mut v) = view.lock() {
            *v = LoopView::default();
        }
        let backend = Arc::clone(&self.backend);
        let ctx_clone = ctx.clone();
        let (tx, rx) = channel();
        let view_tx = Arc::clone(&view);
        // How loud a try may be if the spot is not heard. Once a spot has been measured,
        // its level is the loudest proven here. The first may go up by what the digital
        // headroom and the ear limit leave on every band.
        let from = req.base.level_dbfs;
        let max = if self.spots.iter().all(Option::is_none) && self.safe_ceiling.is_none() {
            let (room, _) = crate::safe_level::pre_ceiling(req.reading.as_ref(), &req.base);
            from + room.into_iter().fold(f64::INFINITY, f64::min).max(0.0)
        } else {
            from
        };
        let louder = Louder::default();
        let louder_tx = Arc::clone(&louder);
        let failed = failure.clone();
        let outcome = Worker::start(ctx, move || {
            let mut req = req;
            let reading = req.reading.clone();
            let stop = req.base.stop.clone();
            let res = louder_until_heard(from, max, &stop, &louder_tx, |level| {
                if level > req.base.level_dbfs {
                    req.countdown_s = 0.0;
                }
                req.base.level_dbfs = level;
                if let Some((_, _, staged)) = &commit {
                    staged.lock().unwrap().clear();
                }
                // The Level step read the room at the first level: as much louder now.
                req.reading = reading.clone().map(|mut r| {
                    for band in &mut r.bands {
                        band.1 += level - from;
                    }
                    r
                });
                crate::measure_loop::run_spot(&*backend, &req, &view_tx, &tx, &ctx_clone)
            });
            if res.is_ok()
                && failed.get().is_none()
                && let Some((auto, spot_idx, staged)) = commit
            {
                let v = view_tx.lock().unwrap();
                let mut caps = staged.lock().map(|mut s| std::mem::take(&mut *s));
                // Each speaker's model adjustment goes with its last sweep.
                if let (Ok(caps), Ok(m)) = (&mut caps, &res) {
                    caps.retain(|c| c.entry.take <= v.rounds);
                    for sc in m.curves.iter().filter(|c| !c.curve.adjust_db.is_empty()) {
                        if let Some(c) = caps
                            .iter_mut()
                            .rev()
                            .find(|c| c.entry.target_label == sc.label && !c.entry.spoiled)
                        {
                            c.entry.model_adjust_db = Some(sc.curve.adjust_db.clone());
                        }
                    }
                }
                if let (Ok(caps), Ok(mut g)) = (caps, auto.lock()) {
                    let mut d = req.decisions;
                    if !v.proven.is_empty() {
                        d.set_proven(&v.proven, false);
                    }
                    let error = crate::measure_loop::session_error_db(&v);
                    drop(v);
                    let save = || g.complete_spot(spot_idx, caps, serde_json::to_value(d)?, error);
                    if let Err(e) = save() {
                        failed.get_or_init(|| e);
                    }
                }
            }
            res
        });
        self.spot_run = Some(SpotRun {
            spot: self.current_spot,
            close: None,
            cal: run_cal,
            stop,
            events: rx,
            outcome,
            save_error: failure,
            louder,
            lost: false,
            eta: Mutex::new(f64::INFINITY),
        });
        ctx.request_repaint();
    }

    /// The next speaker whose bass Measure asks to measure up close: a laptop, every spot
    /// measured, some spot's bass too quiet to measure at the ears, and that speaker not
    /// measured up close yet (owner 2026-12-05).
    #[must_use]
    pub fn close_mic_next(&self) -> Option<String> {
        if self.kind != ScenarioKind::Laptop
            || self.review.decisions().close_mic_skipped
            || self.spots.iter().any(Option::is_none)
            || !crate::spots::bass_too_quiet(&self.spots)
        {
            return None;
        }
        self.spot_channels()
            .into_iter()
            .map(|c| c.label)
            .find(|l| !self.close_mic.iter().any(|c| &c.label == l))
    }

    /// Each speaker's close-mic bass curve measured so far.
    #[must_use]
    pub fn close_mic_curves(&self) -> &[SpeakerCurve] {
        &self.close_mic
    }

    /// One short bass sweep ([`SweepPreset::CloseMic`]) of the next speaker with the mic
    /// about 2 cm in front of it ([`Self::close_mic_next`]). Its level check plays
    /// [`CLOSE_MIC_QUIETER_DB`] under the spots' level, and the sweep then plays at the
    /// level that check calls for ([`measure_close_mic`]; never clip: owner 2026-12-02).
    pub(crate) fn start_close_mic(&mut self, ctx: &egui::Context) {
        if self.is_playing() {
            return;
        }
        if self.read_only_session {
            self.show_error(
                "Another copy of Flatfield has this measurement open — opened to look at only."
                    .into(),
                None,
            );
            return;
        }
        let Some(label) = self.close_mic_next() else {
            return;
        };
        if let Some(problem) = self.stereo_output_problem() {
            self.show_error(problem.to_string(), None);
            return;
        }
        let ready = match self.connected.ready_to_measure() {
            Ok(r) => r,
            Err(why) => {
                self.show_error(why.plain_message(), None);
                return;
            }
        };
        let Some(ch) = self.spot_channels().into_iter().find(|c| c.label == label) else {
            return;
        };
        self.error_message = None;
        self.retry = None;
        self.disconnect_error = false;
        let stop = StopHandle::new();
        let base = ready.close_mic_request(CLOSE_MIC_QUIETER_DB, stop.clone());
        let cal = ready.calibration().cloned();
        let run_cal = cal.clone();
        if let Err(e) = self.ensure_autosave() {
            return self.show_error(save_error(&e), Some(Retry::CloseMic));
        }
        let autosave = self.autosave.clone();
        let failure = Arc::new(OnceLock::new());
        let failed = failure.clone();
        let countdown = self.countdown_s;
        let plain = ready.digital_dbfs();
        self.spot_status = Some(SpotStatus::new(std::slice::from_ref(&label), 1, countdown));
        let ears: Vec<crate::plot::MeasuredCurve> = self
            .spots
            .iter()
            .flatten()
            .filter_map(|m| {
                m.curves
                    .iter()
                    .find(|c| c.label == label)
                    .map(|c| c.curve.clone())
            })
            .collect();
        let backend = Arc::clone(&self.backend);
        let (tx, rx) = channel();
        let who = label.clone();
        let louder = Louder::default();
        let louder_tx = Arc::clone(&louder);
        let outcome = Worker::start(ctx, move || {
            // Not heard: the level check starts louder, up to the spots' plain level.
            let mut countdown = countdown;
            louder_until_heard(base.level_dbfs, plain, &base.stop, &louder_tx, |level| {
                let mut quiet = base.clone();
                quiet.level_dbfs = level;
                let wait = std::mem::take(&mut countdown);
                measure_close_mic(&*backend, quiet, plain, &ch, wait, &tx)
            })
            .and_then(|(m, r)| {
                let ear_refs: Vec<&crate::plot::MeasuredCurve> = ears.iter().collect();
                let f1 = base.preset.params(f64::from(r.output_sample_rate), 1.0).f1;
                let close_curve = crate::plot::MeasuredCurve::from_ir_band(
                    &r.ir,
                    cal.as_ref(),
                    f1.max(crate::plot::NEARFIELD_F1_HZ),
                );
                if !crate::spots::close_mic_agrees(&ear_refs, &close_curve) {
                    return Err(MeasureError::WrongSpeaker {
                        expected: who.clone(),
                    });
                }
                if let Some(auto) = &autosave
                    && let Ok(mut g) = auto.lock()
                {
                    let q = close_mic_entry(&base, &who, &r);
                    if let Err(e) = g.record_capture(q.entry, &q.samples) {
                        failed.get_or_init(|| e);
                    }
                }
                Ok(SpotMeasurement::from_result(&m, cal.as_ref()))
            })
        });
        self.spot_run = Some(SpotRun {
            spot: self.current_spot,
            close: Some(label),
            cal: run_cal,
            stop,
            events: rx,
            outcome,
            save_error: failure,
            louder,
            lost: false,
            eta: Mutex::new(f64::INFINITY),
        });
        ctx.request_repaint();
    }

    /// Spot `i`'s loop view (created on first use).
    pub(crate) fn loop_view(&mut self, i: usize) -> Arc<Mutex<LoopView>> {
        while self.loop_views.len() <= i {
            self.loop_views
                .push(Arc::new(Mutex::new(LoopView::default())));
        }
        Arc::clone(&self.loop_views[i])
    }

    pub(crate) fn poll_spot(&mut self, ctx: &egui::Context) {
        let Some(run) = &self.spot_run else {
            return;
        };
        if let Some(status) = &mut self.spot_status {
            for e in run.events.try_iter() {
                status.apply(&e);
            }
        }
        // Stopped during the countdown: nothing is playing, so the spot ends
        // now even if the worker is still setting up. The worker checks its
        // stop before each sound and returns; a sweep caught starting at that
        // instant hears the stop and fades out at once (SPEC §11).
        let silent_stop = run.stop.is_stopped()
            && self
                .spot_status
                .as_ref()
                .is_some_and(|s| s.countdown_s.is_some());
        let finished = if silent_stop {
            Some(Err(MeasureError::Stopped))
        } else {
            run.outcome.audio_result()
        };
        let Some(res) = finished else {
            ctx.request_repaint_after(Duration::from_millis(30));
            return;
        };
        let spot = run.spot;
        let close = run.close.clone();
        let lost = run.lost;
        let cal = run.cal.clone();
        if let Some(e) = run.save_error.get() {
            let message = save_error(e);
            self.spot_run = None;
            self.show_kept(spot);
            let retry = close.map_or(Retry::Measure, |_| Retry::CloseMic);
            return self.show_error(message, Some(retry));
        }
        // A spot only heard louder: that is the measuring level from here on.
        if res.is_ok()
            && close.is_none()
            && let Some(level) = run.louder.lock().ok().and_then(|l| *l)
        {
            self.connected.set_checked_level_dbfs(level);
        }
        self.spot_run = None;
        if lost && res.is_err() {
            // The message saying what was unplugged is the one to read.
            self.show_kept(spot);
            self.spot_status = None;
            self.error_message
                .get_or_insert_with(|| "Measurement stopped.".to_string());
            return;
        }
        if let (Some(label), Ok(m)) = (&close, &res) {
            // A close-mic sweep: that speaker's bass, joined onto every spot's curves.
            if !lost {
                self.error_message = None;
            }
            if let Some(c) = m.curves.iter().find(|c| &c.label == label) {
                self.close_mic.retain(|x| &x.label != label);
                self.close_mic.push(c.clone());
            }
            if let Some(s) = &mut self.spot_status {
                s.headline = format!("{} speaker measured up close", speaker_word(label));
            }
            for slot in &mut self.spots {
                *slot = slot
                    .take()
                    .map(|m| m.for_scenario(self.kind, &self.close_mic, cal.as_ref()));
            }
            self.review.notify_measurements_changed();
            self.rebuild_overall();
            return;
        }
        match res {
            Ok(m) => {
                if !lost {
                    self.error_message = None;
                }
                if let Some(s) = &mut self.spot_status {
                    s.headline = format!("Spot {} measured", spot + 1);
                    s.targets.clone_from(&m.targets);
                }
                self.spots[spot] = Some(m.for_scenario(self.kind, &self.close_mic, cal.as_ref()));
                if self.opened_from_disk {
                    self.session_calibration = Some(match cal {
                        Some(c) => SessionCalibration::Calibrated(c),
                        None => SessionCalibration::Uncalibrated,
                    });
                }
                // The safe ceiling the first spot probed holds for every later spot.
                if let Ok(v) = self.loop_view(spot).lock()
                    && !v.ceiling.is_empty()
                {
                    self.safe_ceiling = Some(v.ceiling.clone());
                }
                // The boost limits this spot measured: Review solves with them.
                let proven = self
                    .loop_view(spot)
                    .lock()
                    .map(|v| v.proven.clone())
                    .unwrap_or_default();
                if !proven.is_empty() {
                    let mut d = self.review.decisions().clone();
                    d.set_proven(&proven, false);
                    self.review.set_decisions(d);
                }
                self.rebuild_overall();
                if let (Some(path), Some(auto)) = (&self.active_session_path, &self.autosave)
                    && let Ok(g) = auto.lock()
                {
                    self.record_recent(path, g.session());
                }
            }
            Err(MeasureError::Stopped) => {
                self.show_kept(spot);
                if let Some(s) = &mut self.spot_status {
                    s.headline = "Stopped".to_string();
                    s.countdown_s = None;
                }
            }
            Err(err @ MeasureError::VolumeChanged(_)) => {
                // The volume changed since Level: its check no longer holds.
                self.show_kept(spot);
                self.connected.clear_level();
                self.level_confirmed = false;
                self.level_view = None;
                self.level_note = None;
                self.safe_ceiling = None;
                self.spot_status = None;
                self.screen = Screen::Level;
                self.show_error(err.plain_message(), None);
            }
            Err(err) => {
                self.show_kept(spot);
                let msg = if not_heard(&err) {
                    NOT_HEARD.to_string()
                } else {
                    self.plain_error(&err)
                };
                let retry = if close.is_some() {
                    Retry::CloseMic
                } else {
                    Retry::Measure
                };
                self.show_error(msg, Some(retry));
                self.spot_status = None;
            }
        }
    }

    /// After a run that did not finish, spot `i`'s charts show what is kept: its
    /// earlier measurement, or nothing.
    pub(crate) fn show_kept(&mut self, i: usize) {
        let kept = self.spots[i]
            .as_ref()
            .map(crate::measure_loop::view_of_measured)
            .unwrap_or_default();
        if let Ok(mut v) = self.loop_view(i).lock() {
            *v = kept;
        }
    }

    /// Show spot `i` on the Measure screen (as clicking its dot does).
    pub fn select_spot(&mut self, i: usize) {
        self.go_spot(i);
    }

    /// Show spot `i` on the Measure screen.
    pub(crate) fn go_spot(&mut self, i: usize) {
        if self.is_measuring() || i >= self.spots.len() {
            return;
        }
        self.current_spot = i;
        self.spot_status = None;
        self.error_message = None;
    }

    /// The first spot after the current one (wrapping) not measured yet.
    pub(crate) fn next_unmeasured(&self) -> Option<usize> {
        let n = self.spots.len();
        (1..=n)
            .map(|k| (self.current_spot + k) % n)
            .find(|&i| self.spots[i].is_none())
    }

    pub(crate) fn skip_close_mic(&mut self) {
        let mut d = self.review.decisions().clone();
        d.close_mic_skipped = true;
        self.review.set_decisions(d.clone());
        if let Some(auto) = &self.autosave
            && let Ok(mut g) = auto.lock()
        {
            let _ = g.set_decisions(serde_json::to_value(&d).unwrap_or_default());
        }
        self.error_message = None;
        self.retry = None;
        self.spot_status = None;
        self.rebuild_overall();
    }
}

/// How much quieter than the spots' plain level the close-mic level check plays, dB. By
/// inverse distance (6 dB per halving) a small source heard from 2 cm instead of ~50 cm
/// is up to 20·log10(25) ≈ 28 dB louder; a real laptop gains less, as 2 cm is close to
/// the driver's own size and the ears' reading includes the desk's reflection. So the
/// check starts quiet enough to stay under the mic's limit in the usual case, and the
/// sweep's level comes from what the check hears ([`LevelCheck`]), not from this.
pub const CLOSE_MIC_QUIETER_DB: f64 = 15.0;

/// How much louder each automatic try plays when a measurement was not heard, dB.
pub(crate) const LOUDER_STEP_DB: f64 = 6.0;

/// Shown while a measurement that was not heard is played again, louder.
pub const LOUDER_NOTE: &str = "Couldn't hear that, so trying a bit louder…";

/// Shown only after the loudest safe try was not heard either: the one time the person
/// has something to do.
pub const NOT_HEARD: &str = "Couldn't hear the speaker, even at the loudest safe level. \
     Check that the mic is plugged in and held where the screen shows, and that the \
     speakers aren't muted, then press Try again.";

/// Whether the recording did not hold the sweep's timing chirps.
pub(crate) fn not_heard(e: &MeasureError) -> bool {
    matches!(
        e,
        MeasureError::Timing(TimingError::RefNotFound | TimingError::CaptureTooShort)
    )
}

/// Run `measure` at `from_dbfs`, and each time it was not heard again [`LOUDER_STEP_DB`]
/// louder, up to and never past `max_dbfs`, without asking the person anything (owner
/// 2026-12-07). `louder` holds the level of each louder try.
pub(crate) fn louder_until_heard<T>(
    from_dbfs: f64,
    max_dbfs: f64,
    stop: &StopHandle,
    louder: &Mutex<Option<f64>>,
    mut measure: impl FnMut(f64) -> Result<T, MeasureError>,
) -> Result<T, MeasureError> {
    let mut level = from_dbfs.min(max_dbfs);
    loop {
        match measure(level) {
            Err(e) if not_heard(&e) && level < max_dbfs - 1e-9 && !stop.is_stopped() => {
                level = (level + LOUDER_STEP_DB).min(max_dbfs);
                if let Ok(mut l) = louder.lock() {
                    *l = Some(level);
                }
            }
            r => return r,
        }
    }
}

/// A speaker's name for a sentence: "Left", "Right", "Speaker".
pub(crate) fn speaker_word(label: &str) -> String {
    label.to_string()
}

/// The mic peak the close-mic sweep aims for, dBFS: its bass gains over the ears' reading
/// exactly what its peak gains over theirs (same mic, same room noise), so it plays as
/// loud as the mic's headroom allows, with 6 dB to spare.
pub const CLOSE_MIC_PEAK_DBFS: f64 = -6.0;

/// A close-mic take peaking under this is played again louder, dBFS.
pub(crate) const CLOSE_MIC_RETAKE_UNDER_DBFS: f64 = -15.0;

/// The close-mic sweep of `ch`: after the countdown a short level check at `base`'s quiet
/// level, then one sweep at the level that puts its peak on [`CLOSE_MIC_PEAK_DBFS`],
/// never louder than `max_level_dbfs` (the spots' plain level: what the speaker already
/// played). Only if the mic was moved in between is it played again: 10 dB quieter after
/// a clipped take (never clip), louder after one under [`CLOSE_MIC_RETAKE_UNDER_DBFS`]
/// that had room to be. Returns the spot result and its take.
pub(crate) fn measure_close_mic(
    backend: &dyn Backend,
    mut base: MeasureRequest,
    max_level_dbfs: f64,
    ch: &SpotChannel,
    countdown_s: f64,
    events: &std::sync::mpsc::Sender<SpotEvent>,
) -> Result<(flatfield_audio::spot::SpotResult, MeasureResult), MeasureError> {
    for attempt in 0..3 {
        let mut sr = flatfield_audio::spot::SpotRequest::new(base.clone(), vec![ch.clone()]);
        sr.repeats = 1;
        sr.max_retakes = 0;
        sr.together = false;
        sr.start_delay_s = if attempt == 0 { countdown_s } else { 0.0 };
        sr.countdown_beeps = attempt == 0;
        sr.level_check = (attempt == 0).then_some(LevelCheck {
            target_peak_dbfs: CLOSE_MIC_PEAK_DBFS,
            max_level_dbfs,
            min_level_dbfs: MIN_LEVEL_DBFS,
        });
        let (r, take) = match flatfield_audio::spot::measure_spot(backend, &sr, events) {
            Ok(r) => {
                let Some(take) = r.channels.first().and_then(|t| t.takes.last()).cloned() else {
                    return Err(MeasureError::SolveFailed);
                };
                (r, take)
            }
            Err(MeasureError::Clipped) if attempt < 2 => {
                base.level_dbfs = (base.level_dbfs - 10.0).max(MIN_LEVEL_DBFS);
                continue;
            }
            Err(e) => return Err(e),
        };
        let louder = (CLOSE_MIC_PEAK_DBFS - take.peak_dbfs)
            .min(max_level_dbfs - take.effective_level_dbfs)
            .max(0.0);
        let next = if take.clipping {
            -10.0
        } else if take.peak_dbfs < CLOSE_MIC_RETAKE_UNDER_DBFS && louder >= 3.0 {
            louder
        } else {
            return Ok((r, take));
        };
        if attempt == 2 {
            if take.clipping {
                return Err(MeasureError::Audio(AudioError::Backend(
                    "the microphone clipped even 20 dB quieter; hold it a little further away"
                        .to_string(),
                )));
            }
            return Ok((r, take));
        }
        base.level_dbfs = (take.effective_level_dbfs + next).max(MIN_LEVEL_DBFS);
    }
    Err(MeasureError::SolveFailed)
}

/// The session's record of a close-mic sweep of `label` (no spot).
pub(crate) fn close_mic_entry(
    base: &MeasureRequest,
    label: &str,
    res: &MeasureResult,
) -> SessionCapture {
    let fs = f64::from(res.output_sample_rate);
    let eff = res.effective_level_dbfs;
    let amp = dbfs_to_linear(eff);
    let sweep = base.preset.params(fs, amp);
    let mut ref_p = RefParams::default_at(fs);
    ref_p.amplitude = amp;
    let stim = StimulusParams::standard(sweep, ref_p, base.tail_s, eff, base.ceiling_dbfs);
    let mut entry = CaptureEntry::sweep(
        0,
        label,
        vec![usize::from(label == "Right")],
        1,
        res.input_sample_rate,
        stim,
    );
    entry.spot_index = None;
    entry.close_mic = true;
    entry.file = format!("close-mic-{}.flac", label.to_lowercase());
    entry.output_sample_rate_hz = res.output_sample_rate;
    entry.playback_start_sample = res.capture.playback_start;
    SessionCapture::from_f64_samples(entry, &res.capture.samples)
}

/// Every spot's measurement from its recordings, spots shared out over the
/// cores (one is left for the screen).
pub(crate) fn analyse_spots(
    n_spots: usize,
    captures: &[SessionCapture],
    cal: Option<&Calibration>,
) -> Vec<Option<SpotMeasurement>> {
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get().saturating_sub(1))
        .clamp(1, n_spots.max(1));
    let next = AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<SpotMeasurement>>> =
        (0..n_spots).map(|_| Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(slot) = slots.get(i) else { break };
                    let m = SpotMeasurement::from_captures(i + 1, captures, cal);
                    if let Ok(mut g) = slot.lock() {
                        *g = m;
                    }
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|s| {
            s.into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
        .collect()
}

#[cfg(test)]
mod louder_tests {
    use super::*;
    use flatfield_session::{ChannelLayout, Manifest};

    /// The levels tried when nothing under `heard_at` dBFS is heard.
    fn tried(from: f64, max: f64, heard_at: f64) -> (Vec<f64>, bool, Option<f64>) {
        let (mut levels, louder) = (Vec::new(), Mutex::new(None));
        let heard = louder_until_heard(from, max, &StopHandle::new(), &louder, |level| {
            levels.push(level);
            if level >= heard_at {
                Ok(())
            } else {
                Err(MeasureError::Timing(TimingError::RefNotFound))
            }
        })
        .is_ok();
        let said = *louder.lock().unwrap();
        (levels, heard, said)
    }

    #[test]
    fn louder_in_6_db_steps_and_never_past_the_safe_level() {
        // Heard at once: one try, nothing to say.
        assert_eq!(tried(-28.0, -10.0, -30.0), (vec![-28.0], true, None));
        // Heard only 6 and 12 dB louder.
        assert_eq!(
            tried(-28.0, -10.0, -23.0),
            (vec![-28.0, -22.0], true, Some(-22.0))
        );
        assert_eq!(
            tried(-28.0, -10.0, -17.0),
            (vec![-28.0, -22.0, -16.0], true, Some(-16.0))
        );
        // Never heard: ends on the safe level itself, and nothing above it.
        assert_eq!(
            tried(-28.0, -13.0, 0.0),
            (vec![-28.0, -22.0, -16.0, -13.0], false, Some(-13.0))
        );
        // No room: one try.
        assert_eq!(tried(-11.0, -11.0, 0.0), (vec![-11.0], false, None));
    }

    #[test]
    fn other_errors_and_a_stop_are_not_tried_louder() {
        let louder = Mutex::new(None);
        let mut n = 0;
        let r: Result<(), _> =
            louder_until_heard(-28.0, -10.0, &StopHandle::new(), &louder, |_| {
                n += 1;
                Err(MeasureError::SolveFailed)
            });
        assert_eq!((r, n), (Err(MeasureError::SolveFailed), 1));
        let stop = StopHandle::new();
        stop.stop();
        let r: Result<(), _> = louder_until_heard(-28.0, -10.0, &stop, &louder, |_| {
            n += 1;
            Err(MeasureError::Timing(TimingError::RefNotFound))
        });
        assert!(r.is_err());
        assert_eq!(n, 2);
    }

    #[test]
    fn session_filename_uses_local_timestamp_while_manifest_stays_utc() {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()) as i64;
        let expected_hm = crate::export_step::local_timestamp_hm(secs);
        assert_eq!(
            session_filename_at(secs, ScenarioKind::Laptop),
            format!("{expected_hm} Laptop.flatfield")
        );
        let manifest = Manifest::new(ScenarioKind::Laptop, ChannelLayout::stereo());
        assert!(
            manifest.created_at.ends_with('Z'),
            "manifest created_at must remain ISO-8601 UTC: {}",
            manifest.created_at
        );
    }
}
