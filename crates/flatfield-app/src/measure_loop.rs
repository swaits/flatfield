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
struct Take {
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
fn sweep_seconds(base: &MeasureRequest) -> f64 {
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

/// Measure one spot until it is steady. Runs on a worker thread; `view` is what the
/// screen draws, `events` the live sweep status. Save each finished sweep immediately,
/// including a partial last round. Only whole rounds enter the estimate.
///
/// # Errors
///
/// A measuring error, [`MeasureError::Stopped`] when Stop was pressed, or
/// [`MeasureError::SolveFailed`]. A sweep whose timing chirp a noise keeps hiding ends
/// the spot with the rounds already complete (an error only in round 1).
#[allow(clippy::too_many_lines)]
pub fn run_spot(
    backend: &dyn Backend,
    req: &LoopRequest,
    view: &Mutex<LoopView>,
    events: &Sender<SpotEvent>,
    ctx: &egui::Context,
) -> Result<SpotMeasurement, MeasureError> {
    let centres = push::centres();
    let base = &req.base;
    let level_dbfs = flatfield_audio::safety::playback_dbfs(base.level_dbfs, base.ceiling_dbfs);
    let valid = |c: &[Ceiling]| valid_ceilings(c, &req.channels, &centres);
    if !level_dbfs.is_finite() || !req.ceiling.as_deref().is_none_or(valid) {
        let msg = "Check the volume on the Level page again.";
        return Err(AudioError::NotDirect(msg.into()).into());
    }
    let sh = Shared { view, ctx };
    let cal = req.cal.as_ref();
    let stopped = || req.base.stop.is_stopped();
    let mut labels: Vec<String> = req.channels.iter().map(|c| c.label.clone()).collect();
    let both = req.channels.len() > 1;
    if both {
        labels.push(TOGETHER_LABEL.to_string());
    }
    // Each chart's reading, as Review reads it (room-free for a laptop).
    let readers: Vec<Box<Read>> = labels
        .iter()
        .map(|l| {
            let l = l.clone();
            Box::new(move |ir: &Ir| {
                if req.ungated_nearfield() {
                    MeasuredCurve::from_ir(ir, None)
                } else {
                    setup_curve(ir, &l, NEARFIELD_F1_HZ, req.room_free, &req.close_mic, None)
                }
            }) as Box<Read>
        })
        .collect();
    let read_cal = |li: usize, ir: &Ir| calibrated(&readers[li](ir), cal);
    let sweep_s = sweep_seconds(&req.base);
    let mut takes: Vec<Vec<Take>> = labels.iter().map(|_| Vec::new()).collect();
    let mut correction: Option<Correction> = None;
    let mut bands: Vec<f64> = Vec::new();
    // Each chart's target at this spot, as the last solve set it.
    let mut targets: Vec<(Vec<PlotPoint>, Option<Limits>)> =
        labels.iter().map(|_| (Vec::new(), None)).collect();
    let mut last: Option<SpotMeasurement> = None;
    let mut session_captures: Vec<SessionCapture> = Vec::new();
    let fs = f64::from(req.base.sample_rate);
    let thd_sweep = Sweep::new(req.base.preset.params(fs, 0.5));
    // Every sweep is checked against the last of its speaker and what Level heard.
    let guard = Mutex::new(crate::sweep_guard::Guard::new(
        req.reading.as_ref(),
        cal,
        level_dbfs,
        req.channels.len(),
    ));
    let guarded = |label: &str, m: MeasureResult, f: Option<&SweepFilter>, r: &MeasureRequest| {
        // As played: the level, less the clip-safety scale a boosting correction takes.
        let at =
            r.level_dbfs.min(r.ceiling_dbfs) + f.map_or(0.0, |f| 20.0 * clip_scale(r, f).log10());
        let mut g = guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.check(label, &m, f, at).map(|()| m)
    };
    // The safe ceiling: probed before the first spot's rounds, or the session's.
    let mut play_level = req.base.level_dbfs;
    let mut spot_base_level: Vec<Option<f64>> = vec![None; labels.len()];
    let probed = req.ceiling.is_none();
    let ceiling: Vec<Ceiling> = if let Some(c) = &req.ceiling {
        c.clone()
    } else {
        let (pre, pre_by) = safe_level::pre_ceiling(req.reading.as_ref(), &req.base);
        let mut out = Vec::new();
        for (i, ch) in req.channels.iter().enumerate() {
            let mut base_p = req.base.clone();
            base_p.level_dbfs = base_p.level_dbfs.min(play_level);
            let mut first = i == 0;
            let mut play = |r: &MeasureRequest, f: Option<&SweepFilter>| {
                let beeps = std::mem::take(&mut first);
                let mut r_try = r.clone();
                if f.is_none() {
                    r_try.level_dbfs = r_try.level_dbfs.min(play_level);
                }
                let m =
                    with_spoiled_retakes(req, &sh, &mut r_try, f.is_none(), |req_try, attempt| {
                        let lead = beeps && attempt == 0;
                        let delay = if lead { req.countdown_s } else { 0.0 };
                        if let Some(sf) = f {
                            let mut rp = req_try.clone();
                            rp.output_channel = ch.index;
                            rp.ref_channel = ch.index;
                            rp.sweep_filter = Some(sf.clone());
                            return play_one(backend, &rp, &[], &ch.label, 1, false, events);
                        }
                        play_channel(backend, req_try, ch, f, delay, lead, 0.0, events)
                    })?;
                if f.is_none() {
                    play_level = play_level.min(m.effective_level_dbfs);
                }
                guarded(&ch.label, m, f, &r_try)
            };
            out.push(safe_level::probe(
                &ch.label, &base_p, &pre, &pre_by, &mut play,
            )?);
            if stopped() {
                return Err(MeasureError::Stopped);
            }
        }
        out
    };
    // How much harder than the plain sweep each band may be driven: the ceiling, and
    // where the probe saw the speaker strain, the last level it played clean.
    let ceiling_of = |label: &str| -> Vec<f64> {
        ceiling.iter().find(|c| c.label == label).map_or_else(
            || vec![0.0; push::centres().len()],
            |c| {
                c.db.iter()
                    .zip(&c.probe.bands)
                    .map(|(&db, p)| {
                        if p.bad_db.is_some() {
                            db.min(p.clean_db)
                        } else {
                            db
                        }
                    })
                    .collect()
            },
        )
    };
    // The lowest of every speaker's ceilings, for the sweep they all play.
    let together_ceiling: Vec<f64> = (0..push::centres().len())
        .map(|b| {
            req.channels
                .iter()
                .map(|c| ceiling_of(&c.label)[b])
                .fold(f64::INFINITY, f64::min)
        })
        .collect();
    let mut proven: Vec<(String, BandLimits)> = req
        .channels
        .iter()
        .map(|c| {
            let l = match ceiling.iter().find(|x| x.label == c.label) {
                Some(x) if probed => boosts_from_probe(&x.probe),
                _ => req.decisions.limits_for(&c.label),
            };
            (c.label.clone(), l)
        })
        .collect();
    let mut thd_plain: Vec<Vec<f64>> = vec![vec![f64::NAN; centres.len()]; req.channels.len()];
    // The solve whose correction the round being measured plays.
    let mut solved: Option<crate::review::SolvedReview> = None;
    let mut off: Vec<Vec<f64>> = labels.iter().map(|_| Vec::new()).collect();
    let mut pending = true;
    // Each speaker's model under its correction (from its first round through one),
    // and its measured distance from the curve, round by round.
    let mut models: Vec<Option<Model>> = req.channels.iter().map(|_| None).collect();
    let mut measured_off: Vec<Vec<f64>> = req.channels.iter().map(|_| Vec::new()).collect();
    // Per speaker: the gain the model wants each band to play next, and the bands the
    // solve aims at (kept from the last round that measured the speaker).
    let mut wants: Vec<Option<(Vec<f64>, Vec<bool>)>> = req.channels.iter().map(|_| None).collect();
    let level_bands: Vec<bool> = centres
        .iter()
        .map(|c| (100.0..=10_000.0).contains(c))
        .collect();
    let band_index = BandLimits::new();
    sh.update(|v| {
        *v = LoopView {
            charts: labels
                .iter()
                .map(|l| Chart {
                    label: l.clone(),
                    ..Chart::default()
                })
                .collect(),
            work: Work::Sweeping,
            ceiling: ceiling.clone(),
            proven: proven.clone(),
            ..LoopView::default()
        };
    });
    let mut round = 0;
    loop {
        round += 1;
        if stopped() {
            return Err(MeasureError::Stopped);
        }
        sh.update(|v| v.work = Work::Sweeping);
        let filters = correction.as_ref().map(|c| sweep_filters(c, &req.channels));
        let together = correction.as_ref().map(together_filter);
        // Per speaker this round: the boost played per band and how much harder than
        // the plain sweep each band was driven (from round 2), and the distortion
        // measured per band.
        let mut tests: Vec<RoundTest> = Vec::new();

        // Every sweep of the round: each speaker, then all together.
        let mut pending_takes: Vec<Pending> = Vec::new();
        let mut new: Vec<Take> = Vec::new();
        let n_targets = labels.len();
        let mut swept = || -> Result<(), MeasureError> {
            for (i, ch) in req.channels.iter().enumerate() {
                let f = filters.as_ref().map(|f| &f[i]);
                let extra = (n_targets - i - 1) as f64 * sweep_s;
                let mut base = req.base.clone();
                base.level_dbfs = base.level_dbfs.min(play_level);
                let mut played_base = match f {
                    Some(f) => {
                        let mut b = base.clone();
                        b.level_dbfs = base.level_dbfs.min(base.ceiling_dbfs)
                            + safe_level::lift_db(&base, f, &ceiling_of(&ch.label));
                        b
                    }
                    None => base.clone(),
                };
                let before_play = played_base.level_dbfs.min(played_base.ceiling_dbfs);
                let m =
                    with_spoiled_retakes(req, &sh, &mut played_base, true, |req_try, attempt| {
                        let first = !probed && round == 1 && i == 0 && attempt == 0;
                        let delay = if first { req.countdown_s } else { 0.0 };
                        play_channel(backend, req_try, ch, f, delay, first, extra, events)
                    })?;
                let m = guarded(&ch.label, m, f, &played_base)?;
                if m.effective_level_dbfs - before_play < -1e-6 {
                    play_level = play_level.min(m.effective_level_dbfs);
                    if f.is_none() {
                        base.level_dbfs = play_level;
                    }
                }
                let base_lvl = *spot_base_level[i].get_or_insert(m.effective_level_dbfs);
                let through = f.map(|f| played(&base, f));
                if let Some((rec, _)) = &req.record {
                    rec(&ch.label, &[ch.index], round, &m, through.clone());
                }
                pending_takes.push((ch.label.clone(), vec![ch.index], m.clone(), through));
                // The boost is tried in full however loud the sweep played; when the
                // ceiling holds the sweep under the louder test level, each band is
                // driven that much less hard.
                let under = f.map_or(0.0, |f| {
                    played_base.level_dbfs - base.level_dbfs.min(base.ceiling_dbfs) + f.gain_db
                });
                tests.push((
                    f.map(|f| {
                        let boost = played_db(&played_base, f, &centres);
                        let drive = boost.iter().map(|d| d + under.min(0.0)).collect();
                        (boost, drive)
                    }),
                    push::band_thd(&m.ir, &m.full, &thd_sweep, &centres),
                ));
                let lift = m.effective_level_dbfs - base_lvl;
                new.push(take_of(&base, &m, f, lift));
                if stopped() {
                    return Err(MeasureError::Stopped);
                }
            }
            if both {
                let mut base_r = req.base.clone();
                base_r.level_dbfs = base_r.level_dbfs.min(play_level);
                let mut base = match &together {
                    Some(f) => {
                        let mut b = base_r.clone();
                        b.level_dbfs = base_r.level_dbfs.min(base_r.ceiling_dbfs)
                            + safe_level::lift_db(&base_r, f, &together_ceiling);
                        b
                    }
                    None => base_r.clone(),
                };
                let before_play = base.level_dbfs.min(base.ceiling_dbfs);
                let m = with_spoiled_retakes(req, &sh, &mut base, true, |req_try, _| {
                    play_together(backend, req, req_try, together.as_ref(), round, events)
                })?;
                let m = guarded(TOGETHER_LABEL, m, together.as_ref(), &base)?;
                if m.effective_level_dbfs - before_play < -1e-6 {
                    play_level = play_level.min(m.effective_level_dbfs);
                    if together.is_none() {
                        base_r.level_dbfs = play_level;
                    }
                }
                let base_lvl =
                    *spot_base_level[labels.len() - 1].get_or_insert(m.effective_level_dbfs);
                let outputs: Vec<_> = req.channels.iter().map(|c| c.index).collect();
                let through = together.as_ref().map(|f| played(&base_r, f));
                if let Some((rec, _)) = &req.record {
                    rec(TOGETHER_LABEL, &outputs, round, &m, through.clone());
                }
                pending_takes.push((TOGETHER_LABEL.to_string(), outputs, m.clone(), through));
                let lift = m.effective_level_dbfs - base_lvl;
                new.push(take_of(&base_r, &m, together.as_ref(), lift));
            }
            Ok(())
        };
        match swept() {
            Ok(()) => {}
            // A noise kept hiding a timing chirp: the rounds already complete stand.
            Err(e) if is_timing(&e) => {
                let Some(mut m) = last.take() else {
                    return Err(e);
                };
                rebuild_like_reopen(req, &session_captures, &mut m, None);
                let done = round - 1;
                let s = solve_spot(req, &sh, &proven, &m, false, None, REPEAT_FLOOR_DB)?;
                for (li, ch) in req.channels.iter().enumerate() {
                    if let (Some((_, after)), Some(shown)) =
                        (review_miss(&s, &ch.label), off[li].last_mut())
                    {
                        *shown = after;
                    }
                }
                let prior = req.spots[..req.spot].iter().filter(|m| m.is_some()).count();
                let shown = Arc::new(s);
                sh.update(|v| {
                    set_targets(&mut v.charts, &shown, prior, cal);
                    for chart in &mut v.charts {
                        if let Some(li) = labels.iter().position(|l| *l == chart.label) {
                            chart.errors.clone_from(&off[li]);
                        }
                    }
                    v.solve = Some(Arc::clone(&shown));
                    v.work = Work::Idle;
                    v.notes.push(format!(
                        "Stopped after {done} round{}: a noise kept covering the timing chirp \
                         of round {round}, so the spot is measured from the rounds before it.",
                        if done == 1 { "" } else { "s" }
                    ));
                });
                return Ok(m);
            }
            Err(e) => return Err(e),
        }
        for (slot, t) in new.into_iter().enumerate() {
            takes[slot].push(t);
        }
        for (label, out, m, p) in &pending_takes {
            session_captures.push(session_capture_of(
                req.spot + 1,
                label,
                out,
                round,
                &req.base,
                m,
                p.clone(),
            ));
        }
        if stopped() {
            return Err(MeasureError::Stopped);
        }
        // 3.1: every take in the live loop uses the same shared session median clock
        // (matching reopen's `SpotMeasurement::from_captures`).
        let round_cap_base = session_captures.len().saturating_sub(takes.len());
        for (slot, s) in takes.iter_mut().enumerate() {
            if let Some(t) = s.last_mut() {
                t.capture_idx = round_cap_base + slot;
            }
        }
        let shared_ppm = timing::median_drift(takes.iter().flatten().map(|t| t.drift_ppm));
        retime_takes(&mut takes, &session_captures, shared_ppm);

        // Combine every round, judge each round, check the bands.
        sh.update(|v| v.work = Work::Combining { rounds: round });
        let cfg = CombineConfig {
            want: 1,
            ..CombineConfig::default()
        };
        let mut curves = Vec::new();
        let mut dots = Vec::new();
        // Each speaker's kept rounds' raw readings, for the repeatability floor.
        let mut repeat_spots: Vec<Vec<Vec<f64>>> = Vec::new();
        let mut repeat_freqs: Vec<f64> = Vec::new();
        // Per speaker, how well its rounds repeat in each band (NaN before two rounds).
        let mut band_repeat: Vec<Vec<f64>> = vec![Vec::new(); req.channels.len()];
        let mut band_rounds: Vec<Vec<Vec<f64>>> = Vec::new();
        let mut charts = Vec::new();
        let mut spoiled_notes = Vec::new();
        let mut notes = Vec::new();
        let mut last_kept = Vec::new();
        for (li, label) in labels.iter().enumerate() {
            if stopped() {
                return Err(MeasureError::Stopped);
            }
            let t = &takes[li];
            if t.is_empty() {
                continue;
            }
            let irs: Vec<Ir> = t.iter().map(|k| k.raw.clone()).collect();
            let levels: Vec<f64> = t.iter().map(|k| k.level_db).collect();
            let comb = combine_played(&irs, &levels, &cfg);
            if let Some((_, rv)) = &req.record {
                rv(label, &comb.takes);
            }
            last_kept.push(
                comb.takes
                    .last()
                    .is_some_and(|k| k.verdict == Verdict::Kept),
            );
            for (r, k) in comb.takes.iter().enumerate() {
                if matches!(k.verdict, Verdict::Spoiled { .. }) {
                    spoiled_notes.push((speaker_name(label), r + 1));
                }
            }
            dots.push(TargetDots {
                label: label.clone(),
                dots: comb
                    .takes
                    .iter()
                    .map(|k| match k.verdict {
                        Verdict::Kept => Dot::Kept,
                        Verdict::Spoiled { .. } => Dot::Retaken,
                    })
                    .collect(),
            });
            let read = &*readers[li];
            let per_round: Vec<MeasuredCurve> = t.iter().map(|k| k.raw_curve(read, None)).collect();
            // Each round's sample of the speaker, band by band. Dividing a correction
            // out assumes its gain was delivered in full; where the model has learned a
            // band delivers less, the sample is what the model reads from that round.
            let model = models.get(li).and_then(Option::as_ref);
            band_rounds.push(
                per_round
                    .iter()
                    .zip(&comb.takes)
                    .zip(t)
                    .filter(|((_, k), _)| k.verdict == Verdict::Kept)
                    .map(|((c, _), take)| {
                        let mut lv = stopping::band_levels(&c.freqs_hz, &c.uncalibrated_db, &bands);
                        if let (Some(m), Some((_, f))) = (model, &take.through) {
                            let g = band_gain(&f.filters, fs, &c.freqs_hz, &bands);
                            for (i, v) in lv.iter_mut().enumerate() {
                                *v += (1.0 - m.e[band_index.band_of(bands[i])]) * g[i];
                            }
                        }
                        lv
                    })
                    .collect(),
            );
            if li < req.channels.len() {
                if repeat_freqs.is_empty()
                    && let Some(c) = per_round.first()
                {
                    repeat_freqs.clone_from(&c.freqs_hz);
                }
                let kept: Vec<Vec<f64>> = per_round
                    .iter()
                    .zip(&comb.takes)
                    .filter(|(_, k)| k.verdict == Verdict::Kept)
                    .map(|(c, _)| c.uncalibrated_db.clone())
                    .collect();
                band_repeat[li] = band_repeat_of(&repeat_freqs, &kept, &centres);
                repeat_spots.push(kept);
            }
            let steady = read_cal(li, &comb.ir);
            let mut chart = Chart {
                label: label.clone(),
                // With one round the latest sweep is the estimate: drawn once, not twice.
                latest: (irs.len() > 1)
                    .then(|| t.last().map(|k| k.raw_curve(read, cal)))
                    .flatten(),
                steady: Some(steady.clone()),
                target: targets[li].0.clone(),
                limits: targets[li].1,
                ..Chart::default()
            };
            // The latest round a noise did not spoil, through the correction it played.
            let latest_good = t
                .iter()
                .zip(&comb.takes)
                .rev()
                .find(|(k, r)| r.verdict == Verdict::Kept && k.through.is_some())
                .and_then(|(k, _)| Some((&k.through.as_ref()?.1, k.through_curve(read, cal)?)));
            // A together sweep whose correction has no part shared by every speaker
            // played uncorrected: its "predicted" and "measured with correction" lines
            // would lie on the estimate and hide it.
            let corrected = |f: &SweepFilter| label != TOGETHER_LABEL || !f.filters.is_empty();
            if let Some((f, meas)) = latest_good {
                // Shapes, not levels: the correction's overall level (preamp and trim)
                // is left out of both lines, as Review's plot does, so they compare
                // with the target.
                let pred = through_filters(&read_cal(li, &comb.ir), f, fs);
                let mb = stopping::band_levels(&meas.freqs_hz, &meas.uncalibrated_db, &bands);
                let pb = stopping::band_levels(&pred.freqs_hz, &pred.uncalibrated_db, &bands);
                if let Some((hz, d)) = bands
                    .iter()
                    .zip(mb.iter().zip(&pb))
                    .map(|(&hz, (m, p))| (hz, m - p))
                    .filter(|(_, d)| d.abs() > MISMATCH_DB)
                    .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                {
                    notes.push(mismatch_note(&speaker_name(label), hz, d));
                }
                if corrected(f) {
                    chart.predicted = Some(pred);
                    chart.through = Some(meas);
                }
            }
            curves.push(SpeakerCurve {
                label: label.clone(),
                curve: steady,
                ir: Some(Arc::new(comb.ir)),
            });
            charts.push(chart);
        }
        let mut measurement = SpotMeasurement {
            curves,
            targets: dots.clone(),
        };
        // What this round shows about each speaker's boost limits, and how far off the
        // curve it measured through the correction it played.
        let mut now_pending: Option<bool> = None;
        let mut model_open = false;
        // Speakers whose bands the model judged this round.
        let mut judged = vec![false; req.channels.len()];
        for (li, ch) in req.channels.iter().enumerate() {
            let (Some((played_b, thd)), Some(t)) = (tests.get(li), takes.get(li)) else {
                continue;
            };
            if !last_kept.get(li).copied().unwrap_or(false) {
                continue;
            }
            if round == 1 {
                thd_plain[li].clone_from(thd);
                continue;
            }
            let (Some(sv), Some(first), Some((f, meas)), Some((played_b, drive_b))) = (
                &solved,
                t.first(),
                t.last().and_then(|k| {
                    Some((&k.through.as_ref()?.1, k.through_curve(&*readers[li], cal)?))
                }),
                played_b,
            ) else {
                continue;
            };
            let plain = first.raw_curve(&*readers[li], cal);
            let short = short_db(&plain, &meas, &f.filters, fs, &centres);
            let before = proven[li].1.clone();
            proven[li]
                .1
                .learn_at(played_b, drive_b, &short, thd, &thd_plain[li]);
            notes.extend(limit_notes(
                &speaker_name(&ch.label),
                &before,
                &proven[li].1,
            ));
            // Predicted against measured: the model takes the difference in.
            let model = models[li].get_or_insert_with(|| Model::new(&band_read(&plain, &centres)));
            let gain = band_gain(&f.filters, fs, &meas.freqs_hz, &centres);
            // The correction's shape on the solve's grid, for the solve's level.
            let cascade = Cascade::from_specs(&f.filters, fs);
            let played_shape: Vec<f64> = sv
                .freqs
                .iter()
                .map(|&hz| {
                    20.0 * cascade
                        .response(hz.min(0.45 * fs))
                        .norm()
                        .max(1e-12)
                        .log10()
                })
                .collect();
            model.observe(&gain, &band_read(&meas, &centres), &level_bands);
            if let Some((rms, shortfall)) =
                off_curve(sv, &ch.label, &meas, Some(&played_shape), cal)
            {
                measured_off[li].push(rms);
                let chased = chased_bands(sv, &ch.label, &centres);
                let err: Vec<f64> = shortfall
                    .iter()
                    .zip(&chased)
                    .map(|(s, c)| if *c { -s } else { f64::NAN })
                    .collect();
                let cap: Vec<f64> = (0..centres.len()).map(|b| before.try_db(b)).collect();
                // What even the ideal per-band solve would leave: the estimate it was
                // given, plus the ideal's own correction curve for this speaker (on
                // the same grid). A band that measured just that leftover is where the
                // target's own rules put it, and is not judged.
                let ideal_db = sv
                    .regions
                    .iter()
                    .position(|r| r.name == ch.label)
                    .and_then(|ci| sv.ideal.curves_db.get(ci));
                let predicted: Vec<f64> = match (ideal_db, last.as_ref()) {
                    (Some(ideal_db), Some(l)) => l
                        .curves
                        .iter()
                        .find(|c| c.label == ch.label)
                        .and_then(|c| {
                            if ideal_db.len() != c.curve.uncalibrated_db.len() {
                                return None;
                            }
                            let mut p = c.curve.for_solver(cal);
                            p.add_db(ideal_db);
                            off_curve(sv, &ch.label, &p, Some(ideal_db), cal)
                        })
                        .map_or_else(
                            || vec![f64::NAN; centres.len()],
                            |(_, short)| short.iter().map(|s| -s).collect(),
                        ),
                    _ => vec![f64::NAN; centres.len()],
                };
                model_open |=
                    !model.judge(&err, &predicted, played_b, &cap, &chased, &band_repeat[li]);
                judged[li] = true;
                // A band that does not follow, or has stopped coming closer, has no
                // boost worth another round, whatever its limit still allows.
                let push: Vec<f64> = shortfall
                    .iter()
                    .zip(&model.state)
                    .map(|(&d, s)| {
                        if matches!(s, State::Unfollowable | State::Stalled) {
                            0.0
                        } else {
                            d
                        }
                    })
                    .collect();
                let p = proven[li].1.pending(&push);
                now_pending = Some(now_pending.unwrap_or(false) || p);
                let mut want = vec![0.0; centres.len()];
                model.plan(&err, &mut want);
                // A band at its limit, or one the target's own rules leave where it
                // is, is the solve's own doing: the estimate stays as measured there.
                // (A band that does not follow keeps the gain the plan holds it at.)
                for (w, s) in want.iter_mut().zip(&model.state) {
                    if matches!(s, State::AtLimit | State::Out) {
                        *w = f64::NAN;
                    }
                }
                wants[li] = Some((want, chased));
            }
        }
        // The solve is given each speaker's estimate reshaped so that its correction
        // is the gain the model wants next.
        let mut plain_curves = measurement.curves.clone();
        if let Some(sv) = &solved {
            reshape(
                sv,
                &req.channels,
                &wants,
                &plain_curves,
                &mut measurement.curves,
                &mut charts,
                cal,
            );
        }
        // A solve that refused a band the gain the model wanted (under both that and
        // what the band plays now: [`refused`]) is solved once more with the band kept
        // at the gain it plays.
        let honour = |s: &crate::review::SolvedReview,
                      wants: &mut [Option<(Vec<f64>, Vec<bool>)>],
                      curves: &[SpeakerCurve]|
         -> bool {
            let sweep = sweep_filters(&s.primary.correction, &req.channels);
            let mut any = false;
            for (li, ch) in req.channels.iter().enumerate() {
                let (Some((want, _)), Some(Some(model)), Some(f), Some(curve)) = (
                    wants[li].as_mut(),
                    models.get(li),
                    sweep.get(li),
                    curves.iter().find(|c| c.label == ch.label),
                ) else {
                    continue;
                };
                let no = refused(
                    &f.filters,
                    fs,
                    &curve.curve.freqs_hz,
                    &level_bands,
                    want,
                    &model.c,
                    model.tolerance_db(),
                );
                for (w, (n, c)) in want.iter_mut().zip(no.iter().zip(&model.c)) {
                    // (A band already asked for the gain it plays: solving
                    // again would change nothing.)
                    if *n && *w != *c {
                        *w = *c;
                        any = true;
                    }
                }
            }
            any
        };
        let fallback: Vec<(String, f64)> = req
            .channels
            .iter()
            .zip(&models)
            .filter_map(|(ch, m)| Some((ch, m.as_ref()?)))
            .flat_map(|(ch, m)| {
                centres
                    .iter()
                    .zip(&m.fallback)
                    .filter(|(_, f)| **f)
                    .map(|(&hz, _)| (ch.label.clone(), hz))
                    .collect::<Vec<_>>()
            })
            .collect();
        let repeat_db = models
            .iter()
            .flatten()
            .map(|m| m.repeat_db)
            .filter(|r| r.is_finite())
            .fold(None, |a: Option<f64>, r| Some(a.map_or(r, |a| a.max(r))));
        // The repeatability floor this round's solve starts from the last
        // correction with, and under which a blocked band counts as on the curve.
        let floor = repeat_floor(&repeat_freqs, &repeat_spots);
        if let Some(p) = now_pending {
            pending = p;
        }
        for chart in &mut charts {
            if let Some(li) = labels.iter().position(|l| *l == chart.label) {
                chart.errors.clone_from(&off[li]);
                if let Some(m) = measured_off.get(li) {
                    chart.measured.clone_from(m);
                }
            }
        }
        // Steadiness: every speaker's bands (empty before the first solve).
        let errors: Vec<Vec<f64>> = band_rounds
            .iter()
            .map(|r| stopping::band_errors(r))
            .collect();
        let steady: Vec<bool> = (0..bands.len())
            .map(|b| {
                errors
                    .iter()
                    .all(|e| e.get(b).is_some_and(|x| *x <= STEADY_DB))
            })
            .collect();
        let kept_rounds = band_rounds.iter().map(Vec::len).min().unwrap_or(0);
        let all: Vec<f64> = errors.iter().flatten().copied().collect();
        let decision = if bands.is_empty() {
            if round >= stopping::MAX_ROUNDS {
                Next::GaveUp
            } else {
                Next::Continue
            }
        } else {
            match stopping::next(kept_rounds, &all) {
                Next::Continue if round >= stopping::MAX_ROUNDS => Next::GaveUp,
                n => n,
            }
        };
        // Another round while a band is still being pushed, or is off the curve and
        // neither done nor blocked. The round in which every chased band of every
        // speaker is done or blocked is the last: steadiness alone does not add a
        // confirmation round after it (a band at its last try limit with a bigger
        // try now open is still pending, so pushes still run).
        let model_done = round >= 2 && judged.iter().all(|j| *j) && !model_open;
        let push_more = (pending || model_open) && round < push::MAX_ROUNDS;
        let more = (decision == Next::Continue && !model_done) || push_more;
        for (name, r) in spoiled_notes {
            notes.insert(
                0,
                format!(
                    "{name}, round {r}: a noise spoiled the sweep, so it is left out{}.",
                    if more {
                        " and another round is measured"
                    } else {
                        ""
                    }
                ),
            );
        }
        if !more {
            let unsteady: Vec<f64> = bands
                .iter()
                .zip(&steady)
                .filter(|(_, s)| !**s)
                .map(|(&b, _)| b)
                .collect();
            notes.push(match decision {
                Next::GaveUp if !unsteady.is_empty() => gave_up_note(round, &unsteady),
                Next::Continue => format!(
                    "Done after {round} rounds: every band is on the curve or can come no closer."
                ),
                _ => format!(
                    "Steady after {round} rounds: every band agrees to within {STEADY_DB} dB."
                ),
            });
            notes.push(if pending {
                format!(
                    "Stopped at the {} round limit: some bands might still come closer to the curve.",
                    push::MAX_ROUNDS
                )
            } else {
                format!(
                    "As close to the curve as these speakers go: no band can come more than {} dB closer.",
                    push::CLOSER_DB
                )
            });
        }
        let pushing = pushing_bands(&proven, pending);
        sh.update(|v| {
            v.rounds = round;
            v.proven.clone_from(&proven);
            v.pushing = pushing;
            v.charts.clone_from(&charts);
            v.bands.clone_from(&bands);
            v.steady = steady;
            v.dots = dots;
            v.notes = notes;
            v.fallback = fallback;
            v.repeat_db = repeat_db;
            v.floor_db = Some(floor);
            // Only bands off the curve by more than the repeatability floor: a
            // blocked band within the floor is as good as on the curve.
            v.blocked = req
                .channels
                .iter()
                .zip(&models)
                .filter_map(|(ch, m)| Some((ch, m.as_ref()?)))
                .flat_map(|(ch, m)| {
                    centres
                        .iter()
                        .enumerate()
                        .zip(&m.state)
                        .filter(|((b, _), s)| {
                            s.blocked()
                                && m.err
                                    .get(*b)
                                    .is_some_and(|e| e.is_finite() && e.abs() > floor)
                        })
                        .map(|((_, &hz), s)| (ch.label.clone(), hz, *s))
                        .collect::<Vec<_>>()
                })
                .collect();
            v.models = req
                .channels
                .iter()
                .zip(&models)
                .filter_map(|(ch, m)| Some((ch.label.clone(), m.clone()?)))
                .collect();
        });
        // Each speaker's error is Review's, from Review's solve.
        let review_errors = |s: &crate::review::SolvedReview, off: &mut [Vec<f64>]| {
            for (li, ch) in req.channels.iter().enumerate() {
                if let Some((before, after)) = review_miss(s, &ch.label) {
                    if off[li].is_empty() {
                        off[li].push(before);
                    }
                    off[li].push(after);
                }
            }
        };
        if !more {
            // Re-analyse through the exact 24-bit capture path that reopen uses so live
            // and reopened curves (and the solves from them) are bit-identical.
            rebuild_like_reopen(
                req,
                &session_captures,
                &mut measurement,
                Some((&mut plain_curves, &mut charts)),
            );
            // The spot as Review will show it: its error with the correction it solves
            // from these measurements.
            // Solved exactly as Review solves it, from nothing: a start from the last
            // round's correction would keep that one within the floor, and Review
            // (which never has it) would show and export another.
            let mut s = solve_spot(
                req,
                &sh,
                &proven,
                &measurement,
                false,
                None,
                REPEAT_FLOOR_DB,
            )?;
            if let Some(sv) = &solved
                && honour(&s, &mut wants, &measurement.curves)
            {
                reshape(
                    sv,
                    &req.channels,
                    &wants,
                    &plain_curves,
                    &mut measurement.curves,
                    &mut charts,
                    cal,
                );
                s = solve_spot(
                    req,
                    &sh,
                    &proven,
                    &measurement,
                    false,
                    None,
                    REPEAT_FLOOR_DB,
                )?;
            }
            review_errors(&s, &mut off);
            let prior = req.spots[..req.spot].iter().filter(|m| m.is_some()).count();
            set_targets(&mut charts, &s, prior, cal);
            for chart in &mut charts {
                if let Some(li) = labels.iter().position(|l| *l == chart.label) {
                    chart.errors.clone_from(&off[li]);
                }
            }
            let shown = Arc::new(s);
            sh.update(|v| {
                v.charts.clone_from(&charts);
                v.solve = Some(Arc::clone(&shown));
            });
            sh.update(|v| v.work = Work::Idle);
            return Ok(measurement);
        }
        if stopped() {
            return Err(MeasureError::Stopped);
        }

        // Solve again with everything measured so far.
        let estimates: Vec<Option<Arc<Ir>>> =
            measurement.curves.iter().map(|c| c.ir.clone()).collect();
        // From the second solve it starts from the last round's correction, kept
        // unless beaten by more than the floor.
        let previous = solved.as_ref().map(|s| s.primary.clone());
        let mut s = solve_spot(
            req,
            &sh,
            &proven,
            &measurement,
            true,
            previous.clone(),
            floor,
        )?;
        if let Some(sv) = &solved
            && honour(&s, &mut wants, &measurement.curves)
        {
            reshape(
                sv,
                &req.channels,
                &wants,
                &plain_curves,
                &mut measurement.curves,
                &mut charts,
                cal,
            );
            s = solve_spot(req, &sh, &proven, &measurement, true, previous, floor)?;
        }
        last = Some(measurement);
        if round == 1 {
            // The plain sweep's distance from the curve, now that a solve says where the
            // curve sits; and whether any band can come closer.
            let mut any = false;
            for (li, ch) in req.channels.iter().enumerate() {
                let est = charts
                    .iter()
                    .find(|c| c.label == ch.label)
                    .and_then(|c| c.steady.as_ref());
                if let Some((_, shortfall)) =
                    est.and_then(|e| off_curve(&s, &ch.label, e, None, cal))
                {
                    any |= proven[li].1.pending(&shortfall);
                }
            }
            pending = any;
        }
        review_errors(&s, &mut off);
        for chart in &mut charts {
            if let Some(li) = labels.iter().position(|l| *l == chart.label) {
                chart.errors.clone_from(&off[li]);
            }
        }
        let corr = s.primary.correction.clone();
        bands = bands_in_range(&s, req.base.preset);
        let filters =
            corr.shared.len() + corr.channels.iter().map(|c| c.filters.len()).sum::<usize>();
        // The charts show the next round's correction: the target from this solve and
        // each estimate played through the correction the next round plays. The last
        // capture through the old correction no longer pairs with that line, so it goes
        // until the next round brings one through the new correction.
        let prior = req.spots[..req.spot].iter().filter(|m| m.is_some()).count();
        set_targets(&mut charts, &s, prior, cal);
        for (slot, chart) in targets.iter_mut().zip(&charts) {
            slot.0.clone_from(&chart.target);
            slot.1 = chart.limits;
        }
        let sweep = sweep_filters(&corr, &req.channels);
        for (chart, ir) in charts.iter_mut().zip(&estimates) {
            let Some(ir) = ir else { continue };
            let f = if chart.label == TOGETHER_LABEL {
                together_filter(&corr)
            } else {
                let li = labels.iter().position(|l| *l == chart.label).unwrap_or(0);
                sweep[li.min(sweep.len().saturating_sub(1))].clone()
            };
            let shows = chart.label != TOGETHER_LABEL || !f.filters.is_empty();
            let li = labels.iter().position(|l| *l == chart.label).unwrap_or(0);
            chart.predicted = shows.then(|| through_filters(&read_cal(li, ir), &f, fs));
            // A speaker with a model: the solve was given the model's estimate.
            if let (Some(Some(_)), Some(p), Some(est)) = (
                models.get(li),
                chart.predicted.as_mut(),
                chart.steady.as_ref(),
            ) {
                *p = through_filters(est, &f, fs);
            }
            chart.through = None;
        }
        let pushing = pushing_bands(&proven, pending);
        let shown = Arc::new(s.clone());
        sh.update(|v| {
            v.pushing = pushing;
            v.charts.clone_from(&charts);
            v.solve = Some(Arc::clone(&shown));
            v.correction = Some(corr.clone());
            v.filters = filters;
            v.bands.clone_from(&bands);
            if v.steady.len() != bands.len() {
                v.steady = vec![false; bands.len()];
            }
        });
        correction = Some(corr);
        solved = Some(s);
    }
}

/// Each speaker's estimate in `plain` (as measured) reshaped into `curves` so that the
/// solve's correction is the gain the model wants next ([`adjust_for`], against the
/// last solve `sv`); its chart shows the estimate the solve is given.
fn reshape(
    sv: &crate::review::SolvedReview,
    channels: &[SpotChannel],
    wants: &[Option<(Vec<f64>, Vec<bool>)>],
    plain: &[SpeakerCurve],
    curves: &mut [SpeakerCurve],
    charts: &mut [Chart],
    cal: Option<&Calibration>,
) {
    let centres = push::centres();
    for (li, ch) in channels.iter().enumerate() {
        let (Some((want, chased)), Some(p), Some(curve), Some(chart)) = (
            &wants[li],
            plain.iter().find(|c| c.label == ch.label),
            curves.iter_mut().find(|c| c.label == ch.label),
            charts.iter_mut().find(|c| c.label == ch.label),
        ) else {
            continue;
        };
        let Some((_, shortfall)) = off_curve(sv, &ch.label, &p.curve, None, cal) else {
            continue;
        };
        curve.curve = p.curve.clone();
        curve
            .curve
            .adjust(&adjust_for(want, &shortfall, chased, &centres));
        chart.steady = Some(curve.curve.clone());
    }
}

/// Per band around [`push::centres`]: whether a solve refused the gain the model
/// wanted. The gain `filters` give the band (over the median gain of the `level`
/// bands, as [`Model::c`] counts gains) came out under both `want` and the gain the
/// band plays now (`played`) by more than `tol`: the solve's own rules turned the
/// request down (a narrow dip in the reshaped estimate is not filled:
/// [`flatfield_dsp::target::prepare`]), and playing it would give up what the band
/// already delivers.
fn refused(
    filters: &[flatfield_dsp::biquad::FilterSpec],
    fs: f64,
    freqs: &[f64],
    level: &[bool],
    want: &[f64],
    played: &[f64],
    tol: f64,
) -> Vec<bool> {
    let centres = push::centres();
    let g = band_gain(filters, fs, freqs, &centres);
    let mut scratch = vec![0.0; g.len()];
    let mid = flatfield_dsp::loop_model::median_of(&g, level, &mut scratch);
    (0..centres.len())
        .map(|b| {
            want[b].is_finite()
                && played[b].is_finite()
                && g[b].is_finite()
                && g[b] - mid < want[b].min(played[b]) - tol
        })
        .collect()
}

/// `curve`'s level in each 1/3-octave band around `centres`, dB (`NaN` for a band with a
/// point too quiet to measure, or with no point).
fn band_read(curve: &MeasuredCurve, centres: &[f64]) -> Vec<f64> {
    let edge = 2f64.powf(1.0 / 6.0);
    centres
        .iter()
        .map(|&c| {
            let (mut s, mut n) = (0.0, 0usize);
            for (i, &f) in curve.freqs_hz.iter().enumerate() {
                if f >= c / edge && f < c * edge {
                    if curve.is_quiet(i) {
                        return f64::NAN;
                    }
                    s += curve.uncalibrated_db[i];
                    n += 1;
                }
            }
            if n == 0 { f64::NAN } else { s / n as f64 }
        })
        .collect()
}

/// The gain `filters` give each 1/3-octave band around `centres` (its mean over the
/// points of `freqs` in the band), dB: the correction's shape, without its level.
fn band_gain(
    filters: &[flatfield_dsp::biquad::FilterSpec],
    fs: f64,
    freqs: &[f64],
    centres: &[f64],
) -> Vec<f64> {
    let c = Cascade::from_specs(filters, fs);
    let g: Vec<f64> = freqs
        .iter()
        .map(|&f| 20.0 * c.response(f.min(0.45 * fs)).norm().max(1e-12).log10())
        .collect();
    stopping::band_levels(freqs, &g, centres)
}

/// Per band around `centres`: whether solve `s` aims its correction at any point of it
/// for speaker `label` (as [`off_curve`] counts them).
fn chased_bands(s: &crate::review::SolvedReview, label: &str, centres: &[f64]) -> Vec<bool> {
    let edge = 2f64.powf(1.0 / 6.0);
    let reg = s.regions.iter().find(|r| r.name == label);
    centres
        .iter()
        .map(|&c| {
            reg.is_some_and(|reg| {
                (0..s.freqs.len()).any(|i| {
                    s.freqs[i] >= c / edge
                        && s.freqs[i] < c * edge
                        && reg.in_range[i]
                        && reg.weight[i] > 0.0
                        && s.freqs[i] > reg.playable_low_hz
                })
            })
        })
        .collect()
}

/// What the next solve is told about a speaker, per band: `want` is the gain the
/// model wants each band to play next, and `shortfall` how far under the target the
/// estimate sits in each band ([`off_curve`]); the result, added to the estimate
/// ([`MeasuredCurve::adjust`]), makes its distance from the target the gain wanted, so
/// the solve's correction is that gain. Bands the solve does not aim at stay as they
/// are, and the mid band (500 Hz to 2 kHz), which sets the level, keeps its mean.
fn adjust_for(want: &[f64], shortfall: &[f64], chased: &[bool], centres: &[f64]) -> Vec<f64> {
    let mut d: Vec<f64> = (0..centres.len())
        .map(|b| {
            if chased[b] && want[b].is_finite() {
                shortfall[b] - want[b]
            } else {
                f64::NAN
            }
        })
        .collect();
    let mid: Vec<f64> = centres
        .iter()
        .zip(&d)
        .filter(|(c, v)| (500.0..=2_000.0).contains(*c) && v.is_finite())
        .map(|(_, v)| *v)
        .collect();
    let off = if mid.is_empty() {
        0.0
    } else {
        mid.iter().sum::<f64>() / mid.len() as f64
    };
    for v in &mut d {
        *v = if v.is_finite() { *v - off } else { 0.0 };
    }
    d
}

/// `estimate` through `f`'s filters, every gain delivered in full: what the solve that
/// was given `estimate` expects the next round to measure.
fn through_filters(estimate: &MeasuredCurve, f: &SweepFilter, fs: f64) -> MeasuredCurve {
    let mut p = estimate.clone();
    let c = Cascade::from_specs(&f.filters, fs);
    let g: Vec<f64> = p
        .freqs_hz
        .iter()
        .map(|&hz| 20.0 * c.response(hz.min(0.45 * fs)).norm().max(1e-12).log10())
        .collect();
    p.add_db(&g);
    p
}

/// Each band's starting boost limits from the safe-level probe `p`: a level the probe
/// played clean is a boost proven clean (the band driven that much harder than the plain
/// sweep). Where the probe saw strain it was the level that failed, not a boost: a boost
/// over the rest is played with the band at or under its last clean level
/// ([`safe_level::lift_db`]), so nothing is held against it.
fn boosts_from_probe(p: &BandLimits) -> BandLimits {
    let mut l = BandLimits::new();
    for (x, from) in l.bands.iter_mut().zip(&p.bands) {
        x.clean_db = from.clean_db.clamp(0.0, push::CEILING_DB);
        if x.clean_db >= push::CEILING_DB - 0.25 {
            x.why = push::Why::Ceiling;
        }
    }
    l
}

/// The boost a sweep through `f` gave each 1/3-octave band around `centres` over the
/// rest of the sweep, dB: the most the filters' gain reached anywhere in the band (with
/// playback's clip-safety scale). Played louder by the preamp's cut (the test
/// level), no part of the band played more than this louder than the plain sweep. The
/// most, not the centre's: a solve may boost the band up to its limit at any point, and
/// the band's measured rise and distortion ([`push::Limits::learn`]) cover its whole
/// shape, so the limit it proves is the largest boost the band actually played.
#[must_use]
pub fn played_db(base: &MeasureRequest, f: &SweepFilter, centres: &[f64]) -> Vec<f64> {
    /// Points per band the gain is read at.
    const READS: usize = 16;
    let fs = f64::from(base.sample_rate);
    let c = Cascade::from_specs(&f.filters, fs);
    let g = played(base, f).gain_db - f.gain_db;
    let edge = 2f64.powf(1.0 / 6.0);
    centres
        .iter()
        .map(|&hz| {
            (0..=READS)
                .map(|k| {
                    let at = hz / edge * (edge * edge).powf(k as f64 / READS as f64);
                    20.0 * c.response(at.min(0.45 * fs)).norm().max(1e-12).log10()
                })
                .fold(f64::NEG_INFINITY, f64::max)
                + g
        })
        .collect()
}

/// Per band around `centres`: how much less the response measured through `filters`
/// (`meas`, the correction's gain removed) rose over the plain sweep (`plain`) than the
/// filters asked, dB. A level change between rounds (the person moved, the room) is not
/// the speaker: the median difference over 100 Hz–10 kHz is taken out first.
#[must_use]
pub fn short_db(
    plain: &MeasuredCurve,
    meas: &MeasuredCurve,
    filters: &[flatfield_dsp::biquad::FilterSpec],
    fs: f64,
    centres: &[f64],
) -> Vec<f64> {
    let c = Cascade::from_specs(filters, fs);
    let diff: Vec<f64> = plain
        .freqs_hz
        .iter()
        .enumerate()
        .map(|(i, &f)| {
            // Too quiet in either: the level there is not known.
            if plain.is_quiet(i) || meas.is_quiet(i) {
                return f64::NAN;
            }
            plain.uncalibrated_db[i] + 20.0 * c.response(f).norm().max(1e-12).log10()
                - meas.uncalibrated_db.get(i).copied().unwrap_or(f64::NAN)
        })
        .collect();
    let mut mid: Vec<f64> = plain
        .freqs_hz
        .iter()
        .zip(&diff)
        .filter(|(f, d)| (100.0..=10_000.0).contains(*f) && d.is_finite())
        .map(|(_, d)| *d)
        .collect();
    mid.sort_by(f64::total_cmp);
    let m = mid.get(mid.len() / 2).copied().unwrap_or(0.0);
    let d: Vec<f64> = diff.iter().map(|v| v - m).collect();
    stopping::band_levels(&plain.freqs_hz, &d, centres)
}

/// How far `curve` (one measurement of speaker `label` at a spot) is off the house curve
/// in solve `s`: the RMS over the range the correction aims at, weighted as Review's own
/// error is, dB; and per push band ([`push::centres`]) how far below the curve it sits on
/// average (positive: short).
///
/// The level is the solve's own: the target is anchored to the speaker's mid-band
/// mean, so `curve` is matched by its mid-band mean with `played` (the shape of the
/// correction it was measured through, dB on the solve's grid; `None`: none) taken
/// out. Matching the corrected curve by its own mid-band mean instead would read a
/// correction that cuts the mid-band peaks and leaves its dips as a level change: on
/// a noiseless linear laptop with two dips there the ideal correction read +0.4 dB
/// in every band, and the loop chased that offset round after round.
#[must_use]
pub fn off_curve(
    s: &crate::review::SolvedReview,
    label: &str,
    curve: &MeasuredCurve,
    played: Option<&[f64]>,
    cal: Option<&Calibration>,
) -> Option<(f64, Vec<f64>)> {
    let reg = s.regions.iter().find(|r| r.name == label)?;
    let n = s.freqs.len().min(curve.uncalibrated_db.len());
    let x: Vec<f64> = (0..n)
        .map(|i| {
            let (f, d) = (s.freqs[i], curve.uncalibrated_db[i]);
            cal.map_or(d, |c| c.apply_db(f, d)) - reg.target_db[i]
        })
        .collect();
    let mid: Vec<f64> = (0..n)
        .filter(|&i| (500.0..=2_000.0).contains(&s.freqs[i]))
        .map(|i| x[i] - played.and_then(|p| p.get(i)).copied().unwrap_or(0.0))
        .collect();
    if mid.is_empty() {
        return None;
    }
    let off = mid.iter().sum::<f64>() / mid.len() as f64;
    let chased =
        |i: usize| reg.in_range[i] && reg.weight[i] > 0.0 && s.freqs[i] > reg.playable_low_hz;
    let (mut num, mut den) = (0.0, 0.0);
    for i in (0..n).filter(|&i| chased(i)) {
        num += reg.weight[i] * (x[i] - off).powi(2);
        den += reg.weight[i];
    }
    if den <= 0.0 {
        return None;
    }
    let centres = push::centres();
    let edge = 2f64.powf(1.0 / 6.0);
    let shortfall = centres
        .iter()
        .map(|&c| {
            let v: Vec<f64> = (0..n)
                .filter(|&i| chased(i) && s.freqs[i] >= c / edge && s.freqs[i] < c * edge)
                .map(|i| off - x[i])
                .collect();
            if v.is_empty() {
                0.0
            } else {
                v.iter().sum::<f64>() / v.len() as f64
            }
        })
        .collect();
    Some(((num / den).sqrt(), shortfall))
}

/// Review's number for speaker `label` in solve `s`: its RMS distance from the house
/// curve over the corrected range, before and after the correction, dB (Review's chart
/// header and loudness line show exactly these).
#[must_use]
pub fn review_miss(s: &crate::review::SolvedReview, label: &str) -> Option<(f64, f64)> {
    s.speaker_plots
        .iter()
        .find(|p| p.name == label)
        .map(|p| (p.miss_before_db, p.miss_after_db))
}

/// How far off the house curve a finished spot measured: Review's session number
/// ([`crate::review::SolvedReview::session_miss`]) of the loop's last solve, dB; `None`
/// before any.
#[must_use]
pub fn session_error_db(view: &LoopView) -> Option<f64> {
    view.solve.as_ref().map(|s| s.session_miss().1)
}

/// Bands still being pushed (an open try), across speakers, while any is pending.
fn pushing_bands(proven: &[(String, BandLimits)], pending: bool) -> usize {
    if !pending {
        return 0;
    }
    proven
        .iter()
        .map(|(_, l)| (0..l.bands.len()).filter(|&b| l.open(b)).count())
        .max()
        .unwrap_or(0)
}

/// Plain words for each band whose boost limit `after` found and `before` did not know.
fn limit_notes(speaker: &str, before: &BandLimits, after: &BandLimits) -> Vec<String> {
    before
        .bands
        .iter()
        .zip(&after.bands)
        .filter(|(b, a)| a.bad_db.is_some() && a.bad_db != b.bad_db)
        .map(|(_, a)| {
            let what = match a.why {
                push::Why::Distorts => "distorts",
                _ => "gets no louder",
            };
            format!(
                "{speaker}, around {}: {what} with {:+.1} dB, so less boost is tried there.",
                hz_words(a.hz),
                a.bad_db.unwrap_or(0.0)
            )
        })
        .collect()
}

/// Re-analyse every take whose clock differs from the shared session median `ppm`.
fn retime_takes(takes: &mut [Vec<Take>], captures: &[SessionCapture], ppm: f64) {
    let cfg = TimingConfig::default();
    for take in takes
        .iter_mut()
        .flatten()
        .filter(|t| (t.used_ppm - ppm).abs() > 0.01)
    {
        let Some((_, sweep, reference, plan, x)) = captures
            .get(take.capture_idx)
            .and_then(crate::spots::capture_setup)
        else {
            continue;
        };
        let Ok(mut analysis) = timing::analyze_with_drift(&x, &plan, &sweep, &reference, &cfg, ppm)
        else {
            continue;
        };
        if take.clip_scale < 1.0 && take.clip_scale > 0.0 {
            analysis
                .ir
                .samples
                .iter_mut()
                .for_each(|v| *v /= take.clip_scale);
        }
        take.raw = match &mut take.through {
            Some((ir, f)) => {
                *ir = analysis.ir.clone();
                remove(&analysis.ir, &f.filters, f.gain_db)
            }
            None => analysis.ir,
        };
        take.used_ppm = ppm;
        take.raw_curve = OnceCell::new();
        take.through_curve = OnceCell::new();
    }
}

/// One round's take of a sweep played through `f` (`None`: plain), `lift` dB louder.
fn take_of(base: &MeasureRequest, m: &MeasureResult, f: Option<&SweepFilter>, lift: f64) -> Take {
    match f {
        Some(f) => Take {
            raw: remove(&m.ir, &f.filters, f.gain_db),
            level_db: lift
                + played_level_db(
                    &f.filters,
                    played(base, f).gain_db,
                    m.ir.fs,
                    CombineConfig::default().band_hz,
                ),
            through: Some((m.ir.clone(), f.clone())),
            capture_idx: 0,
            clip_scale: clip_scale(base, f),
            drift_ppm: m.drift_ppm,
            used_ppm: m.drift_ppm,
            raw_curve: OnceCell::new(),
            through_curve: OnceCell::new(),
        },
        None => Take {
            raw: m.ir.clone(),
            level_db: lift,
            through: None,
            capture_idx: 0,
            clip_scale: 1.0,
            drift_ppm: m.drift_ppm,
            used_ppm: m.drift_ppm,
            raw_curve: OnceCell::new(),
            through_curve: OnceCell::new(),
        },
    }
}

/// Each chart's target at this spot from `s`: the curve as defined (the solve's
/// `target_db`) over the whole axis, at the level the spot's estimate sits at (the
/// estimate minus its deviation from target). The line is set by the spot's first solve
/// and never moves after it (the curve is the curve); later solves change only the
/// limits, so only the "can't play this low" band may move. `prior` is how many spots
/// were measured before.
fn set_targets(
    charts: &mut [Chart],
    s: &crate::review::SolvedReview,
    prior: usize,
    cal: Option<&Calibration>,
) {
    for (ci, (chart, reg)) in charts.iter_mut().zip(&s.regions).enumerate() {
        let (Some(st), Some(dev)) = (&chart.steady, reg.deviation_db.get(prior)) else {
            continue;
        };
        let limits = s.speaker_plots.get(ci).map(|sp| Limits {
            low_hz: sp.lf_cutoff_hz,
            upper_hz: sp.upper_limit_hz,
            miss: (sp.miss_before_db, sp.miss_after_db),
        });
        if !chart.target.is_empty() {
            chart.limits = limits;
            continue;
        }
        // The offset is a constant: averaged over the in-range mid band, so one noisy
        // point cannot move the line.
        let pick: Vec<usize> = (0..s.freqs.len())
            .filter(|&i| reg.in_range[i] && (500.0..=2_000.0).contains(&s.freqs[i]))
            .collect();
        if pick.is_empty() {
            continue;
        }
        let solver_db = st.solver_uncalibrated_db();
        let shift = pick
            .iter()
            .map(|&i| {
                let f = s.freqs[i];
                let k = st
                    .freqs_hz
                    .partition_point(|&g| g < f)
                    .min(st.freqs_hz.len() - 1);
                let at = cal.map_or(solver_db[k], |c| c.apply_db(st.freqs_hz[k], solver_db[k]));
                at - dev[i] - reg.target_db[i]
            })
            .sum::<f64>()
            / pick.len() as f64;
        chart.target = s
            .freqs
            .iter()
            .zip(&reg.target_db)
            .filter(|(f, _)| **f >= st.f_lo)
            .map(|(f, t)| PlotPoint::new(f.log10(), t + shift))
            .collect();
        chart.limits = limits;
    }
}

/// "150 Hz", "2.5 kHz".
#[must_use]
pub fn hz_words(f: f64) -> String {
    if f >= 1_000.0 {
        let k = f / 1_000.0;
        if k >= 10.0 {
            format!("{k:.0} kHz")
        } else {
            format!("{k:.1} kHz")
        }
    } else {
        format!("{f:.0} Hz")
    }
}

/// The live status line: what is happening now, in real terms. `status` is the live
/// sweep status (`None` before the first event).
#[must_use]
pub fn status_line(
    view: &LoopView,
    status: Option<&crate::spots::SpotStatus>,
    spot: &str,
) -> String {
    let round = view.rounds + 1;
    let sweep = status.filter(|s| s.countdown_s.is_none() && !s.target.is_empty());
    match &view.work {
        // Measuring with no sweep or sum going on: just starting, or just done.
        Work::Idle if view.rounds == 0 => format!("{spot} · getting ready"),
        Work::Idle => format!("{spot} · finishing"),
        Work::Sweeping => match sweep {
            Some(s) if s.analyzing => format!(
                "{spot} · round {round} · {} · analysing the sweep",
                speaker_name(&s.target)
            ),
            Some(s) => match s.freq_hz {
                Some(hz) => format!(
                    "{spot} · round {round} · {} · sweep {}",
                    speaker_name(&s.target),
                    hz_words(hz)
                ),
                None => format!(
                    "{spot} · round {round} · {} · timing chirp",
                    speaker_name(&s.target)
                ),
            },
            None => format!("{spot} · round {round} · starting"),
        },
        Work::Combining { rounds } => format!(
            "Separating harmonics and combining {rounds} round{} per speaker…",
            if *rounds == 1 { "" } else { "s" }
        ),
        Work::Solving { speakers, spots } => format!(
            "Solving the correction: {speakers} speaker{} across {spots} spot{}…",
            if *speakers == 1 { "" } else { "s" },
            if *spots == 1 { "" } else { "s" }
        ),
    }
}

/// A speaker played `d` dB off what was predicted around `hz`. Short enough to
/// read whole in the note's lines on a phone-width window.
#[must_use]
pub fn mismatch_note(speaker: &str, hz: f64, d: f64) -> String {
    format!(
        "{speaker}, around {}: {:.1} dB {} than predicted. It may strain or rattle \
         there, so Flatfield uses how it really plays.",
        hz_words(hz),
        d.abs(),
        if d < 0.0 { "quieter" } else { "louder" }
    )
}

/// The rounds ran out with the bands at `unsteady` (Hz, rising) still moving:
/// named when few, counted with their range when many.
#[must_use]
pub fn gave_up_note(rounds: usize, unsteady: &[f64]) -> String {
    let which = match unsteady {
        [first, .., last] if unsteady.len() > 3 => format!(
            "{} bands from {} to {}",
            unsteady.len(),
            hz_words(*first),
            hz_words(*last)
        ),
        few => few
            .iter()
            .map(|&f| hz_words(f))
            .collect::<Vec<_>>()
            .join(", "),
    };
    format!(
        "Stopped after {rounds} rounds: {which} still varied over {STEADY_DB} dB (noise, \
         or the mic moved), so less certain there."
    )
}

/// The longest headline [`status_line`] makes.
pub const LONGEST_HEADLINE: &str =
    "Spot 8 of 8 · round 8 · All speakers together · analysing the sweep";

/// The longest progress line [`progress_wordings`] starts from.
pub const LONGEST_PROGRESS: &str = "Sweep 100% · 10 s left in this sweep · about 5 min 59 s left in \
     this round · 7 rounds done · 22 of 22 bands settled · 31 bands still getting closer";

/// The progress line, fullest wording first: the sweep playing now, the rounds
/// done, the bands settled, the bands still getting closer. Shorter wordings drop
/// the band counts, then say the times in fewer words.
#[must_use]
pub fn progress_wordings(view: &LoopView, sweep: &str) -> Vec<String> {
    let mut facts = Vec::new();
    if view.rounds > 0 {
        facts.push(format!(
            "{} round{} done",
            view.rounds,
            if view.rounds == 1 { "" } else { "s" }
        ));
    }
    let steady = view.steady_line();
    if !steady.is_empty() {
        facts.push(steady);
    }
    if view.pushing > 0 {
        facts.push(format!(
            "{} band{} still getting closer",
            view.pushing,
            if view.pushing == 1 { "" } else { "s" }
        ));
    }
    let short = sweep
        .replace(" left in this sweep", " left")
        .replace(" left in this round", " left in round");
    let join = |first: &str, rest: &[String]| {
        std::iter::once(first)
            .chain(rest.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" · ")
    };
    // Narrow screens drop the band counts before the sweep's own time left.
    let rounds: Vec<String> = facts.iter().take(1).cloned().collect();
    vec![
        join(sweep, &facts),
        join(&short, &facts),
        join(&short, &facts[..facts.len().min(2)]),
        join(&short, &rounds),
    ]
}

/// Lines to hold for a status text `width` wide: one where even its `longest`
/// wording fits on one, else two. It depends on the width alone, so nothing below
/// moves as the words change.
#[must_use]
pub fn status_rows(ui: &egui::Ui, style: &egui::TextStyle, longest: &str, width: f32) -> usize {
    let text = ui.painter().layout_no_wrap(
        longest.to_string(),
        style.resolve(ui.style()),
        Color32::WHITE,
    );
    if text.size().x <= width { 1 } else { 2 }
}

/// Paint in `slot` the first of `wordings` (fullest first) that reads whole in
/// `rows` wrapped lines; the fullest wording shows on hover.
pub fn status_text(
    ui: &mut egui::Ui,
    slot: Rect,
    wordings: &[String],
    style: &egui::TextStyle,
    color: Color32,
    rows: usize,
) {
    let font = style.resolve(ui.style());
    let lay = |text: &String| {
        let mut job =
            egui::text::LayoutJob::simple(text.clone(), font.clone(), color, slot.width());
        job.wrap.max_rows = rows;
        ui.painter().layout_job(job)
    };
    let mut shown = (String::new(), lay(&String::new()));
    for w in wordings {
        shown = (w.clone(), lay(w));
        if !shown.1.elided {
            break;
        }
    }
    let (text, galley) = shown;
    let spare = (slot.height() - rows as f32 * ui.text_style_height(style)).max(0.0);
    ui.painter()
        .galley(slot.min + vec2(0.0, spare / 2.0), galley, color);
    let resp = ui.interact(
        slot,
        ui.scope_id().with(("status_text", style)),
        Sense::hover(),
    );
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text.clone()));
    if let Some(full) = wordings.first().filter(|f| **f != text) {
        resp.on_hover_text(full);
    }
}

