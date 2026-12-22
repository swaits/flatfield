//! The Measure loop (SPEC §4 step 5): at each spot, rounds of Left, Right and Both
//! sweeps until every band is steady, building the correction as it goes.
//!
//! Round 1 plays the plain sweep. After each round the correction is solved again from
//! everything measured so far (Review's own solve), and from round 2 every sweep plays
//! through it: each speaker through its own correction, Both through the part every
//! speaker shares (one stimulus plays on every output, so Both cannot carry two
//! different corrections). Each capture has the exact correction it played divided out
//! ([`flatfield_dsp::refine::remove`]), which gives a plain sample of the speaker as it
//! behaves under the correction; the spot's estimate is the per-frequency median of all
//! of them ([`flatfield_dsp::repeats::combine`]). The spot ends when every 1/3-octave
//! band in the correction range is steady ([`flatfield_dsp::stopping`]) and no band can
//! come meaningfully closer to the house curve.
//!
//! Each speaker has a model of how it plays under a correction
//! ([`flatfield_dsp::loop_model`], owner 2026-12-07: "the alternation between PREDICTED
//! and CORRECTED+MEASURED"): after every round through a correction the measurement is
//! compared with what the model predicted, and the model takes the difference in: a
//! residual per band, and how much of a gain change the band really delivers (a speaker
//! that compresses delivers less than asked). The model then plans the gain each band
//! should play next, safeguarded against bouncing, and the next solve is given the
//! estimate reshaped so that its correction is that gain ([`MeasuredCurve::adjust`];
//! the adjustment stays with the curve and is saved with the session). A band the model
//! cannot predict leaves it and is stepped from its last measurement alone
//! ([`LoopView::fallback`]). The stop is band by band (owner: the minimum number of
//! sweeps): a band is done within tolerance of the curve, and blocked at its lift
//! limit, where a raise in its gain came through at less than half (its gain is held
//! at what came through), or when two rounds brought it no closer
//! ([`LoopView::blocked`], which lists only bands off by more than the
//! repeatability floor); the round in which every chased band is done or blocked
//! is the last, with no extra round to confirm it. Each solve from the second
//! starts from the last round's correction, kept unless the new fit beats it by
//! more than that floor ([`flatfield_dsp::optimize::solve_from`],
//! [`flatfield_dsp::repeats::floor_db`]). The spot's last solve starts from nothing,
//! exactly as Review solves it, so Measure ends on the chart and the correction Review
//! shows and exports. Each round's measured distance from the curve is
//! [`Chart::measured`].
//!
//! The loop also finds how far each band may be boosted ([`flatfield_dsp::push`]): every
//! solve may boost each band up to its next try, the next round plays it, and the band
//! keeps the boost only if the response rose by most of it (over the rest of the sweep)
//! and the harder drive did not make it distort. Each sweep through a correction plays
//! at the louder test level (louder by the preamp's cut),
//! but no band ever louder than the session's safe ceiling ([`crate::safe_level`]): the
//! first spot starts with a stepped probe that sets it. The ceiling holds down how loud
//! a sweep plays, never how far a band is boosted over the rest: with no room above the
//! measuring level the same boosts are tested with the whole sweep quieter (owner
//! 2026-12-07: a Level step that ended 1 dB under the output ceiling had capped every
//! lift at +1 dB). A level the probe played clean is a boost proven clean, so those
//! are each band's starting point.
//!
//! Every reading the loop works from is the one Review corrects from
//! ([`crate::spots::setup_curve`]): for a laptop the room-free reading (owner 2026-12-05),
//! so a desk or head reflection that moves from spot to spot never steers the solve,
//! the boost limits or the stop rule. Each speaker's error is Review's own number, from
//! the same solve on the same spots ([`Chart::errors`]), and Measure draws Review's own
//! chart from that solve ([`LoopView::solve`], drawn by [`crate::chart::speaker_cards`]).

use crate::plot::{MeasuredCurve, NEARFIELD_F1_HZ, PlotPoint};
use crate::review::{
    Decisions, build_channel_measurements, build_solver_channel_measurements,
    compute_solve_with_solver_until, lower_thread_priority, room_free_from_hz, swept_from_hz,
};
use crate::safe_level::{self, Ceiling, LevelReading};
use crate::spots::{Dot, SpeakerCurve, SpotMeasurement, TargetDots, setup_curve, speaker_name};
use crate::theme::Tokens;
use egui::{Color32, Rect, RichText, Sense, vec2};
use flatfield_audio::measure::{analyze_batch, batch_tail_samples, play_takes};
use flatfield_audio::spot::{
    FIRST_TAIL_LATENCY_S, MAX_DROPOUT_RETAKES, Phase, SpotChannel, SpotEvent, SpotRequest,
    TOGETHER_LABEL, is_dropout, measure_spot,
};
use flatfield_audio::{
    AudioError, Backend, CaptureProgress, MeasureError, MeasureRequest, MeasureResult,
    PlayRecordRequest, SweepFilter, SweepPreset, dbfs_to_linear,
};
use flatfield_cal::Calibration;
use flatfield_dsp::biquad::Cascade;
use flatfield_dsp::correction::Correction;
use flatfield_dsp::deconv::Ir;
use flatfield_dsp::loop_model::{Model, State};
use flatfield_dsp::optimize::{REPEAT_FLOOR_DB, Realized};
use flatfield_dsp::push::{self, Limits as BandLimits};
use flatfield_dsp::refine::remove;
use flatfield_dsp::repeats::{
    CombineConfig, PlayedTake, TakeReport, Verdict, band_repeat_db, combine_played, floor_db,
    played_level_db,
};
use flatfield_dsp::stopping::{self, Next, STEADY_DB};
use flatfield_dsp::sweep::{Sweep, SweepParams};
use flatfield_dsp::timing::{self, RefParams, StimulusPlan, TimingConfig, TimingError};
use flatfield_session::{
    CaptureEntry, PlayedCorrection, PlayedFilter, SessionCapture, StimulusParams,
};
use std::cell::OnceCell;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};

