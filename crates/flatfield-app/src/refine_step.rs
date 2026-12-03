//! The Refine step (SPEC §4 step 6b): play every measured spot's sweeps again through
//! the exact correction the export would write, compare with the prediction, and
//! fine-tune the correction before anything is saved. The maths is
//! [`flatfield_dsp::refine`]; this is the screen and the measuring around it.

use crate::app::{card_frame, draw_spot_status};
use crate::plot::{MeasuredCurve, NEARFIELD_F1_HZ, Series, draw_response_plot_multi};
use crate::spot_diagram;
use crate::spots::{Spot, SpotMeasurement, SpotStatus, measured_weights, spot_label};
use crate::theme::{
    CARD_GUTTER, CARD_PADDING, SPACE_MD, SPACE_SM, SPACE_XS, Tokens, heading_style,
};
use egui::{RichText, Stroke, TextStyle, vec2};
use flatfield_audio::safety::DEFAULT_CEILING_DBFS;
use flatfield_audio::spot::{SpotChannel, SpotEvent, SpotRequest, TOGETHER_LABEL, measure_spot};
use flatfield_audio::{
    Backend, MeasureError, MeasureRequest, StopHandle, SweepFilter, SweepPreset,
};
use flatfield_cal::Calibration;
use flatfield_dsp::correction::{ChannelMode, Correction};
use flatfield_dsp::deconv::Ir;
use flatfield_dsp::fdw::FdwParams;
use flatfield_dsp::optimize::LINK_HZ;
use flatfield_dsp::refine::{
    MAX_PASSES, PassResult, RefineInput, behaviour_line, refine_pass, result_line,
};
use flatfield_dsp::target::{ChannelMeasurements, Rules, Target, grid};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The one-sentence explanation shown under the title.
pub const EXPLAIN: &str = "Flatfield plays the sweeps again with the correction applied, at the \
                           same spots, to check it and fine-tune it before you save anything.";
/// What Skip means, in plain words.
pub const SKIP_WARNING: &str =
    "If you skip, the correction will not have been checked with real sound.";
/// Shown once Skip was pressed.
pub const SKIPPED: &str = "Skipped: the correction has not been checked with real sound.";

type Slot<T> = Arc<Mutex<Option<T>>>;

/// What Refine needs from the rest of the app, built each frame on this screen.
pub struct RefineEnv<'a> {
    pub backend: &'a Arc<dyn Backend>,
    pub output: Option<&'a str>,
    pub input: Option<&'a str>,
    pub level_dbfs: f64,
    pub countdown_s: f64,
    pub cal: Option<&'a Calibration>,
    pub channels: Vec<SpotChannel>,
    pub labels: Vec<String>,
    /// Measure's spots (index = spot number − 1).
    pub spots: &'a [Option<SpotMeasurement>],
    /// Active session's spot table (`&[]` when unmatched).
    pub spot_table: &'a [Spot],
    /// Stored manifest spot labels (fallback when `spot_table` is empty).
    pub spot_labels: &'a [String],
}

/// What the bottom bar's primary button does on Refine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefineAction {
    MeasureSpot,
    GoSpot(usize),
}

/// Each speaker's overlay after a pass: plain, predicted, measured with correction.
struct Overlay {
    name: String,
    before: MeasuredCurve,
    predicted: MeasuredCurve,
    measured: MeasuredCurve,
    result: String,
    behaviour: String,
}

struct Run {
    /// Index into `pass_spots`.
    at: usize,
    stop: StopHandle,
    events: Receiver<SpotEvent>,
    outcome: Slot<Result<SpotMeasurement, MeasureError>>,
}

/// Refine's state; lives in the app.
#[derive(Default)]
pub struct RefineState {
    /// Fingerprint of the measurements the source was built from.
    key: Option<u64>,
    input: Option<Arc<RefineInput>>,
    /// The correction being checked in this pass.
    checked: Option<Correction>,
    solving: Option<Slot<(Arc<RefineInput>, Correction)>>,
    /// Measure's spot numbers (0-based) this pass plays at.
    pass_spots: Vec<usize>,
    got: Vec<Option<SpotMeasurement>>,
    /// Index into `pass_spots` shown now.
    at: usize,
    run: Option<Run>,
    status: Option<SpotStatus>,
    pass: usize,
    analysing: Option<Slot<PassResult>>,
    last: Option<PassResult>,
    overlays: Vec<Overlay>,
    /// Lowest measured region-wide error so far, and the correction it was measured with.
    best: Option<(f64, Correction)>,
    /// The correction to export once a pass ran.
    refined: Option<Correction>,
    note: Option<String>,
    skipped: bool,
    /// The mic calibration the plain measurements were read with.
    cal: Option<Calibration>,
}