/// The progress row under the status line: how far the sweep playing now is,
/// `(fraction, words, mic peak dBFS)`. "42% · 5 s left in this sweep · about 14 s
/// left in this round".
#[must_use]
pub fn sweep_progress_row(
    status: Option<&crate::spots::SpotStatus>,
    measuring: bool,
) -> (f64, String, Option<f64>) {
    let Some(s) = status.filter(|_| measuring) else {
        return (0.0, "No sweep playing".to_string(), None);
    };
    if s.countdown_s.is_some() {
        return (
            0.0,
            "Sweep starts after the countdown".to_string(),
            s.mic_peak_dbfs,
        );
    }
    match s.sweep_left_s {
        Some(left) if s.freq_hz.is_some() => {
            let mut words = format!(
                "Sweep {:.0}% · {} left in this sweep",
                (s.sweep_progress * 100.0).clamp(0.0, 100.0),
                seconds_words(left)
            );
            if s.spot_left_s > left + 0.5 {
                words.push_str(&format!(
                    " · about {} left in this round",
                    seconds_words(s.spot_left_s)
                ));
            }
            (s.sweep_progress.clamp(0.0, 1.0), words, s.mic_peak_dbfs)
        }
        _ if s.target.is_empty() => (0.0, "Getting ready…".to_string(), s.mic_peak_dbfs),
        _ => (0.0, "Between sweeps".to_string(), s.mic_peak_dbfs),
    }
}