mod rounds;
mod run;
mod words;

pub use rounds::*;
pub use run::*;
pub use words::*;

/// Measured through the correction and predicted differ by more than this in a band:
/// the speaker does not behave linearly there, dB.
pub const MISMATCH_DB: f64 = 1.5;

/// Called with (target label, played outputs, round, take, correction played).
pub type RecordTake =
    dyn Fn(&str, &[usize], usize, &MeasureResult, Option<PlayedCorrection>) + Send + Sync;
/// Called with (target label, one verdict per round).
pub type RecordVerdicts = dyn Fn(&str, &[TakeReport]) + Send + Sync;

/// Everything one spot's loop needs; it runs on its own thread.
pub struct LoopRequest {
    /// Devices, level and Stop; channel fields are set per sweep.
    pub base: MeasureRequest,
    pub channels: Vec<SpotChannel>,
    pub countdown_s: f64,
    /// The spot being measured (0-based) and every spot's measurement so far.
    pub spot: usize,
    pub spots: Vec<Option<SpotMeasurement>>,
    pub weights: Vec<f64>,
    pub decisions: Decisions,
    pub cal: Option<Calibration>,
    pub record: Option<(Arc<RecordTake>, Arc<RecordVerdicts>)>,
    /// What the Level step read at the listening spot (`None`: no reading, the Level
    /// step's loudest allowed band is assumed).
    pub reading: Option<LevelReading>,
    /// Each speaker's safe ceiling, once probed (`None`: this spot probes first).
    pub ceiling: Option<Vec<Ceiling>>,
    /// The setup is measured room-free (a laptop): every reading is
    /// [`setup_curve`]'s room-free one, as Review's.
    pub room_free: bool,
    /// Each speaker's close-mic bass curve so far (a laptop), joined below as Review
    /// joins it.
    pub close_mic: Vec<SpeakerCurve>,
}

impl LoopRequest {
    /// An ungated nearfield sweep keeps the short window used by the raw capture.
    /// Only a room sweep uses the longer window, independently of time gating.
    fn ungated_nearfield(&self) -> bool {
        !self.room_free && self.base.preset == SweepPreset::Laptop
    }
}

/// What the loop is doing right now.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Work {
    #[default]
    Idle,
    /// Sweeps are playing (details in the live sweep status).
    Sweeping,
    /// Captures are being divided by the correction and combined.
    Combining { rounds: usize },
    /// The correction is being solved again.
    Solving { speakers: usize, spots: usize },
}

/// One speaker's chart.
#[derive(Clone, Debug, Default)]
pub struct Chart {
    pub label: String,
    /// The latest round's sample of the speaker (correction divided out).
    pub latest: Option<MeasuredCurve>,
    /// The spot's estimate so far (median of every round).
    pub steady: Option<MeasuredCurve>,
    /// Target at this spot (the curve as defined, at the spot's level) over the axis.
    pub target: Vec<PlotPoint>,
    /// The solve's low end, "Correct up to" and miss numbers, once a solve exists.
    pub limits: Option<Limits>,
    /// The estimate played through a correction, read as a measurement is: after a
    /// round, the correction it played (beside `through`); after a solve, the one the
    /// next round plays.
    pub predicted: Option<MeasuredCurve>,
    /// The latest round as measured through the correction (from round 2), until the
    /// next solve changes the correction.
    pub through: Option<MeasuredCurve>,
    /// Off the house curve, dB: Review's own number ([`review_miss`]) from the same
    /// solve of the same spots, first the spots without correction, then with each
    /// solve's correction (one per round; the last is the correction Review shows).
    pub errors: Vec<f64>,
    /// Off the house curve as measured through the correction, dB: one per round
    /// played through a correction (round 2 first), the capture itself against the
    /// target ([`off_curve`]), nothing predicted.
    pub measured: Vec<f64>,
}

/// What a solve says about one speaker's chart.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    /// Below this the correction may not lift, Hz.
    pub low_hz: f64,
    /// Above this broad changes only, Hz.
    pub upper_hz: f64,
    /// RMS miss from the target over the corrected range, before and after, dB.
    pub miss: (f64, f64),
}