fn curve(freqs: &[f64], db: &[f64]) -> MeasuredCurve {
    let mut c = MeasuredCurve {
        freqs_hz: freqs.to_vec(),
        uncalibrated_db: db.to_vec(),
        points: Vec::new(),
        y_min: -30.0,
        y_max: 10.0,
        calibrated: false,
        f_lo: NEARFIELD_F1_HZ,
    };
    c.apply_calibration(None);
    c
}

/// Each speaker's calibrated curves, one per spot in `spots` order (the together
/// sweep is left out).
pub fn channel_curves(
    spots: &[&SpotMeasurement],
    labels: &[String],
    cal: Option<&Calibration>,
) -> Vec<ChannelMeasurements> {
    let freqs = grid();
    labels
        .iter()
        .filter(|l| *l != TOGETHER_LABEL)
        .filter_map(|label| {
            let positions: Vec<Vec<f64>> = spots
                .iter()
                .filter_map(|m| m.curves.iter().find(|c| &c.label == label))
                .filter(|c| c.curve.uncalibrated_db.len() == freqs.len())
                .map(|c| {
                    freqs
                        .iter()
                        .zip(&c.curve.uncalibrated_db)
                        .map(|(&f, &raw)| cal.map_or(raw, |k| k.apply_db(f, raw)))
                        .collect()
                })
                .collect();
            (positions.len() == spots.len() && !positions.is_empty()).then(|| ChannelMeasurements {
                name: label.clone(),
                weights: vec![1.0; positions.len()],
                positions,
            })
        })
        .collect()
}

/// Each of `measured`'s speakers' combined impulse responses, one per spot in `spots`
/// order (what Refine predicts the corrected measurement from), or `None` if a spot
/// has none for one of them.
#[must_use]
pub fn channel_irs(
    spots: &[&SpotMeasurement],
    measured: &[ChannelMeasurements],
) -> Option<Vec<Vec<Ir>>> {
    measured
        .iter()
        .map(|m| {
            spots
                .iter()
                .map(|s| {
                    s.curves
                        .iter()
                        .find(|c| c.label == m.name)
                        .and_then(|c| c.ir.as_deref().cloned())
                })
                .collect()
        })
        .collect()
}

/// Review's default settings (nearfield target and rules from the sweep's lower
/// edge), realized for the PipeWire output. `plain_irs` as [`channel_irs`] gives them.
#[must_use]
pub fn default_input(measured: Vec<ChannelMeasurements>, plain_irs: Vec<Vec<Ir>>) -> RefineInput {
    let constraints = flatfield_export::builtin_profiles()
        .into_iter()
        .find(|p| p.id == "pipewire")
        .map(|p| p.constraints)
        .expect("built-in PipeWire profile");
    let mode = if measured.len() > 1 {
        ChannelMode::LinkedHf { link_hz: LINK_HZ }
    } else {
        ChannelMode::PerChannel
    };
    RefineInput {
        freqs: grid(),
        measured,
        plain_irs,
        // As Measure reads every curve (`MeasuredCurve::from_ir`).
        fdw: FdwParams::nearfield(),
        target: Target::nearfield(),
        rules: Rules {
            low_limit_hz: NEARFIELD_F1_HZ,
            ..Rules::nearfield()
        },
        constraints,
        mode,
    }
}

fn fingerprint(spots: &[Option<SpotMeasurement>], cal: Option<&Calibration>) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut mix = |v: u64| h = (h ^ v).wrapping_mul(0x0100_0000_01b3);
    for (i, m) in spots.iter().enumerate() {
        if let Some(m) = m {
            mix(i as u64 + 1);
            for c in &m.curves {
                for v in c.curve.uncalibrated_db.iter().step_by(37) {
                    mix(v.to_bits());
                }
            }
        }
    }
    mix(cal.map_or(0, |c| c.correction_db(1_000.0).to_bits()));
    h
}