/// "5 s", "1 min 10 s".
#[must_use]
pub fn seconds_words(s: f64) -> String {
    let s = s.max(0.0).ceil() as u64;
    if s >= 60 {
        format!("{} min {} s", s / 60, s % 60)
    } else {
        format!("{s} s")
    }
}

/// How loud the mic hears the sound, in plain words: "quiet", "good", "too loud".
#[must_use]
pub fn mic_words(peak_dbfs: Option<f64>) -> &'static str {
    match peak_dbfs {
        None => "—",
        Some(db) if db > -6.0 => "too loud",
        Some(db) if db < -50.0 => "quiet",
        Some(_) => "good",
    }
}

/// A small mic level meter: "Mic", a bar (silence to the loudest the mic takes) and
/// a plain word. Warns in colour near the top (close to distorting).
pub fn mic_meter(ui: &mut egui::Ui, tokens: &Tokens, peak_dbfs: Option<f64>, width: f32) {
    let words = mic_words(peak_dbfs).to_string();
    ui.allocate_ui_with_layout(
        vec2(width, 20.0),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.add_sized(
                vec2(56.0, 16.0),
                egui::Label::new(
                    RichText::new(words)
                        .text_style(egui::TextStyle::Small)
                        .color(tokens.text_muted),
                ),
            );
            let bar_w = (width - 56.0 - 30.0 - 16.0).max(20.0);
            let (rect, _) = ui.allocate_exact_size(vec2(bar_w, 8.0), Sense::hover());
            ui.painter().rect_filled(rect, 3.0, tokens.surface_input);
            if let Some(db) = peak_dbfs {
                let frac = ((db + 60.0) / 60.0).clamp(0.0, 1.0) as f32;
                let fill = Rect::from_min_size(rect.min, vec2(rect.width() * frac, rect.height()));
                let color = if db > -6.0 { tokens.warn } else { tokens.ok };
                ui.painter().rect_filled(fill, 3.0, color);
            }
            ui.label(
                RichText::new("Mic")
                    .text_style(egui::TextStyle::Small)
                    .color(tokens.text_muted),
            );
        },
    );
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