/// A snapshot the screen draws; the loop thread replaces it as it goes.
#[derive(Clone, Debug, Default)]
pub struct LoopView {
    /// Rounds finished at this spot.
    pub rounds: usize,
    pub work: Work,
    pub charts: Vec<Chart>,
    /// 1/3-octave band centres the stop rule checks, Hz.
    pub bands: Vec<f64>,
    /// Per band: steady for every speaker.
    pub steady: Vec<bool>,
    /// The correction the next (or current) round plays through.
    pub correction: Option<Correction>,
    /// Filters in that correction (all speakers).
    pub filters: usize,
    /// One dot per round and speaker.
    pub dots: Vec<TargetDots>,
    /// Plain-words notes: bands that did not behave as predicted, why the spot stopped.
    pub notes: Vec<String>,
    /// Each speaker's boost limits as measured so far (Review solves with them).
    pub proven: Vec<(String, BandLimits)>,
    /// Bands still being pushed toward the curve (0 when none can come closer).
    pub pushing: usize,
    /// Each speaker's safe ceiling (set by the probe, or passed in).
    pub ceiling: Vec<Ceiling>,
    /// The latest solve of every spot so far with this one's estimate: Measure draws
    /// Review's chart from it (the last one is the solve Review shows).
    pub solve: Option<Arc<crate::review::SolvedReview>>,
    /// Bands (speaker label, centre Hz) the model could not predict: their gain is
    /// stepped from the last measurement alone.
    pub fallback: Vec<(String, f64)>,
    /// How closely two sweeps of the same thing agreed at this spot, dB (the largest
    /// of the speakers'); `None` before a round through a correction.
    pub repeat_db: Option<f64>,
    /// The repeatability floor the loop's solves start from the last correction
    /// with, dB ([`flatfield_dsp::repeats::floor_db`] of this spot's rounds so
    /// far; [`REPEAT_FLOOR_DB`] until two rounds of a speaker can be compared).
    pub floor_db: Option<f64>,
    /// Bands (speaker label, centre Hz, why) that end off the curve by more than
    /// the repeatability floor with nothing another round could do: at the lift
    /// limit, beyond even the ideal solve, or no closer than two rounds before.
    pub blocked: Vec<(String, f64, State)>,
    /// Each speaker's model as the last round left it (from its first round through
    /// a correction).
    pub models: Vec<(String, Model)>,
}

impl LoopView {
    /// "14 of 18 bands settled".
    #[must_use]
    pub fn steady_line(&self) -> String {
        if self.bands.is_empty() {
            return String::new();
        }
        format!(
            "{} of {} bands settled",
            self.steady.iter().filter(|s| **s).count(),
            self.bands.len()
        )
    }
}

/// Every channel's sweep filter for `corr`, in `channels` order.
#[must_use]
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

/// The Both sweep's filter: what every speaker shares (preamp, shared filters, mean trim).
#[must_use]
pub fn together_filter(corr: &Correction) -> SweepFilter {
    let n = corr.channels.len().max(1) as f64;
    SweepFilter {
        filters: corr.shared.clone(),
        gain_db: corr.preamp_db + corr.channels.iter().map(|c| c.gain_db).sum::<f64>() / n,
    }
}

/// The scale playback applies so a filtered sweep never peaks above the plain one
/// (as `flatfield_audio` does): 1, or less when the correction boosts.
#[must_use]
pub fn clip_scale(base: &MeasureRequest, f: &SweepFilter) -> f64 {
    let fs = f64::from(base.sample_rate);
    let amp = 10f64.powf(base.level_dbfs.min(base.ceiling_dbfs) / 20.0);
    // Playback is linear, so the sweep at amplitude 1 answers for every level.
    let peak = unit_peak(base.preset.params(fs, 1.0), base.tail_s, f);
    if peak > 1.0 && amp > 0.0 {
        1.0 / peak * (1.0 - 1e-9)
    } else {
        1.0
    }
}

/// Peaks [`unit_peak`] keeps: a round and a probe step ask about a handful of filters.
const KEPT_PEAKS: usize = 32;