/// Every channel's sweep filter for `corr`, in `channels` order.
pub fn sweep_filters(corr: &Correction, channels: &[SpotChannel]) -> Vec<SweepFilter> {
    channels
        .iter()
        .enumerate()
        .map(|(i, ch)| {
            let ci = corr
                .channels
                .iter()
                .position(|c| c.name == ch.label)
                .unwrap_or(i.min(corr.channels.len().saturating_sub(1)));
            SweepFilter {
                filters: corr.filters_for(ci),
                gain_db: corr.preamp_db + corr.channels[ci].gain_db,
            }
        })
        .collect()
}

impl RefineState {
    /// A Refine with no source yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Hand Refine the exact correction Review solved, with the inputs it was solved
    /// from. Without this, Refine solves Review's defaults itself.
    /// `cal` is the mic calibration `input.measured` was read with.
    pub fn set_source(
        &mut self,
        input: RefineInput,
        correction: Correction,
        cal: Option<Calibration>,
    ) {
        self.reset();
        self.cal = cal;
        self.input = Some(Arc::new(input));
        self.checked = Some(correction);
        self.key = None;
    }

    fn reset(&mut self) {
        let keep_stop = self.run.take();
        if let Some(r) = keep_stop {
            r.stop.stop();
        }
        *self = Self::default();
    }

