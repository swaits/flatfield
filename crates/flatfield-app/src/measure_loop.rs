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
use crate::theme::Tokens;
use egui::{Color32, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, vec2};
use flatfield_audio::measure::{analyze_batch, play_takes};
use flatfield_audio::spot::{
    MAX_DROPOUT_RETAKES, Phase, SpotChannel, SpotEvent, SpotRequest, TOGETHER_LABEL, TakeObserver,
    is_dropout, measure_spot,
};
use flatfield_audio::{
    AudioError, Backend, CaptureProgress, MeasureError, MeasureRequest, MeasureResult, SweepFilter,
};
use flatfield_cal::Calibration;
use flatfield_dsp::correction::Correction;
use flatfield_dsp::deconv::Ir;
use flatfield_dsp::refine::{remove, through};
use flatfield_dsp::repeats::{CombineConfig, TakeReport, Verdict, combine};
use flatfield_dsp::stopping::{self, Next, STEADY_DB};
use flatfield_dsp::sweep::Sweep;
use flatfield_dsp::timing::{RefParams, StimulusPlan};
use flatfield_session::{PlayedCorrection, PlayedFilter};
use std::sync::mpsc::Sender;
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

/// Per round and speaker: one raw sample and the through-correction capture.
struct Take {
    raw: Ir,
    through: Option<Ir>,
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

/// Play the Both sweep once through `filter` (one stimulus on every output).
fn play_together(
    backend: &dyn Backend,
    req: &LoopRequest,
    filter: &SweepFilter,
    round: usize,
    events: &Sender<SpotEvent>,
) -> Result<MeasureResult, MeasureError> {
    let mut r = req.base.clone();
    let primary = req.channels[0].index;
    r.output_channel = primary;
    r.ref_channel = primary;
    r.sweep_filter = Some(filter.clone());
    let also: Vec<usize> = req.channels[1..].iter().map(|c| c.index).collect();
    let fs = f64::from(r.sample_rate);
    let p = r.preset.params(fs, 1.0);
    let mut dropouts = 0;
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
                total_remaining_s: 0.0,
            });
        }));
        match play_takes(backend, r.clone(), &also, 1, Some(progress)) {
            Ok(batch) => {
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

/// Measure one spot until it is steady. Runs on a worker thread; `view` is what the
/// screen draws, `events` the live sweep status.
///
/// # Errors
///
/// A measuring error, or [`MeasureError::Stopped`] when Stop was pressed.
pub fn run_spot(
    backend: &dyn Backend,
    req: &LoopRequest,
    view: &Mutex<LoopView>,
    events: &Sender<SpotEvent>,
    ctx: &egui::Context,
) -> Result<SpotMeasurement, MeasureError> {
    let sh = Shared { view, ctx };
    let cal = req.cal.as_ref();
    let mut labels: Vec<String> = req.channels.iter().map(|c| c.label.clone()).collect();
    if req.channels.len() > 1 {
        labels.push(TOGETHER_LABEL.to_string());
    }
    let mut takes: Vec<Vec<Take>> = labels.iter().map(|_| Vec::new()).collect();
    let mut correction: Option<Correction> = None;
    let mut bands: Vec<f64> = Vec::new();
    let mut solved: Option<crate::review::SolvedReview> = None;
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
        sh.update(|v| v.work = Work::Sweeping);
        let filters = correction.as_ref().map(|c| sweep_filters(c, &req.channels));
        let mut sr = SpotRequest::new(req.base.clone(), req.channels.clone());
        sr.repeats = 1;
        sr.max_retakes = 0;
        sr.start_delay_s = if round == 1 { req.countdown_s } else { 0.0 };
        sr.countdown_beeps = round == 1;
        sr.together = round == 1;
        sr.sweep_filters.clone_from(&filters);
        if let Some((rec, _)) = &req.record {
            let rec = Arc::clone(rec);
            let base = req.base.clone();
            let chans = req.channels.clone();
            let fl = filters.clone();
            sr.observer = Some(TakeObserver {
                on_take: Arc::new(
                    move |label: &str, out: &[usize], _k: usize, res: &MeasureResult| {
                        let f = chans
                            .iter()
                            .position(|c| c.label == label)
                            .and_then(|i| fl.as_ref().map(|f| played(&base, &f[i])));
                        rec(label, out, round, res, f);
                    },
                ),
                on_verdicts: Arc::new(|_: &str, _: &[TakeReport]| {}),
            });
        }
        let res = measure_spot(backend, &sr, events)?;
        for (i, t) in res.channels.iter().chain(res.together.as_ref()).enumerate() {
            let Some(m) = t.takes.first() else { continue };
            let slot = labels.iter().position(|l| *l == t.label).unwrap_or(i);
            let take = match filters.as_ref().and_then(|f| f.get(slot)) {
                Some(f) => Take {
                    raw: remove(&m.ir, &f.filters, f.gain_db),
                    through: Some(m.ir.clone()),
                },
                None => Take {
                    raw: m.ir.clone(),
                    through: None,
                },
            };
            takes[slot].push(take);
        }
        if round > 1
            && req.channels.len() > 1
            && let Some(c) = &correction
        {
            if req.base.stop.is_stopped() {
                return Err(MeasureError::Stopped);
            }
            let f = together_filter(c);
            let m = play_together(backend, req, &f, round, events)?;
            if let Some((rec, _)) = &req.record {
                let out: Vec<usize> = req.channels.iter().map(|c| c.index).collect();
                rec(TOGETHER_LABEL, &out, round, &m, Some(played(&req.base, &f)));
            }
            takes[labels.len() - 1].push(Take {
                raw: remove(&m.ir, &f.filters, f.gain_db),
                through: Some(m.ir),
            });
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
        let mut notes = Vec::new();
        for (li, label) in labels.iter().enumerate() {
            let t = &takes[li];
            if t.is_empty() {
                continue;
            }
            let irs: Vec<Ir> = t.iter().map(|k| k.raw.clone()).collect();
            let comb = combine(&irs, &cfg);
            if let Some((_, rv)) = &req.record {
                rv(label, &comb.takes);
            }
            for (r, k) in comb.takes.iter().enumerate() {
                if matches!(k.verdict, Verdict::Spoiled { .. }) {
                    notes.push(format!(
                        "{} speaker, round {}: a noise spoiled the sweep, so it is left out and \
                         another round is measured.",
                        speaker_name(label),
                        r + 1
                    ));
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
                ..Chart::default()
            };
            let last = t.last().expect("a round");
            if let (Some(th), Some(c)) = (&last.through, &correction) {
                let f = if *label == TOGETHER_LABEL {
                    together_filter(c)
                } else {
                    sweep_filters(c, &req.channels)[li].clone()
                };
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
                    notes.push(format!(
                        "{} speaker, around {}: {:.1} dB {} than predicted with the correction \
                         on. It does not behave linearly there (it may compress, distort or \
                         rattle), so Flatfield measures it as it really plays.",
                        speaker_name(label),
                        hz_words(hz),
                        d.abs(),
                        if d < 0.0 { "quieter" } else { "louder" }
                    ));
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
        // Target at this spot, from the last solve.
        let prior = req.spots[..req.spot].iter().filter(|m| m.is_some()).count();
        if let Some(s) = &solved {
            set_targets(&mut charts, s, prior, cal);
        }
        if decision != Next::Continue {
            let unsteady: Vec<String> = bands
                .iter()
                .zip(&steady)
                .filter(|(_, s)| !**s)
                .map(|(&b, _)| hz_words(b))
                .collect();
            notes.push(match decision {
                Next::GaveUp if !unsteady.is_empty() => format!(
                    "Stopped after {round} rounds: {} still varied by more than {STEADY_DB} dB \
                     between rounds (noise in the room, or the mic moved). The median keeps \
                     the estimate sound; those bands are just less certain.",
                    unsteady.join(", ")
                ),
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
        if decision != Next::Continue {
            sh.update(|v| v.work = Work::Idle);
            return Ok(measurement);
        }
        if req.base.stop.is_stopped() {
            return Err(MeasureError::Stopped);
        }

        // Solve again with everything measured so far.
        let estimates: Vec<Option<Arc<Ir>>> =
            measurement.curves.iter().map(|c| c.ir.clone()).collect();
        let mut spots = req.spots.clone();
        if let Some(s) = spots.get_mut(req.spot) {
            *s = Some(measurement);
        }
        let channels = build_channel_measurements(&spots, &req.weights, cal);
        let n_spots = spots.iter().flatten().count();
        sh.update(|v| {
            v.work = Work::Solving {
                speakers: channels.len(),
                spots: n_spots,
            };
        });
        // Stop ends the solve inside its iterations (within milliseconds), not after it.
        let s = std::thread::scope(|sc| {
            sc.spawn(|| {
                lower_thread_priority();
                compute_solve_until(&req.decisions, &channels, &|| req.base.stop.is_stopped())
            })
            .join()
        })
        .ok()
        .flatten()
        .ok_or(MeasureError::Stopped)?;
        let corr = s.primary.correction.clone();
        bands = bands_in_range(&s);
        let filters =
            corr.shared.len() + corr.channels.iter().map(|c| c.filters.len()).sum::<usize>();
        // The charts show the next round's correction: the target from this solve and
        // each estimate played through the correction the next round plays. The last
        // capture through the old correction no longer pairs with that line, so it goes
        // until the next round brings one through the new correction.
        set_targets(&mut charts, &s, prior, cal);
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
        solved = Some(s);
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

/// The live status line: what is happening now, in real terms.
#[must_use]
pub fn status_line(view: &LoopView, sweep: Option<(&str, Option<f64>)>, spot: &str) -> String {
    let round = view.rounds + 1;
    match &view.work {
        Work::Idle => String::new(),
        Work::Sweeping => match sweep {
            Some((target, Some(hz))) => format!(
                "{spot} · round {round} · {} · sweep {}",
                speaker_name(target),
                hz_words(hz)
            ),
            Some((target, None)) => format!(
                "{spot} · round {round} · {} · timing chirp",
                speaker_name(target)
            ),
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

/// A small mic level meter: "Mic", a bar from −60 to 0 dBFS, and the number.
/// Warns in colour above −6 dBFS (near clipping).
pub fn mic_meter(ui: &mut egui::Ui, tokens: &Tokens, peak_dbfs: Option<f64>, width: f32) {
    let words = peak_dbfs.map_or_else(
        || "—".to_string(),
        |db| format!("{:.0} dBFS", db.max(-99.0)),
    );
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

/// One speaker's chart in `rect`: curves above, a readiness strip (one cell per band,
/// filled when steady) along the bottom. Painted directly: no layout, no allocation
/// beyond the polylines.
pub fn draw_chart(ui: &egui::Ui, tokens: &Tokens, rect: Rect, chart: &Chart, view: &LoopView) {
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
    p.text(
        rect.left_top() + vec2(10.0, 4.0),
        egui::Align2::LEFT_TOP,
        speaker_name(&chart.label),
        egui::FontId::proportional(13.0),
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
        p.text(
            plot.center(),
            egui::Align2::CENTER_CENTER,
            "Waiting for the first sweep",
            egui::FontId::proportional(12.0),
            tokens.text_muted,
        );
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
    let empty = Chart::default();
    for (i, label) in labels.iter().enumerate() {
        let r = if wide {
            let w = (size.x - gap * (n - 1) as f32) / n as f32;
            Rect::from_min_size(rect.min + vec2(i as f32 * (w + gap), 0.0), vec2(w, size.y))
        } else {
            let h = (size.y - gap * (n - 1) as f32) / n as f32;
            Rect::from_min_size(rect.min + vec2(0.0, i as f32 * (h + gap)), vec2(size.x, h))
        };
        let chart = view.charts.iter().find(|c| &c.label == label);
        let fallback = Chart {
            label: label.clone(),
            ..empty.clone()
        };
        draw_chart(ui, tokens, r, chart.unwrap_or(&fallback), view);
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