/// The peak of the sweep `p` and its decay gap of `tail_s` (as `StimulusPlan` lays them
/// out) through `f`. The loop asks about the same filter several times over, so the last
/// answers are kept.
fn unit_peak(p: SweepParams, tail_s: f64, f: &SweepFilter) -> f64 {
    type Kept = (SweepParams, f64, SweepFilter, f64);
    static KEPT: Mutex<Vec<Kept>> = Mutex::new(Vec::new());
    let lock = || {
        KEPT.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    let same = |k: &&Kept| {
        k.0 == p && k.1 == tail_s && k.2.gain_db == f.gain_db && k.2.filters == f.filters
    };
    if let Some(k) = lock().iter().find(same) {
        return k.3;
    }
    let mut seg = Sweep::signal_of(p);
    seg.resize(seg.len() + (tail_s * p.fs).round() as usize, 0.0);
    f.apply(p.fs, &mut seg);
    let peak = seg.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    let mut kept = lock();
    if kept.len() >= KEPT_PEAKS {
        kept.remove(0);
    }
    kept.push((p, tail_s, f.clone(), peak));
    peak
}

/// Build the 24-bit quantized capture entry for one take, matching `app.rs`'s autosave
/// so live and reopened analyses read the exact same samples.
fn session_capture_of(
    spot_idx: usize,
    label: &str,
    played_ch: &[usize],
    take: usize,
    base: &MeasureRequest,
    res: &MeasureResult,
    through: Option<PlayedCorrection>,
) -> SessionCapture {
    let fs = f64::from(res.output_sample_rate);
    let eff = res.effective_level_dbfs;
    let amp = dbfs_to_linear(eff);
    let sweep = base.preset.params(fs, amp);
    let mut ref_p = RefParams::default_at(fs);
    ref_p.amplitude = amp;
    let stim = StimulusParams::standard(sweep, ref_p, base.tail_s, eff, base.ceiling_dbfs);
    let mut entry = CaptureEntry::sweep(
        spot_idx,
        label,
        played_ch.to_vec(),
        take,
        res.input_sample_rate,
        stim,
    );
    entry.played_through = through;
    entry.output_sample_rate_hz = res.output_sample_rate;
    entry.playback_start_sample = res.capture.playback_start;
    SessionCapture::from_f64_samples(entry, &res.capture.samples)
}

/// Rebuild `measurement` from the 24-bit quantized `captures` via
/// [`SpotMeasurement::from_captures`] and [`SpotMeasurement::for_setup`], preserving
/// each speaker's loop `adjust_db` and optionally updating `plain_curves` and `charts`.
fn rebuild_like_reopen(
    req: &LoopRequest,
    captures: &[SessionCapture],
    measurement: &mut SpotMeasurement,
    mut plain_and_charts: Option<(&mut Vec<SpeakerCurve>, &mut Vec<Chart>)>,
) {
    let cal = req.cal.as_ref();
    let Some(mut rebuilt) = SpotMeasurement::from_captures(req.spot + 1, captures, cal) else {
        return;
    };
    if !req.ungated_nearfield() {
        rebuilt = rebuilt.for_setup(req.room_free, &req.close_mic, cal);
    }
    if let Some((plain, _)) = &mut plain_and_charts {
        plain.clone_from(&rebuilt.curves);
    }
    for sc in &mut rebuilt.curves {
        if let Some(prev) = measurement.curves.iter().find(|c| c.label == sc.label)
            && !prev.curve.adjust_db.is_empty()
        {
            sc.curve.adjust(&prev.curve.adjust_db);
        }
        if let Some((_, charts)) = &mut plain_and_charts
            && let Some(chart) = charts.iter_mut().find(|c| c.label == sc.label)
        {
            chart.steady = Some(sc.curve.clone());
        }
    }
    *measurement = rebuilt;
}

/// What a capture played through, as stored in the session (gain includes the
/// clip-safety scale, since a reopened capture is analysed against the plain sweep).
#[must_use]
pub fn played(base: &MeasureRequest, f: &SweepFilter) -> PlayedCorrection {
    PlayedCorrection {
        filters: f.filters.iter().map(|s| PlayedFilter::from(*s)).collect(),
        gain_db: f.gain_db + 20.0 * clip_scale(base, f).log10(),
    }
}

/// Check every shared playable band down to the sub bass for Stereo.
/// Laptop keeps its 50 Hz stopping threshold.
fn bands_in_range(solved: &crate::review::SolvedReview, preset: SweepPreset) -> Vec<f64> {
    if solved.regions.is_empty() {
        return Vec::new();
    }
    let bands = if preset == SweepPreset::Room {
        push::centres()
    } else {
        stopping::band_centres(50.0, 20_000.0)
    };
    bands
        .into_iter()
        .filter(|&c| {
            let i = solved.freqs.partition_point(|&f| f < c);
            solved
                .regions
                .iter()
                .all(|r| r.in_range.get(i).copied().unwrap_or(false))
        })
        .collect()
}

/// Per round and speaker: one raw sample, the level it played at (for the noise
/// comparison) and, from round 2, the capture through the correction it played.
pub(crate) struct Take {
    raw: Ir,
    level_db: f64,
    through: Option<(Ir, SweepFilter)>,
    /// This take's capture index in `session_captures`, clip-safety scale, own drift
    /// reading, and the clock drift `raw`/`through` were analysed at.
    capture_idx: usize,
    clip_scale: f64,
    drift_ppm: f64,
    used_ppm: f64,
    /// The curves of `raw` and of `through` (its gain taken out), uncalibrated, computed
    /// once: every round reads every earlier round's again.
    raw_curve: OnceCell<MeasuredCurve>,
    through_curve: OnceCell<MeasuredCurve>,
}

/// How a spot's loop reads one speaker's IR, uncalibrated: the setup's reading
/// ([`setup_curve`]).
type Read<'a> = dyn Fn(&Ir) -> MeasuredCurve + 'a;

impl Take {
    /// The setup's reading of the raw sample.
    fn raw_curve(&self, read: &Read, cal: Option<&Calibration>) -> MeasuredCurve {
        calibrated(self.raw_curve.get_or_init(|| read(&self.raw)), cal)
    }

    /// The capture through the correction, the correction's gain taken out: the
    /// speaker's own reading from it (the correction divided out, [`remove`]) through
    /// the correction's exact response; `None` for a plain sweep. Not the reading of
    /// the corrected capture itself: the reading's time window cuts the filters'
    /// ringing, so it differs from the plain reading through the filters by up to
    /// 0.5 dB on a noiseless linear laptop (300 Hz to 1.3 kHz), and the loop would
    /// compare its prediction with a different window's reading.
    fn through_curve(&self, read: &Read, cal: Option<&Calibration>) -> Option<MeasuredCurve> {
        let (ir, f) = self.through.as_ref()?;
        let curve = self
            .through_curve
            .get_or_init(|| through_filters(&read(&self.raw), f, ir.fs));
        Some(calibrated(curve, cal))
    }
}

fn calibrated(curve: &MeasuredCurve, cal: Option<&Calibration>) -> MeasuredCurve {
    let mut c = curve.clone();
    c.apply_calibration(cal);
    c
}

/// What one speaker's sweep of a round showed: the boost played per band with how much
/// harder than the plain sweep each band was driven (from round 2), and the distortion
/// measured per band.
type RoundTest = (Option<(Vec<f64>, Vec<f64>)>, Vec<f64>);

/// One sweep recorded, kept until its round is complete: (label, outputs, result,
/// correction played).
type Pending = (String, Vec<usize>, MeasureResult, Option<PlayedCorrection>);

/// Times one sweep is taken again when a noise hides its timing chirp (or its end),
/// before the spot ends.
pub const MAX_TIMING_RETAKES: usize = 2;

/// Plain words when a noise hid a sweep's timing chirp and it is taken again.
const TIMING_RETAKE: &str = "A noise covered a timing chirp, so that sweep is measured again.";
/// Plain words when a sweep clipped the mic and is repeated quieter.
pub const CLIP_RETAKE: &str =
    "That sweep was too loud for the microphone, so it is being repeated quieter";

/// A timing error a noise can cause: that sweep is spoiled, not the spot.
fn is_timing(e: &MeasureError) -> bool {
    matches!(
        e,
        MeasureError::Timing(TimingError::RefNotFound | TimingError::CaptureTooShort)
    )
}

struct Shared<'a> {
    view: &'a Mutex<LoopView>,
    ctx: &'a egui::Context,
}