    /// A refine sweep is playing (or about to).
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.run.is_some()
    }

    /// The correction is being worked out or a pass is being analysed.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        self.solving.is_some() || self.analysing.is_some()
    }

    pub fn stop(&self) {
        if let Some(r) = &self.run {
            r.stop.stop();
        }
    }

    /// The person chose Skip.
    #[must_use]
    pub fn skipped(&self) -> bool {
        self.skipped
    }

    /// Passes finished.
    #[must_use]
    pub fn passes(&self) -> usize {
        if self.last.is_some() {
            self.pass
        } else {
            self.pass.saturating_sub(1)
        }
    }

    /// The last pass's result.
    #[must_use]
    pub fn last_pass(&self) -> Option<&PassResult> {
        self.last.as_ref()
    }

    /// The refined correction, once a pass ran (Export writes this).
    #[must_use]
    pub fn refined_correction(&self) -> Option<&Correction> {
        self.refined.as_ref()
    }

    /// What Export should write: the refined correction when Refine ran, otherwise the
    /// unrefined one (`None` before any correction exists).
    #[must_use]
    pub fn correction_for_export(&self) -> Option<&Correction> {
        self.refined.as_ref().or(self.checked.as_ref())
    }

    /// The correction the current pass plays through.
    #[must_use]
    pub fn checked_correction(&self) -> Option<&Correction> {
        self.checked.as_ref()
    }

    /// Spots measured with the correction in this pass.
    #[must_use]
    pub fn spots_done(&self) -> usize {
        self.got.iter().flatten().count()
    }

    /// Spots this pass plays at.
    #[must_use]
    pub fn spots_planned(&self) -> usize {
        self.pass_spots.len()
    }

    /// Live status of the spot being played.
    #[must_use]
    pub fn status(&self) -> Option<&SpotStatus> {
        self.status.as_ref()
    }

    /// Keep the source in step with Measure: (re)build it when the measurements change.
    fn sync(&mut self, env: &RefineEnv<'_>, ctx: &egui::Context) {
        let key = fingerprint(env.spots, env.cal);
        let measured: Vec<usize> = (0..env.spots.len())
            .filter(|&i| env.spots[i].is_some())
            .collect();
        if self.is_running() || measured.is_empty() {
            return;
        }
        // A source handed over by Review is kept until the measurements change.
        if self.key.is_none() && self.input.is_some() {
            self.key = Some(key);
        }
        if self.key != Some(key) {
            self.reset();
            self.key = Some(key);
            let spots: Vec<&SpotMeasurement> = measured
                .iter()
                .filter_map(|&i| env.spots[i].as_ref())
                .collect();
            self.cal = env.cal.cloned();
            let mut chans = channel_curves(&spots, &env.labels, env.cal);
            let weights = measured_weights(env.spot_table, env.spots);
            for c in &mut chans {
                c.weights.clone_from(&weights);
            }
            if chans.is_empty() {
                return;
            }
            let Some(irs) = channel_irs(&spots, &chans) else {
                self.note = Some("Measure the spots again to check the correction.".into());
                return;
            };
            let input = Arc::new(default_input(chans, irs));
            let slot: Slot<(Arc<RefineInput>, Correction)> = Arc::new(Mutex::new(None));
            let tx = Arc::clone(&slot);
            let c = ctx.clone();
            std::thread::spawn(move || {
                let corr = input.solve();
                if let Ok(mut g) = tx.lock() {
                    *g = Some((input, corr));
                }
                c.request_repaint();
            });
            self.solving = Some(slot);
        }
        if self.pass_spots.is_empty() && self.checked.is_some() {
            self.pass = 1;
            self.got = vec![None; measured.len()];
            self.pass_spots = measured;
            self.at = 0;
        }
    }

    /// Drain events and results; returns a finished spot's error, if any.
    pub fn poll(&mut self, ctx: &egui::Context) -> Option<MeasureError> {
        if let Some(slot) = &self.solving
            && let Some((input, corr)) = slot.lock().ok().and_then(|mut g| g.take())
        {
            self.solving = None;
            self.input = Some(input);
            self.checked = Some(corr);
        }
        if let Some(slot) = &self.analysing
            && let Some(r) = slot.lock().ok().and_then(|mut g| g.take())
        {
            self.analysing = None;
            self.finish_pass(r);
        }
        if self.is_busy() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        let run = self.run.as_ref()?;
        if let Some(s) = &mut self.status {
            for e in run.events.try_iter() {
                s.apply(&e);
            }
        }
        let silent_stop = run.stop.is_stopped()
            && self
                .status
                .as_ref()
                .is_some_and(|s| s.countdown_s.is_some());
        let finished = if silent_stop {
            Some(Err(MeasureError::Stopped))
        } else {
            run.outcome.lock().ok().and_then(|mut g| g.take())
        };
        let Some(res) = finished else {
            ctx.request_repaint_after(Duration::from_millis(30));
            return None;
        };
        let at = run.at;
        self.run = None;
        match res {
            Ok(m) => {
                if let Some(s) = &mut self.status {
                    s.headline = format!("Spot {} checked", self.pass_spots[at] + 1);
                    s.targets.clone_from(&m.targets);
                }
                self.got[at] = Some(m);
                if self.got.iter().all(Option::is_some) {
                    self.analyse(ctx);
                }
                None
            }
            Err(e) => {
                if let Some(s) = &mut self.status {
                    s.headline = "Stopped".to_string();
                    s.countdown_s = None;
                }
                if !matches!(e, MeasureError::Stopped) {
                    self.status = None;
                }
                Some(e)
            }
        }
    }

    fn analyse(&mut self, ctx: &egui::Context) {
        let (Some(input), Some(corr)) = (self.input.clone(), self.checked.clone()) else {
            return;
        };
        let spots: Vec<&SpotMeasurement> = self.got.iter().flatten().collect();
        let labels: Vec<String> = input.measured.iter().map(|m| m.name.clone()).collect();
        let corrected: Vec<Vec<Vec<f64>>> = channel_curves(&spots, &labels, self.cal.as_ref())
            .into_iter()
            .map(|c| c.positions)
            .collect();
        if corrected.len() != input.measured.len() {
            self.note = Some("Some speakers were not measured with the correction.".into());
            return;
        }
        let pass = self.pass;
        let slot: Slot<PassResult> = Arc::new(Mutex::new(None));
        let tx = Arc::clone(&slot);
        let c = ctx.clone();
        std::thread::spawn(move || {
            let r = refine_pass(&input, &corr, &corrected, pass);
            if let Ok(mut g) = tx.lock() {
                *g = Some(r);
            }
            c.request_repaint();
        });
        self.analysing = Some(slot);
    }

    fn finish_pass(&mut self, mut r: PassResult) {
        let Some(input) = self.input.clone() else {
            return;
        };
        let measured_with = self.checked.clone().expect("a pass checks a correction");
        if self
            .best
            .as_ref()
            .is_none_or(|(e, _)| r.measured_error_db < *e)
        {
            self.best = Some((r.measured_error_db, measured_with));
        }
        self.note = None;
        if let Some((e, c)) = &self.best
            && *e < r.measured_error_db - 0.05
        {
            // The last change did not help once measured: keep the better one.
            r.correction = c.clone();
            r.changed = false;
            r.another_pass = false;
            self.note = Some(
                "The last adjustment did not help when measured, so Flatfield kept the \
                 earlier correction."
                    .into(),
            );
        }
        self.overlays = r
            .channels
            .iter()
            .map(|ch| Overlay {
                name: ch.name.clone(),
                before: curve(&input.freqs, &ch.before_db),
                predicted: curve(&input.freqs, &ch.predicted_db),
                measured: curve(&input.freqs, &ch.measured_db),
                result: result_line(ch),
                behaviour: behaviour_line(ch, r.changed),
            })
            .collect();
        self.refined = Some(r.correction.clone());
        self.last = Some(r);
    }

    /// Play another pass with the refined correction.
    fn another_pass(&mut self) {
        let Some(r) = &self.last else { return };
        if !r.another_pass {
            return;
        }
        self.checked = Some(r.correction.clone());
        self.pass += 1;
        self.got = vec![None; self.pass_spots.len()];
        self.at = 0;
        self.last = None;
        self.overlays.clear();
        self.status = None;
    }

    fn start_spot(&mut self, env: &RefineEnv<'_>, ctx: &egui::Context) -> Result<(), String> {
        if self.is_running() || self.is_busy() {
            return Ok(());
        }
        let Some(corr) = &self.checked else {
            return Ok(());
        };
        if self.at >= self.pass_spots.len() {
            return Ok(());
        }
        let (Some(output), Some(input)) = (env.output, env.input) else {
            return Err(
                "No speakers or microphone selected. Pick them on the Connect page.".into(),
            );
        };
        self.skipped = false;
        let stop = StopHandle::new();
        let mut base = MeasureRequest::new(output, input);
        base.level_dbfs = env.level_dbfs.min(DEFAULT_CEILING_DBFS);
        base.ceiling_dbfs = DEFAULT_CEILING_DBFS;
        base.preset = SweepPreset::Laptop;
        base.stop = stop.clone();
        let mut req = SpotRequest::new(base, env.channels.clone());
        req.start_delay_s = env.countdown_s;
        req.sweep_filters = Some(sweep_filters(corr, &env.channels));
        // The together sweep plays only when every channel's correction is the same.
        let labels: Vec<String> = if env.channels.len() > 1
            && req
                .sweep_filters
                .as_ref()
                .is_some_and(|f| f.iter().all(|x| x == &f[0]))
        {
            env.labels.clone()
        } else {
            env.channels.iter().map(|c| c.label.clone()).collect()
        };
        self.status = Some(SpotStatus::new(&labels, req.repeats, env.countdown_s));
        let outcome: Slot<Result<SpotMeasurement, MeasureError>> = Arc::new(Mutex::new(None));
        let tx_out = Arc::clone(&outcome);
        let backend = Arc::clone(env.backend);
        let c = ctx.clone();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            // Analysis applies the calibration to the raw curves itself.
            let res =
                measure_spot(&*backend, &req, &tx).map(|r| SpotMeasurement::from_result(&r, None));
            if let Ok(mut g) = tx_out.lock() {
                *g = Some(res);
            }
            c.request_repaint();
        });
        self.run = Some(Run {
            at: self.at,
            stop,
            events: rx,
            outcome,
        });
        ctx.request_repaint();
        Ok(())
    }

    /// The bottom bar's primary button while measuring: label, enabled, action. `None`
    /// once the pass is analysed (the app shows "Next: …").
    #[must_use]
    pub fn primary(&self) -> Option<(String, bool, RefineAction)> {
        if self.last.is_some() || self.skipped {
            return None;
        }
        if self.is_running() {
            return Some(("Measuring…".into(), false, RefineAction::MeasureSpot));
        }
        if self.is_busy() || self.checked.is_none() || self.pass_spots.is_empty() {
            return Some(("Measure spot".into(), false, RefineAction::MeasureSpot));
        }
        let spot = self.pass_spots[self.at];
        if self.got[self.at].is_none() {
            return Some((
                format!("Measure spot {}", spot + 1),
                true,
                RefineAction::MeasureSpot,
            ));
        }
        let n = self.pass_spots.len();
        (1..n)
            .map(|k| (self.at + k) % n)
            .find(|&i| self.got[i].is_none())
            .map(|i| ("Next spot".into(), true, RefineAction::GoSpot(i)))
    }

    /// Run a bottom-bar action; returns an error to show in plain words.
    pub fn act(
        &mut self,
        a: RefineAction,
        env: &RefineEnv<'_>,
        ctx: &egui::Context,
    ) -> Option<String> {
        match a {
            RefineAction::MeasureSpot => self.start_spot(env, ctx).err(),
            RefineAction::GoSpot(i) => {
                if !self.is_running() && i < self.pass_spots.len() {
                    self.at = i;
                    self.status = None;
                }
                None
            }
        }
    }

    /// Draw the screen. Returns an error to show, from a button pressed here.
    pub fn draw(
        &mut self,
        ui: &mut egui::Ui,
        tokens: &Tokens,
        compact: bool,
        env: &RefineEnv<'_>,
    ) -> Option<String> {
        let ctx = ui.ctx().clone();
        self.sync(env, &ctx);
        let pad = if compact { 12 } else { CARD_PADDING as i8 };
        let gutter = if compact { 8.0 } else { CARD_GUTTER };
        let mut err = None;

        if env.spots.iter().all(Option::is_none) {
            card_frame(tokens, pad).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_min_height(160.0);
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("Nothing measured yet. Measure a spot first.")
                            .color(tokens.text_muted),
                    );
                });
            });
            return None;
        }

        // Where the mic goes, and Skip.
        let mut go = None;
        let mut skip = false;
        let mut unskip = false;
        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let width = if compact { 260.0 } else { 300.0 };
                let n = env.spots.len().min(env.spot_table.len());
                let cur = self.pass_spots.get(self.at).copied().unwrap_or(0);
                let done: Vec<bool> = (0..n)
                    .map(|i| {
                        self.pass_spots
                            .iter()
                            .position(|&s| s == i)
                            .is_some_and(|k| self.got[k].is_some())
                    })
                    .collect();
                if let Some(i) = spot_diagram::draw(
                    ui,
                    tokens,
                    width,
                    &env.spot_table[..n],
                    &spot_diagram::Marks {
                        current: cur,
                        done: &done,
                        clickable: !self.is_running(),
                    },
                ) && let Some(k) = self.pass_spots.iter().position(|&s| s == i)
                {
                    go = Some(k);
                }
                ui.add_space(SPACE_MD);
                ui.vertical(|ui| {
                    let mut words = spot_label(env.spot_table, env.spot_labels, cur);
                    if let Some(f) = words.get_mut(0..1) {
                        f.make_ascii_uppercase();
                    }
                    let heading = if self.pass_spots.is_empty() {
                        "Working out the correction to check…".to_string()
                    } else {
                        format!("Spot {} — {words}", cur + 1)
                    };
                    ui.label(
                        RichText::new(heading)
                            .text_style(heading_style())
                            .color(tokens.text),
                    );
                    ui.add_space(SPACE_XS);
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Put the mic back where it was for this spot. Keep still and \
                                 quiet until the spot is done.",
                            )
                            .color(tokens.text_muted),
                        )
                        .wrap(),
                    );
                    ui.add_space(SPACE_XS);
                    let progress = if self.pass_spots.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "Pass {} of up to {MAX_PASSES} · {} of {} spots checked",
                            self.pass.max(1),
                            self.spots_done(),
                            self.pass_spots.len()
                        )
                    };
                    ui.label(
                        RichText::new(progress)
                            .text_style(TextStyle::Small)
                            .color(tokens.text_muted),
                    );
                    ui.add_space(SPACE_SM);
                    if self.skipped {
                        ui.label(RichText::new(SKIPPED).color(tokens.text));
                        if ui.button("Check it after all").clicked() {
                            unskip = true;
                        }
                    } else if self.last.is_none() {
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(!self.is_running(), egui::Button::new("Skip"))
                                .clicked()
                            {
                                skip = true;
                            }
                            ui.label(
                                RichText::new(SKIP_WARNING)
                                    .text_style(TextStyle::Small)
                                    .color(tokens.text_muted),
                            );
                        });
                    }
                });
            });
        });
        if let Some(k) = go
            && let Some(e) = self.act(RefineAction::GoSpot(k), env, &ctx)
        {
            err = Some(e);
        }
        if skip {
            self.skipped = true;
            self.status = None;
        }
        if unskip {
            self.skipped = false;
        }
        ui.add_space(gutter);

        if self.last.is_some() {
            if self.draw_results(ui, tokens, compact, pad) {
                self.another_pass();
            }
        } else if !self.skipped {
            let fallback;
            let status = match &self.status {
                Some(s) => s,
                None => {
                    let mut s = SpotStatus::new(&env.labels, 3, env.countdown_s);
                    s.countdown_s = None;
                    s.headline = if self.analysing.is_some() {
                        "Comparing with the prediction…".to_string()
                    } else if self.pass_spots.is_empty() {
                        "Working out the correction…".to_string()
                    } else {
                        let spot = self.pass_spots[self.at] + 1;
                        match &self.got[self.at] {
                            Some(m) => {
                                s.targets.clone_from(&m.targets);
                                s.overall = 1.0;
                                format!("Spot {spot} checked")
                            }
                            None => format!("Ready to check spot {spot}"),
                        }
                    };
                    fallback = s;
                    &fallback
                }
            };
            card_frame(tokens, pad).show(ui, |ui| {
                ui.set_width(ui.available_width());
                draw_spot_status(ui, tokens, status, self.is_running());
            });
        }
        err
    }

    /// The pass's result; returns true when "Run another pass" was pressed.
    fn draw_results(&self, ui: &mut egui::Ui, tokens: &Tokens, compact: bool, pad: i8) -> bool {
        let Some(r) = &self.last else { return false };
        let mut again = false;
        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let headline = if r.changed {
                format!(
                    "Pass {} done — the correction was fine-tuned (up to {:.1} dB).",
                    self.pass, r.max_change_db
                )
            } else {
                format!("Pass {} done — the correction needs no change.", self.pass)
            };
            ui.label(
                RichText::new(headline)
                    .text_style(heading_style())
                    .color(tokens.text),
            );
            if let Some(n) = &self.note {
                ui.label(RichText::new(n).color(tokens.text_muted));
            }
            if r.another_pass {
                ui.add_space(SPACE_XS);
                ui.horizontal(|ui| {
                    if ui.button("Run another pass").clicked() {
                        again = true;
                    }
                    ui.label(
                        RichText::new(
                            "Plays every spot again with the fine-tuned correction to check it.",
                        )
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                    );
                });
            }
        });
        for o in &self.overlays {
            ui.add_space(if compact { 8.0 } else { CARD_GUTTER });
            card_frame(tokens, pad).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(&o.result).strong().color(tokens.text));
                ui.label(RichText::new(&o.behaviour).color(tokens.text_muted));
                ui.add_space(SPACE_XS);
                let series = [
                    Series {
                        name: "Before correction",
                        curve: &o.before,
                        color: tokens.data_measured,
                    },
                    Series {
                        name: "Predicted",
                        curve: &o.predicted,
                        color: tokens.data_predicted,
                    },
                    Series {
                        name: "Measured with correction",
                        curve: &o.measured,
                        color: tokens.data_verified,
                    },
                ];
                ui.horizontal(|ui| {
                    for s in &series {
                        let (sw, _) =
                            ui.allocate_exact_size(vec2(18.0, 10.0), egui::Sense::hover());
                        ui.painter().line_segment(
                            [sw.left_center(), sw.right_center()],
                            Stroke::new(2.0, s.color),
                        );
                        ui.label(
                            RichText::new(s.name)
                                .text_style(TextStyle::Small)
                                .color(tokens.text),
                        );
                        ui.add_space(SPACE_SM);
                    }
                });
                ui.push_id(&o.name, |ui| {
                    draw_response_plot_multi(
                        ui,
                        tokens,
                        &series,
                        if compact { 200.0 } else { 260.0 },
                    );
                });
            });
        }
        again
    }

    /// The bottom-bar status line on Refine.
    #[must_use]
    pub fn status_line(&self) -> String {
        if self.skipped {
            return SKIPPED.to_string();
        }
        match &self.last {
            Some(r) if r.changed => "Fine-tuned correction ready for Export.".to_string(),
            Some(_) => "Checked: the correction works as predicted.".to_string(),
            None => String::new(),
        }
    }
}
