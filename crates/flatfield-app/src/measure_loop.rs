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
//! band in the correction range is steady ([`flatfield_dsp::stopping`]).

use crate::plot::{MeasuredCurve, auto_y_bounds};
use crate::review::{
    Decisions, build_channel_measurements, compute_solve_until, lower_thread_priority,
};
use crate::spots::{Dot, SpeakerCurve, SpotMeasurement, TargetDots, speaker_name};
use crate::theme::{SPACE_SM, Tokens};
use egui::{Color32, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, vec2};
use flatfield_audio::measure::{analyze_batch, batch_tail_samples, play_takes};
use flatfield_audio::spot::{
    FIRST_TAIL_LATENCY_S, MAX_DROPOUT_RETAKES, Phase, SpotChannel, SpotEvent, SpotRequest,
    TOGETHER_LABEL, is_dropout, measure_spot,
};
use flatfield_audio::{
    AudioError, Backend, CaptureProgress, MeasureError, MeasureRequest, MeasureResult,
    PlayRecordRequest, SweepFilter,
};
use flatfield_cal::Calibration;
use flatfield_dsp::correction::Correction;
use flatfield_dsp::deconv::Ir;
use flatfield_dsp::refine::{remove, through};
use flatfield_dsp::repeats::{CombineConfig, TakeReport, Verdict, combine_played, played_level_db};
use flatfield_dsp::stopping::{self, Next, STEADY_DB};
use flatfield_dsp::sweep::Sweep;
use flatfield_dsp::timing::{RefParams, StimulusPlan, TimingError};
use flatfield_session::{PlayedCorrection, PlayedFilter};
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
    /// Target at this spot, dB at `(log10 Hz, dB)`.
    pub target: Vec<[f64; 2]>,
    /// The estimate played through a correction, read as a measurement is: after a
    /// round, the correction it played (beside `through`); after a solve, the one the
    /// next round plays.
    pub predicted: Option<MeasuredCurve>,
    /// The latest round as measured through the correction (from round 2), until the
    /// next solve changes the correction.
    pub through: Option<MeasuredCurve>,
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
}