impl Shared<'_> {
    fn update(&self, f: impl FnOnce(&mut LoopView)) {
        if let Ok(mut v) = self.view.lock() {
            f(&mut v);
        }
        self.ctx.request_repaint();
    }
}

/// Seconds one single-sweep stream takes (pre-roll, stimulus, capture tail), for the
/// time-left estimate.
pub(crate) fn sweep_seconds(base: &MeasureRequest) -> f64 {
    let fs = f64::from(base.sample_rate);
    let p = base.preset.params(fs, 1.0);
    let plan = StimulusPlan::new(
        1,
        0,
        0,
        &Sweep::new(p),
        &RefParams::default_at(fs),
        base.tail_s,
    );
    let mut r = base.clone();
    r.tail_latency_s = Some(FIRST_TAIL_LATENCY_S);
    let pre = PlayRecordRequest::new(Vec::new(), base.sample_rate).pre_roll_samples;
    (pre + plan.len + batch_tail_samples(&r)) as f64 / fs
}

/// Play one speaker's sweep once (through `filter`), passing the engine's events on
/// with `extra_s` added to the time left (the round's sweeps still to come).
#[allow(clippy::too_many_arguments)]
fn play_channel(
    backend: &dyn Backend,
    base: &MeasureRequest,
    ch: &SpotChannel,
    filter: Option<&SweepFilter>,
    delay_s: f64,
    beeps: bool,
    extra_s: f64,
    events: &Sender<SpotEvent>,
) -> Result<MeasureResult, MeasureError> {
    let mut sr = SpotRequest::new(base.clone(), vec![ch.clone()]);
    sr.repeats = 1;
    sr.max_retakes = 0;
    sr.together = false;
    sr.start_delay_s = delay_s;
    sr.countdown_beeps = beeps;
    sr.sweep_filters = filter.map(|f| vec![f.clone()]);
    let (tx, rx) = mpsc::channel::<SpotEvent>();
    let out = events.clone();
    let res = std::thread::scope(|sc| {
        sc.spawn(move || {
            for mut e in rx {
                e.total_remaining_s += extra_s;
                if let Phase::Plan { total_s, .. } = &mut e.phase {
                    *total_s += extra_s;
                }
                let _ = out.send(e);
            }
        });
        let r = measure_spot(backend, &sr, &tx);
        drop(tx);
        r
    })?;
    res.channels
        .into_iter()
        .next()
        .and_then(|t| t.takes.into_iter().next())
        .ok_or(MeasureError::Stopped)
}

/// Play one sweep (either all speakers together or a temporary probe push step) with
/// dropout retakes. Probe push steps never keep takes so they allow inspecting clipped
/// probe output to record the distortion/clip ceiling.
fn play_one(
    backend: &dyn Backend,
    r: &MeasureRequest,
    also: &[usize],
    target_label: &str,
    round: usize,
    refuse_clipping: bool,
    events: &Sender<SpotEvent>,
) -> Result<MeasureResult, MeasureError> {
    let fs = f64::from(r.sample_rate);
    let p = r.preset.params(fs, 1.0);
    let tail = batch_tail_samples(r);
    let mut dropouts = 0;
    let send = |phase: Phase, peak: Option<f64>, left_s: f64| {
        let _ = events.send(SpotEvent {
            target: target_label.into(),
            repeat: round,
            of: round,
            phase,
            input_peak_dbfs: peak,
            overall: 0.0,
            total_remaining_s: left_s,
        });
    };
    loop {
        let tx = events.clone();
        let rp = RefParams::default_at(fs);
        let plan = StimulusPlan::new(1, 0, 0, &Sweep::new(p), &rp, r.tail_s);
        let label = target_label.to_string();
        let progress = CaptureProgress(Arc::new(move |pos: usize, peak: f64| {
            let phase = if pos >= plan.sweep_pos && pos < plan.sweep_pos + p.len {
                let m = pos - plan.sweep_pos;
                Phase::Sweep {
                    freq_hz: p.freq_at(m as f64),
                    progress: m as f64 / p.len as f64,
                    elapsed_s: m as f64 / fs,
                    remaining_s: (p.len - m) as f64 / fs,
                }
            } else {
                Phase::TimingChirp
            };
            let _ = tx.send(SpotEvent {
                target: label.clone(),
                repeat: round,
                of: round,
                phase,
                input_peak_dbfs: Some(20.0 * peak.max(1e-12).log10()),
                overall: 0.0,
                total_remaining_s: (plan.len.saturating_sub(pos) + tail) as f64 / fs,
            });
        }));
        match play_takes(backend, r.clone(), also, 1, Some(progress)) {
            Ok(batch) => {
                send(Phase::Analyzing, None, 0.0);
                let res = analyze_batch(&batch, r)
                    .into_iter()
                    .next()
                    .unwrap_or(Err(MeasureError::Stopped))?;
                if refuse_clipping && res.clipping {
                    return Err(MeasureError::Clipped);
                }
                return Ok(res);
            }
            Err(MeasureError::Audio(AudioError::Backend(m)))
                if is_dropout(&m) && dropouts < MAX_DROPOUT_RETAKES =>
            {
                dropouts += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Play the sweep on every speaker at once (one stimulus on every output) through
/// `filter` (`None`: the plain sweep).
fn play_together(
    backend: &dyn Backend,
    req: &LoopRequest,
    base: &MeasureRequest,
    filter: Option<&SweepFilter>,
    round: usize,
    events: &Sender<SpotEvent>,
) -> Result<MeasureResult, MeasureError> {
    let mut r = base.clone();
    let primary = req.channels[0].index;
    r.output_channel = primary;
    r.ref_channel = primary;
    r.sweep_filter = filter.cloned();
    let also: Vec<usize> = req.channels[1..].iter().map(|c| c.index).collect();
    play_one(backend, &r, &also, TOGETHER_LABEL, round, true, events)
}

/// Run `take` again while it fails on a timing error (up to [`MAX_TIMING_RETAKES`] times)
/// or clips (when `allow_quieter`, dropping 10 dB each retry, bounded by `MIN_LEVEL_DBFS`).
fn with_spoiled_retakes(
    req: &LoopRequest,
    sh: &Shared<'_>,
    base: &mut MeasureRequest,
    allow_quieter: bool,
    mut take: impl FnMut(&MeasureRequest, usize) -> Result<MeasureResult, MeasureError>,
) -> Result<MeasureResult, MeasureError> {
    let mut attempt = 0;
    loop {
        match take(base, attempt) {
            Err(e)
                if is_timing(&e) && attempt < MAX_TIMING_RETAKES && !req.base.stop.is_stopped() =>
            {
                attempt += 1;
                sh.update(|v| v.notes.push(TIMING_RETAKE.to_string()));
            }
            Err(MeasureError::Clipped)
                if allow_quieter
                    && attempt < MAX_TIMING_RETAKES
                    && base.level_dbfs > crate::app::MIN_LEVEL_DBFS + 1e-6
                    && !req.base.stop.is_stopped() =>
            {
                attempt += 1;
                base.level_dbfs = (base.level_dbfs - 10.0).max(crate::app::MIN_LEVEL_DBFS);
                sh.update(|v| v.notes.push(CLIP_RETAKE.to_string()));
            }
            r => return r,
        }
    }
}

/// The repeatability floor of this spot's rounds so far, dB: per speaker, each kept
/// round's raw reading (its played correction already divided out in the impulse
/// response, [`remove`], so the played correction here is none) compared band by
/// band ([`band_repeat_db`], [`floor_db`]). Each reading is level-matched by its
/// mid-band mean first: rounds play at different levels (the louder level, the
/// safe ceiling), and a level difference is not measurement spread — the solve
/// anchors levels anyway. [`REPEAT_FLOOR_DB`] until a speaker has
/// two rounds to compare. `spots` is one entry per speaker of one curve per round,
/// every curve on `freqs`.
fn repeat_floor(freqs: &[f64], spots: &[Vec<Vec<f64>>]) -> f64 {
    if freqs.is_empty() {
        return REPEAT_FLOOR_DB;
    }
    let matched: Vec<Vec<Vec<f64>>> = spots.iter().map(|s| level_matched(freqs, s)).collect();
    let zeros = vec![0.0; freqs.len()];
    let takes: Vec<Vec<PlayedTake<'_>>> = matched
        .iter()
        .map(|s| {
            s.iter()
                .map(|m| PlayedTake {
                    measured_db: m,
                    played_db: &zeros,
                })
                .collect()
        })
        .collect();
    let half = 2f64.powf(1.0 / 12.0);
    let bands: Vec<(f64, f64)> = (-40..=30)
        .map(|k| 1000.0 * 2f64.powf(f64::from(k) / 6.0))
        .map(|c| (c / half, c * half))
        .collect();
    floor_db(&band_repeat_db(freqs, &takes, &bands))
        .filter(|f| f.is_finite() && *f >= 0.0)
        .unwrap_or(REPEAT_FLOOR_DB)
}

/// One speaker's `rounds` (curves on `freqs`; one of another length is left out), each
/// less its mean over 500 Hz to 2 kHz: rounds play at different levels (the louder
/// level, the safe ceiling), and a level difference is not measurement spread.
fn level_matched(freqs: &[f64], rounds: &[Vec<f64>]) -> Vec<Vec<f64>> {
    rounds
        .iter()
        .filter(|m| m.len() == freqs.len())
        .map(|m| {
            let mid: Vec<f64> = freqs
                .iter()
                .zip(m)
                .filter(|(f, v)| (500.0..=2_000.0).contains(*f) && v.is_finite())
                .map(|(_, v)| *v)
                .collect();
            let off = if mid.is_empty() {
                0.0
            } else {
                mid.iter().sum::<f64>() / mid.len() as f64
            };
            m.iter().map(|v| v - off).collect()
        })
        .collect()
}

/// How far one speaker's kept `rounds` (raw readings on `freqs`, as [`repeat_floor`]
/// takes them) differ in each 1/3-octave band around `centres`, level matched, dB
/// ([`band_repeat_db`]): the measured repeatability of that band. `NaN` for a band
/// before two rounds, or with no grid point.
fn band_repeat_of(freqs: &[f64], rounds: &[Vec<f64>], centres: &[f64]) -> Vec<f64> {
    let matched = level_matched(freqs, rounds);
    let zeros = vec![0.0; freqs.len()];
    let takes = vec![
        matched
            .iter()
            .map(|m| PlayedTake {
                measured_db: m,
                played_db: &zeros,
            })
            .collect::<Vec<_>>(),
    ];
    let edge = 2f64.powf(1.0 / 6.0);
    let bands: Vec<(f64, f64)> = centres.iter().map(|&c| (c / edge, c * edge)).collect();
    band_repeat_db(freqs, &takes, &bands)
        .into_iter()
        .map(|r| r.unwrap_or(f64::NAN))
        .collect()
}

/// Review's solve of every spot so far with this one measured as `m`: `pushing` (each
/// band may boost to its next try) while the loop goes on; without it, and without a
/// `previous` correction to start from, exactly as Review solves it.
fn solve_spot(
    req: &LoopRequest,
    sh: &Shared<'_>,
    proven: &[(String, BandLimits)],
    m: &SpotMeasurement,
    pushing: bool,
    previous: Option<Realized>,
    floor_db: f64,
) -> Result<crate::review::SolvedReview, MeasureError> {
    let mut spots = req.spots.clone();
    if let Some(s) = spots.get_mut(req.spot) {
        *s = Some(m.clone());
    }
    let channels = build_channel_measurements(&spots, &req.weights, req.cal.as_ref());
    let solver_channels = build_solver_channel_measurements(&spots, &req.weights, req.cal.as_ref());
    let n_spots = spots.iter().flatten().count();
    sh.update(|v| {
        v.work = Work::Solving {
            speakers: channels.len(),
            spots: n_spots,
        };
    });
    let mut decisions = req.decisions.clone();
    decisions.set_proven(proven, pushing);
    decisions.swept_from_hz = swept_from_hz(&spots);
    decisions.room_free_from_hz = room_free_from_hz(&spots);
    solve_stoppable(
        req,
        decisions,
        channels,
        solver_channels,
        previous,
        floor_db,
    )
}

/// Solve on a thread of its own, waiting with Stop checked every 10 ms: Stop is
/// answered at once, and the solver, which checks the same flag inside its
/// iterations, ends within milliseconds. From the second round the solve starts
/// from the last round's correction (`previous`, kept unless beaten by more than
/// `floor_db`; [`flatfield_dsp::optimize::solve_from`]).
fn solve_stoppable(
    req: &LoopRequest,
    decisions: Decisions,
    channels: Vec<flatfield_dsp::target::ChannelMeasurements>,
    solver_channels: Vec<flatfield_dsp::target::ChannelMeasurements>,
    previous: Option<Realized>,
    floor_db: f64,
) -> Result<crate::review::SolvedReview, MeasureError> {
    let (tx, rx) = mpsc::channel();
    let stop = req.base.stop.clone();
    std::thread::Builder::new()
        .name("loop-solve".into())
        .spawn(move || {
            lower_thread_priority();
            let solved = compute_solve_with_solver_until(
                &decisions,
                &channels,
                &solver_channels,
                previous.as_ref(),
                floor_db,
                &|| stop.is_stopped(),
            );
            let _ = tx.send(solved);
        })
        .map_err(|_| MeasureError::SolveFailed)?;
    loop {
        if req.base.stop.is_stopped() {
            return Err(MeasureError::Stopped);
        }
        match rx.recv_timeout(std::time::Duration::from_millis(10)) {
            Ok(s) => return s.ok_or(MeasureError::Stopped),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // The solve panicked: its sender went without a result.
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err(MeasureError::SolveFailed),
        }
    }
}

/// Every chart showing what `m` holds: a spot measured earlier, or in a saved session.
#[must_use]
pub fn view_of_measured(m: &SpotMeasurement) -> LoopView {
    LoopView {
        rounds: m.targets.iter().map(|t| t.dots.len()).max().unwrap_or(0),
        charts: m
            .curves
            .iter()
            .map(|c| Chart {
                label: c.label.clone(),
                steady: Some(c.curve.clone()),
                ..Chart::default()
            })
            .collect(),
        dots: m.targets.clone(),
        ..LoopView::default()
    }
}

fn valid_ceilings(caps: &[Ceiling], channels: &[SpotChannel], hz: &[f64]) -> bool {
    let n = hz.len();
    caps.len() == channels.len()
        && channels.iter().all(|ch| {
            let Some(c) = caps.iter().find(|c| c.label == ch.label) else {
                return false;
            };
            c.db.len() == n
                && c.held_by.len() == n
                && c.probe.bands.len() == n
                && c.db.iter().all(|v| v.is_finite())
                && c.probe.bands.iter().zip(hz).all(|(b, &f)| {
                    b.hz == f
                        && b.clean_db.is_finite()
                        && b.max_db.is_finite()
                        && b.bad_db.is_none_or(f64::is_finite)
                        && b.suspect_db.is_none_or(f64::is_finite)
                })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_incomplete_or_invalid_spot_limits() {
        let hz = push::centres();
        let ch = [SpotChannel {
            index: 0,
            label: "L".into(),
        }];
        let valid = |caps: &[Ceiling]| valid_ceilings(caps, &ch, &hz);
        let (db, held_by) = safe_level::pre_ceiling(None, &MeasureRequest::new("o", "i"));
        let mut caps = [Ceiling {
            label: "L".into(),
            db,
            held_by,
            probe: BandLimits::new(),
        }];
        assert!(valid(&caps));
        assert!(!valid(&[]));
        caps[0].db.pop();
        assert!(!valid(&caps));
        caps[0].db.push(f64::NAN);
        assert!(!valid(&caps));
        caps[0].db.fill(0.0);
        caps[0].probe.bands[0].bad_db = Some(f64::INFINITY);
        assert!(!valid(&caps));
    }

    /// The clip-safety scale as it was computed before the sweep was shared: the sweep
    /// built at its level, laid out by the stimulus plan, filtered.
    fn clip_scale_at_level(base: &MeasureRequest, f: &SweepFilter) -> f64 {
        let fs = f64::from(base.sample_rate);
        let amp = 10f64.powf(base.level_dbfs.min(base.ceiling_dbfs) / 20.0);
        let sweep = Sweep::new(base.preset.params(fs, amp));
        let mut rp = RefParams::default_at(fs);
        rp.amplitude = amp;
        let plan = StimulusPlan::new(1, 0, 0, &sweep, &rp, base.tail_s);
        let mut seg = vec![0.0; plan.end_ref_pos - plan.sweep_pos];
        seg[..sweep.signal.len()].copy_from_slice(&sweep.signal);
        f.apply(fs, &mut seg);
        let peak = seg.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        if peak > amp {
            amp / peak * (1.0 - 1e-9)
        } else {
            1.0
        }
    }

    #[test]
    fn clip_scale_is_the_same_at_every_level() {
        let boost = SweepFilter {
            filters: vec![flatfield_dsp::biquad::FilterSpec::Peaking {
                f0: 200.0,
                q: 1.0,
                gain_db: 6.0,
            }],
            gain_db: -2.0,
        };
        let cut = SweepFilter {
            gain_db: -9.0,
            ..boost.clone()
        };
        for level in [-6.0, -17.3, -38.2] {
            let mut base = MeasureRequest::new("o", "i");
            base.level_dbfs = level;
            for (f, scaled) in [(&boost, true), (&cut, false)] {
                // Twice: computing the answer, then reading the kept one.
                for _ in 0..2 {
                    let (old, new) = (clip_scale_at_level(&base, f), clip_scale(&base, f));
                    assert_eq!(old < 1.0, scaled, "{level}: {old}");
                    assert!((old - new).abs() < 1e-12, "{level}: {old} != {new}");
                }
            }
        }
    }
}