impl LoopView {
    /// "14 of 18 bands steady".
    #[must_use]
    pub fn steady_line(&self) -> String {
        if self.bands.is_empty() {
            return String::new();
        }
        format!(
            "{} of {} bands steady",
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
    let sweep = Sweep::new(base.preset.params(fs, amp));
    let mut rp = RefParams::default_at(fs);
    rp.amplitude = amp;
    let plan = StimulusPlan::new(1, 0, 0, &sweep, &rp, base.tail_s);
    let mut seg = vec![0.0; plan.end_ref_pos - plan.sweep_pos];
    let n = sweep.signal.len().min(seg.len());
    seg[..n].copy_from_slice(&sweep.signal[..n]);
    f.apply(fs, &mut seg);
    let peak = seg.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    if peak > amp && peak > 0.0 {
        amp / peak * (1.0 - 1e-9)
    } else {
        1.0
    }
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

/// Spot `n` of `spots`: 1/3-octave bands inside every speaker's correction range.
fn bands_in_range(solved: &crate::review::SolvedReview) -> Vec<f64> {
    let all = stopping::band_centres(50.0, 20_000.0);
    all.into_iter()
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
}

/// One sweep recorded, kept until its round is complete: (label, outputs, result,
/// correction played).
type Pending = (String, Vec<usize>, MeasureResult, Option<PlayedCorrection>);

/// Times one sweep is taken again when a noise hides its timing chirp (or its end),
/// before the spot ends.
pub const MAX_TIMING_RETAKES: usize = 2;

/// Plain words when a noise hid a sweep's timing chirp and it is taken again.
const TIMING_RETAKE: &str = "A noise covered a timing chirp, so that sweep is measured again.";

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
    req: &LoopRequest,
    ch: &SpotChannel,
    filter: Option<&SweepFilter>,
    delay_s: f64,
    beeps: bool,
    extra_s: f64,
    events: &Sender<SpotEvent>,
) -> Result<MeasureResult, MeasureError> {
    let mut sr = SpotRequest::new(req.base.clone(), vec![ch.clone()]);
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

/// Play the sweep on every speaker at once (one stimulus on every output) through
/// `filter` (`None`: the plain sweep).
fn play_together(
    backend: &dyn Backend,
    req: &LoopRequest,
    filter: Option<&SweepFilter>,
    round: usize,
    events: &Sender<SpotEvent>,
) -> Result<MeasureResult, MeasureError> {
    let mut r = req.base.clone();
    let primary = req.channels[0].index;
    r.output_channel = primary;
    r.ref_channel = primary;
    r.sweep_filter = filter.cloned();
    let also: Vec<usize> = req.channels[1..].iter().map(|c| c.index).collect();
    let fs = f64::from(r.sample_rate);
    let p = r.preset.params(fs, 1.0);
    let tail = batch_tail_samples(&r);
    let mut dropouts = 0;
    let send = |phase: Phase, peak: Option<f64>, left_s: f64| {
        let _ = events.send(SpotEvent {
            target: TOGETHER_LABEL.into(),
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
                target: TOGETHER_LABEL.into(),
                repeat: round,
                of: round,
                phase,
                input_peak_dbfs: Some(20.0 * peak.max(1e-12).log10()),
                overall: 0.0,
                total_remaining_s: (plan.len.saturating_sub(pos) + tail) as f64 / fs,
            });
        }));
        match play_takes(backend, r.clone(), &also, 1, Some(progress)) {
            Ok(batch) => {
                send(Phase::Analyzing, None, 0.0);
                return analyze_batch(&batch, &r)
                    .into_iter()
                    .next()
                    .unwrap_or(Err(MeasureError::Stopped));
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

/// Run `take` again while it fails on a timing error (a noise over the timing chirp),
/// up to [`MAX_TIMING_RETAKES`] times; `take` gets the attempt number (0 first).
fn with_timing_retakes(
    req: &LoopRequest,
    sh: &Shared<'_>,
    mut take: impl FnMut(usize) -> Result<MeasureResult, MeasureError>,
) -> Result<MeasureResult, MeasureError> {
    let mut attempt = 0;
    loop {
        match take(attempt) {
            Err(e)
                if is_timing(&e) && attempt < MAX_TIMING_RETAKES && !req.base.stop.is_stopped() =>
            {
                attempt += 1;
                sh.update(|v| v.notes.push(TIMING_RETAKE.to_string()));
            }
            r => return r,
        }
    }
}

/// Solve on a thread of its own, waiting with Stop checked every 10 ms: Stop is
/// answered at once, and the solver, which checks the same flag inside its
/// iterations, ends within milliseconds.
fn solve_stoppable(
    req: &LoopRequest,
    channels: Vec<flatfield_dsp::target::ChannelMeasurements>,
) -> Result<crate::review::SolvedReview, MeasureError> {
    let (tx, rx) = mpsc::channel();
    let decisions = req.decisions.clone();
    let stop = req.base.stop.clone();
    std::thread::Builder::new()
        .name("loop-solve".into())
        .spawn(move || {
            lower_thread_priority();
            let solved = compute_solve_until(&decisions, &channels, &|| stop.is_stopped());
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

/// Measure one spot until it is steady. Runs on a worker thread; `view` is what the
/// screen draws, `events` the live sweep status. Takes reach `req.record` a round at a
/// time, once every sweep of that round is in.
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
    let sh = Shared { view, ctx };
    let cal = req.cal.as_ref();
    let stopped = || req.base.stop.is_stopped();
    let mut labels: Vec<String> = req.channels.iter().map(|c| c.label.clone()).collect();
    let both = req.channels.len() > 1;
    if both {
        labels.push(TOGETHER_LABEL.to_string());
    }
    let sweep_s = sweep_seconds(&req.base);
    let mut takes: Vec<Vec<Take>> = labels.iter().map(|_| Vec::new()).collect();
    let mut correction: Option<Correction> = None;
    let mut bands: Vec<f64> = Vec::new();
    // Each chart's target at this spot, as the last solve set it.
    let mut targets: Vec<Vec<[f64; 2]>> = labels.iter().map(|_| Vec::new()).collect();
    let mut last: Option<SpotMeasurement> = None;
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

        // Every sweep of the round: each speaker, then all together.
        let mut pending: Vec<Pending> = Vec::new();
        let mut new: Vec<Take> = Vec::new();
        let n_targets = labels.len();
        let mut swept = || -> Result<(), MeasureError> {
            for (i, ch) in req.channels.iter().enumerate() {
                let f = filters.as_ref().map(|f| &f[i]);
                let extra = (n_targets - i - 1) as f64 * sweep_s;
                let m = with_timing_retakes(req, &sh, |attempt| {
                    let first = round == 1 && i == 0 && attempt == 0;
                    let delay = if first { req.countdown_s } else { 0.0 };
                    play_channel(backend, req, ch, f, delay, first, extra, events)
                })?;
                pending.push((
                    ch.label.clone(),
                    vec![ch.index],
                    m.clone(),
                    f.map(|f| played(&req.base, f)),
                ));
                new.push(take_of(&req.base, &m, f));
                if stopped() {
                    return Err(MeasureError::Stopped);
                }
            }
            if both {
                let m = with_timing_retakes(req, &sh, |_| {
                    play_together(backend, req, together.as_ref(), round, events)
                })?;
                pending.push((
                    TOGETHER_LABEL.to_string(),
                    req.channels.iter().map(|c| c.index).collect(),
                    m.clone(),
                    together.as_ref().map(|f| played(&req.base, f)),
                ));
                new.push(take_of(&req.base, &m, together.as_ref()));
            }
            Ok(())
        };
        match swept() {
            Ok(()) => {}
            // A noise kept hiding a timing chirp: the rounds already complete stand.
            Err(e) if is_timing(&e) => {
                let Some(m) = last.take() else { return Err(e) };
                let done = round - 1;
                sh.update(|v| {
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
        if let Some((rec, _)) = &req.record {
            for (label, out, m, p) in &pending {
                rec(label, out, round, m, p.clone());
            }
        }
        if stopped() {
            return Err(MeasureError::Stopped);
        }

        // Combine every round, judge each round, check the bands.
        sh.update(|v| v.work = Work::Combining { rounds: round });
        let cfg = CombineConfig {
            want: 1,
            ..CombineConfig::default()
        };
        let mut curves = Vec::new();
        let mut dots = Vec::new();
        let mut band_rounds: Vec<Vec<Vec<f64>>> = Vec::new();
        let mut charts = Vec::new();
        let mut spoiled_notes = Vec::new();
        let mut notes = Vec::new();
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
            let per_round: Vec<MeasuredCurve> = irs
                .iter()
                .map(|ir| MeasuredCurve::from_ir(ir, None))
                .collect();
            band_rounds.push(
                per_round
                    .iter()
                    .zip(&comb.takes)
                    .filter(|(_, k)| k.verdict == Verdict::Kept)
                    .map(|(c, _)| stopping::band_levels(&c.freqs_hz, &c.uncalibrated_db, &bands))
                    .collect(),
            );
            let steady = MeasuredCurve::from_ir(&comb.ir, cal);
            let mut chart = Chart {
                label: label.clone(),
                // With one round the latest sweep is the estimate: drawn once, not twice.
                latest: (irs.len() > 1)
                    .then(|| irs.last().map(|ir| MeasuredCurve::from_ir(ir, cal)))
                    .flatten(),
                steady: Some(steady.clone()),
                target: targets[li].clone(),
                ..Chart::default()
            };
            // The latest round a noise did not spoil, through the correction it played.
            let latest_good = t
                .iter()
                .zip(&comb.takes)
                .rev()
                .find(|(k, r)| r.verdict == Verdict::Kept && k.through.is_some())
                .and_then(|(k, _)| k.through.as_ref());
            if let Some((th, f)) = latest_good {
                // Shapes, not levels: the correction's overall level (preamp and trim)
                // is left out of both lines, as Review's plot does, so they compare
                // with the target.
                let pred = MeasuredCurve::from_ir(&through(&comb.ir, &f.filters, 0.0), cal);
                let meas = MeasuredCurve::from_ir(&through(th, &[], -f.gain_db), cal);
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
                chart.predicted = Some(pred);
                chart.through = Some(meas);
            }
            curves.push(SpeakerCurve {
                label: label.clone(),
                curve: steady,
                ir: Some(Arc::new(comb.ir)),
            });
            charts.push(chart);
        }
        let measurement = SpotMeasurement {
            curves,
            targets: dots.clone(),
        };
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
        let more = decision == Next::Continue;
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
                _ => format!(
                    "Steady after {round} rounds: every band agrees to within {STEADY_DB} dB."
                ),
            });
        }
        sh.update(|v| {
            v.rounds = round;
            v.charts.clone_from(&charts);
            v.bands.clone_from(&bands);
            v.steady = steady;
            v.dots = dots;
            v.notes = notes;
        });
        if !more {
            sh.update(|v| v.work = Work::Idle);
            return Ok(measurement);
        }
        if stopped() {
            return Err(MeasureError::Stopped);
        }

        // Solve again with everything measured so far.
        let estimates: Vec<Option<Arc<Ir>>> =
            measurement.curves.iter().map(|c| c.ir.clone()).collect();
        let mut spots = req.spots.clone();
        if let Some(s) = spots.get_mut(req.spot) {
            *s = Some(measurement.clone());
        }
        last = Some(measurement);
        let channels = build_channel_measurements(&spots, &req.weights, cal);
        let n_spots = spots.iter().flatten().count();
        sh.update(|v| {
            v.work = Work::Solving {
                speakers: channels.len(),
                spots: n_spots,
            };
        });
        let s = solve_stoppable(req, channels)?;
        let corr = s.primary.correction.clone();
        bands = bands_in_range(&s);
        let filters =
            corr.shared.len() + corr.channels.iter().map(|c| c.filters.len()).sum::<usize>();
        // The charts show the next round's correction: the target from this solve and
        // each estimate played through the correction the next round plays. The last
        // capture through the old correction no longer pairs with that line, so it goes
        // until the next round brings one through the new correction.
        let prior = req.spots[..req.spot].iter().filter(|m| m.is_some()).count();
        set_targets(&mut charts, &s, prior, cal);
        for (slot, chart) in targets.iter_mut().zip(&charts) {
            slot.clone_from(&chart.target);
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
            chart.predicted = Some(MeasuredCurve::from_ir(&through(ir, &f.filters, 0.0), cal));
            chart.through = None;
        }
        sh.update(|v| {
            v.charts.clone_from(&charts);
            v.correction = Some(corr.clone());
            v.filters = filters;
            v.bands.clone_from(&bands);
            if v.steady.len() != bands.len() {
                v.steady = vec![false; bands.len()];
            }
        });
        correction = Some(corr);
    }
}

/// One round's take of a sweep played through `f` (`None`: plain).
fn take_of(base: &MeasureRequest, m: &MeasureResult, f: Option<&SweepFilter>) -> Take {
    match f {
        Some(f) => Take {
            raw: remove(&m.ir, &f.filters, f.gain_db),
            level_db: played_level_db(
                &f.filters,
                played(base, f).gain_db,
                m.ir.fs,
                CombineConfig::default().band_hz,
            ),
            through: Some((m.ir.clone(), f.clone())),
        },
        None => Take {
            raw: m.ir.clone(),
            level_db: 0.0,
            through: None,
        },
    }
}

/// Each chart's target at this spot from `s`, dB at `(log10 Hz, dB)`: the estimate
/// minus its deviation from target. `prior` is how many spots were measured before.
fn set_targets(
    charts: &mut [Chart],
    s: &crate::review::SolvedReview,
    prior: usize,
    cal: Option<&Calibration>,
) {
    for (chart, reg) in charts.iter_mut().zip(&s.regions) {
        if let (Some(st), Some(dev)) = (&chart.steady, reg.deviation_db.get(prior)) {
            chart.target = s
                .freqs
                .iter()
                .enumerate()
                .filter(|(i, _)| reg.in_range[*i])
                .map(|(i, &f)| {
                    let k = st
                        .freqs_hz
                        .partition_point(|&g| g < f)
                        .min(st.freqs_hz.len() - 1);
                    let at = cal.map_or(st.uncalibrated_db[k], |c| {
                        c.apply_db(st.freqs_hz[k], st.uncalibrated_db[k])
                    });
                    [f.log10(), at - dev[i]]
                })
                .collect();
        }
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
        Work::Idle => String::new(),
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
    "Spot 8 of 8 · round 6 · All speakers together · analysing the sweep";

/// The longest progress line [`progress_wordings`] starts from.
pub const LONGEST_PROGRESS: &str = "Sweep 100% · 10 s left in this sweep · about 5 min 59 s left in \
     this round · 5 rounds done · 22 of 22 bands steady · correction: 99 adjustments";

/// The progress line, fullest wording first: the sweep playing now, the rounds
/// done, the bands steady, the size of the correction. Shorter wordings drop the
/// correction's size, then say the times in fewer words.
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
    let short = sweep
        .replace(" left in this sweep", " left")
        .replace(" left in this round", " left in round");
    let join = |first: &str, rest: &[String]| {
        std::iter::once(first)
            .chain(rest.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" · ")
    };
    let mut full = facts.clone();
    if view.filters > 0 {
        full.push(format!(
            "correction: {} adjustment{}",
            view.filters,
            if view.filters == 1 { "" } else { "s" }
        ));
    }
    vec![
        join(sweep, &full),
        join(sweep, &facts),
        join(&short, &facts),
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

fn x_of(rect: Rect, f: f64) -> f32 {
    let (lo, hi) = (50f64.log10(), 20_000f64.log10());
    rect.left() + ((f.log10() - lo) / (hi - lo)).clamp(0.0, 1.0) as f32 * rect.width()
}

fn polyline(c: &MeasuredCurve, rect: Rect, y: &impl Fn(f64) -> f32) -> Vec<Pos2> {
    c.points
        .iter()
        .map(|p| Pos2::new(x_of(rect, 10f64.powf(p.x)), y(p.y)))
        .collect()
}

/// The legend shared by every chart: (name, colour, width, dashed).
#[must_use]
pub fn legend(tokens: &Tokens) -> [(&'static str, Color32, f32, bool); 5] {
    [
        (
            "Latest sweep",
            tokens.data_measured.gamma_multiply(0.6),
            1.0,
            false,
        ),
        ("Estimate so far", tokens.text, 2.5, false),
        ("Target", tokens.data_target, 1.5, true),
        (
            "Predicted with correction",
            tokens.data_predicted,
            2.0,
            false,
        ),
        ("Measured with correction", tokens.data_verified, 1.5, false),
    ]
}

/// The legend entries for lines some chart draws now, in [`legend`] order.
#[must_use]
pub fn legend_shown(tokens: &Tokens, view: &LoopView) -> Vec<(&'static str, Color32, f32, bool)> {
    let any = |f: fn(&Chart) -> bool| view.charts.iter().any(f);
    let drawn = [
        any(|c| c.latest.is_some()),
        any(|c| c.steady.is_some()),
        any(|c| c.target.len() > 1),
        any(|c| c.predicted.is_some()),
        any(|c| c.through.is_some()),
    ];
    legend(tokens)
        .into_iter()
        .zip(drawn)
        .filter_map(|(e, d)| d.then_some(e))
        .collect()
}

/// The chart key: the lines some chart draws now, and the readiness cells. One row
/// where the whole key fits; on a narrower window it wraps by whole entries into a
/// slot of three lines. The slot's height depends on the width alone, so nothing
/// below moves as lines appear. Returns whether it is the wrapped kind.
pub fn draw_key(ui: &mut egui::Ui, tokens: &Tokens, view: &LoopView) -> bool {
    const STEADY: &str = "Band steady";
    const LINE_SW: f32 = 18.0;
    const CELL_SW: f32 = 10.0;
    let font = egui::TextStyle::Small.resolve(ui.style());
    let inner = ui.spacing().item_spacing.x;
    let gap = inner + SPACE_SM;
    let width = ui.available_width();
    let entry_w = |ui: &egui::Ui, swatch: f32, name: &str| {
        let text = ui
            .painter()
            .layout_no_wrap(name.to_string(), font.clone(), tokens.text);
        swatch + inner + text.size().x
    };
    let all = legend(tokens);
    let full = all.iter().map(|e| entry_w(ui, LINE_SW, e.0)).sum::<f32>()
        + entry_w(ui, CELL_SW, STEADY)
        + gap * all.len() as f32;
    let small_h = ui.text_style_height(&egui::TextStyle::Small);
    let wrapped = full > width;
    let (line_h, height) = if wrapped {
        (small_h, KEY_WRAPPED_LINES * small_h)
    } else {
        let h = ui.spacing().interact_size.y;
        (h, h)
    };
    let (slot, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());

    let mut entries: Vec<(&str, f32, Option<KeyLine>)> = legend_shown(tokens, view)
        .into_iter()
        .map(|(name, color, w, dashed)| (name, LINE_SW, Some((w, color, dashed))))
        .collect();
    if !view.bands.is_empty() {
        entries.push((STEADY, CELL_SW, None));
    }
    let mut at = slot.min;
    for (name, swatch, line) in entries {
        let w = entry_w(ui, swatch, name);
        if at.x > slot.left() && at.x + w > slot.right() {
            at = Pos2::new(slot.left(), at.y + line_h);
        }
        let mut entry = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(Rect::from_min_size(at, vec2(w, line_h)))
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let (sw, _) = entry.allocate_exact_size(vec2(swatch, 10.0), Sense::hover());
        match line {
            Some((width, color, true)) => entry.painter().extend(egui::Shape::dashed_line(
                &[sw.left_center(), sw.right_center()],
                Stroke::new(width, color),
                4.0,
                3.0,
            )),
            Some((width, color, false)) => {
                entry.painter().line_segment(
                    [sw.left_center(), sw.right_center()],
                    Stroke::new(width, color),
                );
            }
            None => {
                entry.painter().rect_filled(sw, 2.0, tokens.accent);
            }
        }
        entry.add(
            egui::Label::new(
                RichText::new(name)
                    .text_style(egui::TextStyle::Small)
                    .color(tokens.text),
            )
            .extend(),
        );
        at.x += w + gap;
    }
    wrapped
}

/// A key entry's line sample: (width, colour, dashed).
type KeyLine = (f32, Color32, bool);

/// Lines reserved for the chart key where it does not fit on one.
const KEY_WRAPPED_LINES: f32 = 3.0;

/// One speaker's chart in `rect`: curves above, a readiness strip (one cell per band,
/// filled when steady) along the bottom. Painted directly: no layout, no allocation
/// beyond the polylines.
pub fn draw_chart(
    ui: &egui::Ui,
    tokens: &Tokens,
    rect: Rect,
    title: &str,
    chart: &Chart,
    view: &LoopView,
) {
    let p = ui.painter_at(rect);
    p.rect_filled(rect, 6.0, tokens.surface_card);
    p.rect_stroke(
        rect,
        6.0,
        Stroke::new(1.0, tokens.border),
        StrokeKind::Inside,
    );
    let title_h = 20.0;
    let strip_h = 10.0;
    let axis_h = 14.0;
    let left_w = 30.0;
    // A name too long even in its short form ends in "…", never sliced at the edge.
    let mut job = egui::text::LayoutJob::simple_singleline(
        title.to_string(),
        egui::FontId::proportional(CHART_TITLE_SIZE),
        tokens.text,
    );
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width() - CHART_TITLE_INSET);
    p.galley(
        rect.left_top() + vec2(10.0, 4.0),
        p.layout_job(job),
        tokens.text,
    );
    let plot = Rect::from_min_max(
        rect.left_top() + vec2(left_w, title_h + 4.0),
        rect.right_bottom() - vec2(10.0, strip_h + axis_h + 8.0),
    );
    if plot.height() < 10.0 || plot.width() < 10.0 {
        return;
    }
    let curves = [
        &chart.steady,
        &chart.latest,
        &chart.predicted,
        &chart.through,
    ];
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for c in curves.iter().copied().flatten() {
        for pt in &c.points {
            lo = lo.min(pt.y);
            hi = hi.max(pt.y);
        }
    }
    let (y0, y1) = auto_y_bounds(lo, hi);
    let y =
        |db: f64| plot.bottom() - ((db - y0) / (y1 - y0)).clamp(-0.05, 1.05) as f32 * plot.height();
    let grid = Stroke::new(1.0, tokens.border);
    let small = egui::FontId::proportional(10.0);
    for f in [100.0, 1_000.0, 10_000.0] {
        let x = x_of(plot, f);
        p.line_segment(
            [Pos2::new(x, plot.top()), Pos2::new(x, plot.bottom())],
            grid,
        );
        p.text(
            Pos2::new(x, plot.bottom() + 2.0),
            egui::Align2::CENTER_TOP,
            if f >= 1_000.0 {
                format!("{}k", f / 1_000.0)
            } else {
                format!("{f}")
            },
            small.clone(),
            tokens.text_muted,
        );
    }
    let mut db = (y0 / 10.0).ceil() * 10.0;
    while db <= y1 {
        let yy = y(db);
        p.line_segment(
            [Pos2::new(plot.left(), yy), Pos2::new(plot.right(), yy)],
            grid,
        );
        p.text(
            Pos2::new(plot.left() - 4.0, yy),
            egui::Align2::RIGHT_CENTER,
            format!("{db:.0}"),
            small.clone(),
            tokens.text_muted,
        );
        db += 10.0;
    }
    let lg = legend(tokens);
    let clip = p.with_clip_rect(plot);
    if let Some(c) = &chart.latest {
        clip.add(egui::Shape::line(
            polyline(c, plot, &y),
            Stroke::new(lg[0].2, lg[0].1),
        ));
    }
    if chart.target.len() > 1 {
        let pts: Vec<Pos2> = chart
            .target
            .iter()
            .map(|[x, d]| Pos2::new(x_of(plot, 10f64.powf(*x)), y(*d)))
            .collect();
        clip.extend(egui::Shape::dashed_line(
            &pts,
            Stroke::new(lg[2].2, lg[2].1),
            6.0,
            4.0,
        ));
    }
    if let Some(c) = &chart.through {
        clip.add(egui::Shape::line(
            polyline(c, plot, &y),
            Stroke::new(lg[4].2, lg[4].1),
        ));
    }
    if let Some(c) = &chart.predicted {
        clip.add(egui::Shape::line(
            polyline(c, plot, &y),
            Stroke::new(lg[3].2, lg[3].1),
        ));
    }
    if let Some(c) = &chart.steady {
        clip.add(egui::Shape::line(
            polyline(c, plot, &y),
            Stroke::new(lg[1].2, lg[1].1),
        ));
    }
    if chart.steady.is_none() {
        // One line inside the plot: the longest of these that fits, never wrapped
        // over the grid and its numbers.
        let fits = ["Waiting for the first sweep", "No sweep yet", "No data"]
            .into_iter()
            .map(|words| {
                p.layout_no_wrap(
                    words.to_string(),
                    egui::FontId::proportional(12.0),
                    tokens.text_muted,
                )
            })
            .find(|g| g.size().x <= plot.width() - 6.0);
        if let Some(words) = fits {
            let at = Rect::from_center_size(plot.center(), words.size());
            // Backed, so no grid line strikes through it.
            p.rect_filled(at.expand2(vec2(2.0, 1.0)), 2.0, tokens.surface_card);
            p.galley(at.min, words, tokens.text_muted);
        }
    }
    // Readiness strip: one cell per 1/3-octave band at its place on the axis.
    let strip_top = rect.bottom() - strip_h - 6.0;
    let edge = 2f64.powf(1.0 / 6.0);
    for (b, &c) in view.bands.iter().enumerate() {
        let r = Rect::from_min_max(
            Pos2::new(x_of(plot, c / edge) + 1.0, strip_top),
            Pos2::new(x_of(plot, c * edge) - 1.0, strip_top + strip_h),
        );
        if view.steady.get(b).copied().unwrap_or(false) {
            p.rect_filled(r, 2.0, tokens.accent);
        } else {
            p.rect_stroke(r, 2.0, Stroke::new(1.0, tokens.border), StrokeKind::Inside);
        }
    }
}

/// A chart title's text size, and the room the card keeps either side of it.
const CHART_TITLE_SIZE: f32 = 13.0;
const CHART_TITLE_INSET: f32 = 14.0;

/// A speaker's name in few words, for a narrow chart: "Left", "All together".
#[must_use]
pub fn short_speaker_name(label: &str) -> String {
    if label == TOGETHER_LABEL {
        "All together".to_string()
    } else {
        label.to_string()
    }
}

/// Every speaker's chart, side by side when wide (≥ 1100 px), stacked when narrow,
/// filling exactly `size` so nothing below moves as data arrives.
pub fn draw_charts(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    view: &LoopView,
    labels: &[String],
    size: egui::Vec2,
    wide: bool,
) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let n = labels.len().max(1);
    let wide = wide || n == 1;
    let gap = 8.0;
    let slot = if wide {
        vec2((size.x - gap * (n - 1) as f32) / n as f32, size.y)
    } else {
        vec2(size.x, (size.y - gap * (n - 1) as f32) / n as f32)
    };
    // Every chart uses the short names as soon as one full name does not fit.
    let short = labels.iter().any(|l| {
        let name = ui.painter().layout_no_wrap(
            speaker_name(l),
            egui::FontId::proportional(CHART_TITLE_SIZE),
            tokens.text,
        );
        name.size().x > slot.x - CHART_TITLE_INSET
    });
    let empty = Chart::default();
    for (i, label) in labels.iter().enumerate() {
        let step = if wide {
            vec2(i as f32 * (slot.x + gap), 0.0)
        } else {
            vec2(0.0, i as f32 * (slot.y + gap))
        };
        let r = Rect::from_min_size(rect.min + step, slot);
        let chart = view.charts.iter().find(|c| &c.label == label);
        let fallback = Chart {
            label: label.clone(),
            ..empty.clone()
        };
        let title = if short {
            short_speaker_name(label)
        } else {
            speaker_name(label)
        };
        draw_chart(ui, tokens, r, &title, chart.unwrap_or(&fallback), view);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legend_lists_only_lines_some_chart_draws() {
        let tokens = Tokens::dark();
        let curve = MeasuredCurve {
            freqs_hz: vec![100.0, 1000.0],
            uncalibrated_db: vec![0.0, 0.0],
            points: Vec::new(),
            y_min: 0.0,
            y_max: 0.0,
            calibrated: false,
            f_lo: 50.0,
        };
        let names = |view: &LoopView| -> Vec<&'static str> {
            legend_shown(&tokens, view).iter().map(|e| e.0).collect()
        };
        let mut view = LoopView::default();
        assert!(names(&view).is_empty(), "nothing drawn, nothing listed");
        view.charts.push(Chart {
            steady: Some(curve.clone()),
            ..Chart::default()
        });
        assert_eq!(names(&view), ["Estimate so far"]);
        view.charts.push(Chart {
            steady: Some(curve.clone()),
            target: vec![[2.0, 0.0], [3.0, 0.0]],
            predicted: Some(curve),
            ..Chart::default()
        });
        assert_eq!(
            names(&view),
            ["Estimate so far", "Target", "Predicted with correction"]
        );
    }
}
