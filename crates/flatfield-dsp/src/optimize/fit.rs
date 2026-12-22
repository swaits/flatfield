//! The free-parameter fit: every filter's frequency, gain and Q moved so the output's
//! correction lines up with the ideal curve, then with the measurements themselves.
//!
//! Per independent part of the bank ([`Part`]) several candidates are fitted and the one
//! with the lowest cost against the measurements (the exact evaluator, limits held
//! stiffly) is kept, the closest to the ideal curve among any that tie ([`TIE_DB`]):
//!
//! - greedy: each next filter placed on the largest remaining lobe of the difference from
//!   the ideal curve, all fitted together after each;
//! - the output's fixed bank ([`super::layout`]), its gains read off the ideal curve;
//! - the previous solution, if there is one ([`super::solve_from`]);
//! - a seeded global search (`heuropt`, CMA-ES) around the best of those.
//!
//! Each is fitted to the ideal curve by bounded Levenberg–Marquardt (a smooth problem
//! with one clear answer; the measurements' own cost has many near-equal minima between
//! its limits): with soft limits, then stiff ones, last with the limits held on the
//! dense grid. With a previous solution the result is that solution, unchanged, unless
//! the best candidate beats it by more than the repeatability floor: a change in the
//! measurements below what a repeated sweep shows moves nothing at all. Every step is
//! deterministic: the search's seed is fixed and candidates are evaluated by a pure
//! function, in order, so the answer is bit-identical whatever the number of threads.
//!
//! The cost is one pure function over flat precomputed arrays ([`Evaluator::cost`]): no
//! allocation once its scratch has grown, so it can be profiled alone.

use std::sync::OnceLock;

use heuropt::prelude::{
    CmaEs, CmaEsConfig, Evaluation, Objective, ObjectiveSpace, Optimizer, Problem, RealBounds,
};

use super::{Engine, Filt, Kind, LIMIT_SLACK_DB, Owner, REG_GAIN, Region, SOFT, STIFF, Stop};
use crate::biquad::{Biquad, FilterSpec};
use crate::fast_eval::{filter_db_u_exact, gram_weighted_exact, region_cost_u_exact};

/// The sharpest filter the fit may place (a sixth of an octave wide): narrower ones
/// follow one microphone spot's detail, not the speaker.
pub const FIT_Q_MAX: f64 = 8.65;
/// The widest peaking filter the fit may place (about three octaves).
pub const FIT_Q_MIN: f64 = 0.4;
/// Single-precision (`f32`) IIR engines (EasyEffects LSP `APO (DR)`, PipeWire `bq_*`)
/// quantize biquad coefficients and produce quantization noise on sharp low-frequency
/// bands: any peaking filter placed below this frequency, Hz, stays below it with its Q at
/// or under [`LOW_BAND_Q_MAX`]; one placed above stays above, its Q free.
pub const LOW_BAND_HZ: f64 = 40.0;
pub const LOW_BAND_Q_MAX: f64 = 4.0;
/// Candidates whose error against the measurements is within this of the lowest, dB RMS
/// (far under any measured repeatability), are as good: the one closest to the ideal
/// curve is kept.
pub const TIE_DB: f64 = 0.01;
/// Seed of the global search (any fixed number: the result must not depend on a clock).
pub const SEARCH_SEED: u64 = 0x00F1_A7F1_E1D0;
/// The global search's population and generations (CMA-ES).
const SEARCH_POP: usize = 16;
const SEARCH_GENS: usize = 40;
/// One unit of the search's coordinates, per parameter: octaves of frequency, dB of
/// gain, octaves of Q.
const UNIT: [f64; 3] = [0.25, 2.0, 0.5];
/// The search box, in units either side of its start.
const BOX: f64 = 6.0;
/// Levenberg–Marquardt steps, at most: all filters together after each greedy
/// placement, then with soft limits, with stiff ones, and with the limits on the dense
/// grid at the end.
const GREEDY_ITERS: usize = 2;
const CURVE_ITERS: usize = 150;
const POLISH_ITERS: usize = 60;
const DENSE_ITERS: usize = 20;
/// Weight of a point outside the correction range in the fit to the ideal curve
/// (inside: 1).
pub(super) const OUTSIDE_WEIGHT: f64 = 0.1;

/// Structure-of-arrays region moments and limits for SIMD cost evaluation.
struct EvalRegion {
    b: Vec<f64>,
    v: Vec<f64>,
    lo: Vec<f64>,
    hi: Vec<f64>,
}

/// One fit's data, flat: the grid, each region's error moments and limits per point, and
/// which filters each region passes. Parameters are three per filter:
/// `[log2(f0 Hz), gain dB, log2(Q)]`.
pub struct Evaluator {
    fs: f64,
    /// Per point (SoA): `u = e^{−jω} − 1` and `u²` as `u0 = u.re, u1 = u.im, u2 = u².re, u3 = u².im`.
    u0: Vec<f64>,
    u1: Vec<f64>,
    u2: Vec<f64>,
    u3: Vec<f64>,
    /// Per region: SoA `[b, v, lo, hi]` (see [`Region`]).
    regions: Vec<EvalRegion>,
    /// Per region: the filters it passes, and whether it passes every filter `0..kinds.len()`.
    applies: Vec<Vec<usize>>,
    applies_all: Vec<bool>,
    kinds: Vec<Kind>,
    /// `Σ a` over every region and point: the cost of no correction at all.
    base: f64,
    /// `Σ v` over every region and point: the cost over it is a mean squared error, dB².
    weight: f64,
    /// Whose filter arithmetic the cost predicts with.
    engine: Engine,
}

/// A filter's six polynomial sums (see [`super::filt_mag2`]).
type Coef = [f64; 6];

impl Evaluator {
    fn new(freqs: &[f64], fs: f64, regions: &[&Region], fl: &[Filt], who: &[usize]) -> Self {
        let n = freqs.len();
        let (mut u0, mut u1, mut u2, mut u3) = (
            Vec::with_capacity(n),
            Vec::with_capacity(n),
            Vec::with_capacity(n),
            Vec::with_capacity(n),
        );
        for &f in freqs {
            let w = 2.0 * std::f64::consts::PI * f / fs;
            let (r, i) = (-2.0 * (0.5 * w).sin().powi(2), -w.sin());
            u0.push(r);
            u1.push(i);
            u2.push(r * r - i * i);
            u3.push(2.0 * r * i);
        }
        let applies: Vec<Vec<usize>> = who
            .iter()
            .map(|&r| (0..fl.len()).filter(|&k| fl[k].applies(r)).collect())
            .collect();
        let applies_all = applies
            .iter()
            .map(|idx| idx.len() == fl.len() && idx.iter().enumerate().all(|(i, &k)| i == k))
            .collect();
        Evaluator {
            fs,
            u0,
            u1,
            u2,
            u3,
            regions: regions
                .iter()
                .map(|r| EvalRegion {
                    b: r.b.clone(),
                    v: r.v.clone(),
                    lo: r.lo.clone(),
                    hi: r.hi.clone(),
                })
                .collect(),
            applies,
            applies_all,
            kinds: fl.iter().map(|f| f.kind).collect(),
            base: regions.iter().map(|r| r.a.iter().sum::<f64>()).sum(),
            weight: regions.iter().map(|r| r.v.iter().sum::<f64>()).sum(),
            engine: Engine::Textbook,
        }
    }

    /// A made-up fit of `filters` peaking filters on `points` grid points, and a
    /// parameter vector for it: for benchmarks of [`Evaluator::cost`].
    #[must_use]
    pub fn synthetic(filters: usize, points: usize) -> (Self, Vec<f64>) {
        let freqs: Vec<f64> = (0..points)
            .map(|i| 20.0 * 1000f64.powf(i as f64 / points.max(2) as f64))
            .collect();
        let reg = Region {
            a: freqs
                .iter()
                .map(|f| (f.log2().sin() * 4.0).powi(2))
                .collect(),
            b: freqs.iter().map(|f| f.log2().sin() * 4.0).collect(),
            v: vec![1.0; points],
            lo: vec![-12.0; points],
            hi: vec![6.0; points],
        };
        let fl: Vec<Filt> = (0..filters)
            .map(|k| {
                let f0 = 25.0 * 700f64.powf(k as f64 / filters.max(2) as f64);
                super::bank_filt(super::Owner::Shared, Kind::Peak, f0, 2.0, -24.0, 24.0)
            })
            .collect();
        let x = fl
            .iter()
            .enumerate()
            .flat_map(|(k, f)| [f.v[0].log2(), (k % 5) as f64 - 2.0, 1.0])
            .collect();
        (Evaluator::new(&freqs, 48_000.0, &[&reg], &fl, &[0]), x)
    }

    /// Filter `k`'s polynomial sums for parameters `x` (its three), as `engine` computes
    /// its coefficients.
    #[inline]
    fn coef(&self, k: usize, x: &[f64], engine: Engine) -> Coef {
        let (f0, gain_db, q) = (x[0].exp2(), x[1], x[2].exp2());
        let spec = match self.kinds[k] {
            Kind::Peak => FilterSpec::Peaking { f0, q, gain_db },
            Kind::LowShelf => FilterSpec::LowShelf { f0, q, gain_db },
            Kind::HighShelf => FilterSpec::HighShelf { f0, q, gain_db },
        };
        let b = match engine {
            Engine::Textbook => Biquad::new(spec, self.fs),
            Engine::EasyEffects => crate::engine_model::engine_section(spec, self.fs)
                .unwrap_or_else(|_| Biquad::new(spec, self.fs)),
        };
        [
            b.b0 + b.b1 + b.b2,
            b.b1 + 2.0 * b.b2,
            b.b2,
            1.0 + b.a1 + b.a2,
            b.a1 + 2.0 * b.a2,
            b.a2,
        ]
    }

    /// The cost of parameters `x`: over every region and point, the weighted squared
    /// error of the corrected spots against the target plus `pen` times the squared
    /// distance past a limit, plus [`REG_GAIN`] on each gain. `scratch` is reused
    /// between calls (no allocation once it holds one entry per filter).
    pub fn cost(&self, x: &[f64], pen: f64, scratch: &mut Vec<Coef>) -> f64 {
        scratch.clear();
        scratch
            .extend((0..self.kinds.len()).map(|k| self.coef(k, &x[3 * k..3 * k + 3], self.engine)));
        let mut total = self.base;
        let mut sub_stack = [[0.0; 6]; 64];
        let mut sub_heap = Vec::new();
        for ((reg, idx), &all) in self
            .regions
            .iter()
            .zip(&self.applies)
            .zip(&self.applies_all)
        {
            let slice: &[Coef] = if all {
                scratch
            } else if idx.len() <= sub_stack.len() {
                for (j, &k) in idx.iter().enumerate() {
                    sub_stack[j] = scratch[k];
                }
                &sub_stack[..idx.len()]
            } else {
                sub_heap.clear();
                sub_heap.extend(idx.iter().map(|&k| scratch[k]));
                &sub_heap
            };
            region_cost_u_exact(
                &mut total, slice, &self.u0, &self.u1, &self.u2, &self.u3, &reg.b, &reg.v, &reg.lo,
                &reg.hi, pen,
            );
        }
        total + REG_GAIN * x.iter().skip(1).step_by(3).map(|g| g * g).sum::<f64>()
    }

    /// Each region's correction at every point, dB (textbook arithmetic).
    fn curves(&self, x: &[f64]) -> Vec<Vec<f64>> {
        let n = self.u0.len();
        let mut db = vec![0.0; n];
        self.applies
            .iter()
            .map(|idx| {
                let mut c = vec![0.0; n];
                for &k in idx {
                    self.filter_db(k, &x[3 * k..3 * k + 3], &mut db);
                    for (ci, d) in c.iter_mut().zip(&db) {
                        *ci += d;
                    }
                }
                c
            })
            .collect()
    }

    /// How far past a limit the correction sits at its worst point, dB (0 if nowhere).
    fn violation(&self, x: &[f64]) -> f64 {
        let mut worst = 0.0f64;
        for (c, reg) in self.curves(x).iter().zip(&self.regions) {
            for ((&ci, &lo), &hi) in c.iter().zip(&reg.lo).zip(&reg.hi) {
                worst = worst.max(ci - hi).max(lo - ci);
            }
        }
        worst
    }

    /// RMS error of `x` against what this evaluator aims at, dB (no limit penalty).
    fn rms(&self, x: &[f64]) -> f64 {
        (self.cost(x, 0.0, &mut Vec::new()).max(0.0) / self.weight.max(1e-12)).sqrt()
    }

    /// Filter `k`'s dB response at every point, for parameters `x` (its three), using
    /// `engine`'s filter arithmetic.
    fn filter_db_for(&self, k: usize, x: &[f64], engine: Engine, out: &mut [f64]) {
        let c = self.coef(k, x, engine);
        filter_db_u_exact(c, &self.u0, &self.u1, &self.u2, &self.u3, out);
    }

    /// Filter `k`'s dB response at every point, for parameters `x` (its three), by the
    /// textbook arithmetic whatever the engine: the polish differences it for its
    /// Jacobian, and an engine that rounds its coefficients to single precision has no
    /// usable difference at that step (its cost still decides every step taken).
    fn filter_db(&self, k: usize, x: &[f64], out: &mut [f64]) {
        self.filter_db_for(k, x, Engine::Textbook, out);
    }
}

/// Maximum Q allowed for a peaking filter at `f0` Hz: [`LOW_BAND_Q_MAX`] at
/// [`LOW_BAND_HZ`], scaling down linearly with frequency below [`LOW_BAND_HZ`] (to 2.0
/// at 20 Hz) so single-precision (`f32`) biquads keep pole radius away from the unit
/// circle and avoid low-frequency quantization noise.
pub(super) fn low_band_q_max(f0: f64, fs: f64) -> f64 {
    if fs > 96_000.0 {
        LOW_BAND_Q_MAX
    } else {
        (LOW_BAND_Q_MAX * (f0 / LOW_BAND_HZ).powi(2)).clamp(1.5, LOW_BAND_Q_MAX)
    }
}

/// Project `x` onto the low-band Q limit: any peaking filter below [`LOW_BAND_HZ`]
/// keeps `Q <= low_band_q_max(f0, fs)` so single-precision (`f32`) IIR engines avoid biquad
/// quantization noise while still allowing frequencies to cross [`LOW_BAND_HZ`].
fn clamp_low_band_q(kinds: &[Kind], x: &mut [f64], f_lo: f64, fs: f64) {
    if f_lo >= LOW_BAND_HZ {
        return;
    }
    let log_f_lim = LOW_BAND_HZ.log2();
    for (k, &kind) in kinds.iter().enumerate() {
        if kind == Kind::Peak && x[3 * k] < log_f_lim {
            let max_q = low_band_q_max(x[3 * k].exp2(), fs).log2();
            x[3 * k + 2] = x[3 * k + 2].min(max_q);
        }
    }
}
/// Bounded Levenberg–Marquardt on `x` (Marquardt 1963; bounds by projection, a parameter
/// at a bound whose descent points outward held): the Jacobian of each filter's dB
/// response by forward differences (a filter's response depends on its own three
/// parameters alone). Never accepts a step that raises the cost. `None` if stopped.
fn polish(
    ev: &Evaluator,
    x: &mut [f64],
    lo: &[f64],
    hi: &[f64],
    pen: f64,
    iters: usize,
    stop: Stop<'_>,
) -> Option<f64> {
    const H: f64 = 1e-6;
    let (np, n) = (x.len(), ev.u0.len());
    let nf = np / 3;
    let log_f_lim = LOW_BAND_HZ.log2();
    clamp_low_band_q(&ev.kinds, x, 0.0, ev.fs);
    let mut scratch = Vec::with_capacity(nf);
    let mut now = ev.cost(x, pen, &mut scratch);
    let mut lambda = 1e-2;
    let (mut db, mut jac) = (vec![0.0; nf * n], vec![0.0; np * n]);
    let (mut tmp, mut tb_ref, mut hj, mut c) =
        (vec![0.0; n], vec![0.0; n], vec![0.0; n], vec![0.0; n]);
    let (mut hv, mut gv) = (vec![0.0; n], vec![0.0; n]);
    let (mut a, mut grad) = (vec![0.0; np * np], vec![0.0; np]);
    let (mut m, mut rhs) = (vec![0.0; np * np], vec![0.0; np]);
    let (mut step, mut trial) = (vec![0.0; np], vec![0.0; np]);
    let mut held = vec![false; np];
    let region_cols: Vec<Vec<usize>> = ev
        .applies
        .iter()
        .map(|idx| {
            idx.iter()
                .flat_map(|&k| (3 * k..3 * k + 3).filter(|&p| hi[p] > lo[p]))
                .collect()
        })
        .collect();
    for _ in 0..iters {
        if stop() {
            return None;
        }
        for k in 0..nf {
            let xk = [x[3 * k], x[3 * k + 1], x[3 * k + 2]];
            let db_k = &mut db[k * n..(k + 1) * n];
            ev.filter_db_for(k, &xk, ev.engine, db_k);
            let ref_db: &[f64] = if ev.engine == Engine::Textbook {
                db_k
            } else {
                ev.filter_db(k, &xk, &mut tb_ref);
                &tb_ref
            };
            for j in 0..3 {
                let p = 3 * k + j;
                let col = &mut jac[p * n..(p + 1) * n];
                if hi[p] <= lo[p] {
                    col.fill(0.0);
                    continue;
                }
                let mut y = xk;
                y[j] += H;
                ev.filter_db(k, &y, &mut tmp);
                for ((o, t), d) in col.iter_mut().zip(&tmp).zip(ref_db) {
                    *o = (t - d) / H;
                }
            }
        }
        a.fill(0.0);
        grad.fill(0.0);
        for ((reg, idx), cols) in ev.regions.iter().zip(&ev.applies).zip(&region_cols) {
            c.fill(0.0);
            for &k in idx {
                let dk = &db[k * n..(k + 1) * n];
                for i in 0..n {
                    c[i] += dk[i];
                }
            }
            for i in 0..n {
                let ci = c[i];
                let vi = reg.v[i];
                let viol = (ci - reg.hi[i]).max(0.0) + (ci - reg.lo[i]).min(0.0);
                hv[i] = vi + if viol == 0.0 { 0.0 } else { pen };
                gv[i] = reg.b[i] + vi * ci + pen * viol;
            }
            gram_weighted_exact(&jac, cols, &hv, &gv, &mut hj, n, &mut a, &mut grad, np);
        }
        for k in 0..nf {
            let p = 3 * k + 1;
            a[p * np + p] += REG_GAIN;
            grad[p] += REG_GAIN * x[p];
        }
        let eff_hi = |p: usize| -> f64 {
            let k = p / 3;
            if p % 3 == 2 && ev.kinds[k] == Kind::Peak && x[3 * k] < log_f_lim {
                hi[p].min(low_band_q_max(x[3 * k].exp2(), ev.fs).log2())
            } else {
                hi[p]
            }
        };
        for (p, h) in held.iter_mut().enumerate() {
            let ehi = eff_hi(p);
            *h = ehi <= lo[p] || (x[p] <= lo[p] && grad[p] > 0.0) || (x[p] >= ehi && grad[p] < 0.0);
        }
        let mut accepted = None;
        for _ in 0..12 {
            m.copy_from_slice(&a);
            for p in 0..np {
                rhs[p] = -grad[p];
            }
            for p in 0..np {
                if held[p] {
                    for q in 0..np {
                        m[p * np + q] = 0.0;
                        m[q * np + p] = 0.0;
                    }
                    m[p * np + p] = 1.0;
                    rhs[p] = 0.0;
                } else {
                    m[p * np + p] += lambda * (a[p * np + p] + 1e-9);
                }
            }
            if super::cholesky_solve_into(&mut m, &rhs, &mut step, np) {
                for p in 0..np {
                    trial[p] = (x[p] + step[p]).clamp(lo[p], hi[p]);
                }
                clamp_low_band_q(&ev.kinds, &mut trial, 0.0, ev.fs);
                let tc = ev.cost(&trial, pen, &mut scratch);
                if tc < now {
                    accepted = Some(tc);
                    lambda = (lambda / 3.0).max(1e-9);
                    break;
                }
            }
            lambda *= 4.0;
        }
        let Some(tc) = accepted else {
            break;
        };
        let gain = now - tc;
        x.copy_from_slice(&trial);
        now = tc;
        // Under a hundred-thousandth of the cost a step: converged.
        if gain < 1e-5 * now + 1e-10 {
            break;
        }
    }
    Some(now)
}

/// The global search as a `heuropt` problem: decision `z`, parameters
/// `start + z·UNIT` clamped to their bounds.
struct Around<'a> {
    ev: &'a Evaluator,
    start: &'a [f64],
    lo: &'a [f64],
    hi: &'a [f64],
    stop: Stop<'a>,
    stopped: std::sync::atomic::AtomicBool,
}

impl Around<'_> {
    fn params(&self, z: &[f64], out: &mut Vec<f64>) {
        out.clear();
        out.extend(
            (0..z.len())
                .map(|p| (self.start[p] + z[p] * UNIT[p % 3]).clamp(self.lo[p], self.hi[p])),
        );
        clamp_low_band_q(&self.ev.kinds, out, 0.0, self.ev.fs);
    }
}

thread_local! {
    static SCRATCH: std::cell::RefCell<(Vec<f64>, Vec<Coef>)> =
        const { std::cell::RefCell::new((Vec::new(), Vec::new())) };
}

impl Problem for Around<'_> {
    type Decision = Vec<f64>;

    fn objectives(&self) -> ObjectiveSpace {
        ObjectiveSpace::new(vec![Objective::minimize("squared error")])
    }

    fn evaluate(&self, z: &Vec<f64>) -> Evaluation {
        use std::sync::atomic::Ordering;
        // A stopped solve's result is thrown away: answer at once and stop polling `stop`.
        if self.stopped.load(Ordering::Relaxed) {
            return Evaluation::new(vec![f64::MAX]);
        }
        if (self.stop)() {
            self.stopped.store(true, Ordering::Relaxed);
            return Evaluation::new(vec![f64::MAX]);
        }
        SCRATCH.with_borrow_mut(|(x, coef)| {
            self.params(z, x);
            Evaluation::new(vec![self.ev.cost(x, SOFT, coef)])
        })
    }
}

/// CMA-ES around `x` (Hansen & Ostermeier 2001); `x` moves only to a point that costs
/// less.
fn search(ev: &Evaluator, x: &mut [f64], lo: &[f64], hi: &[f64], stop: Stop<'_>) {
    let start = x.to_vec();
    let problem = Around {
        ev,
        start: &start,
        lo,
        hi,
        stop,
        stopped: std::sync::atomic::AtomicBool::new(false),
    };
    let best = CmaEs::new(
        CmaEsConfig {
            population_size: SEARCH_POP,
            generations: SEARCH_GENS,
            initial_sigma: 0.3,
            eigen_decomposition_period: 4,
            initial_mean: Some(vec![0.0; x.len()]),
            seed: SEARCH_SEED,
        },
        RealBounds::new(vec![(-BOX, BOX); x.len()]),
    )
    .run(&problem)
    .best;
    if problem.stopped.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let Some(best) = best else { return };
    let (mut y, mut scratch) = (Vec::new(), Vec::new());
    problem.params(&best.decision, &mut y);
    if ev.cost(&y, SOFT, &mut scratch) < ev.cost(x, SOFT, &mut scratch) {
        x.copy_from_slice(&y);
    }
}

/// The one pool every fit in the process runs on, however many solves run at once: one
/// thread fewer than the machine's cores (fewer still if `RAYON_NUM_THREADS` says so), at
/// a lower priority than the rest of the program (on Linux, nice +10), so whatever draws
/// the screen always runs first. `None` if the pool cannot start (the fit then runs on
/// the caller's thread).
fn pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let asked = std::env::var("RAYON_NUM_THREADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(usize::MAX);
        rayon::ThreadPoolBuilder::new()
            .num_threads(cores.saturating_sub(1).clamp(1, asked))
            .thread_name(|i| format!("flatfield-fit-{i}"))
            .start_handler(|_| lower_priority())
            .build()
            .ok()
    })
    .as_ref()
}

#[cfg(target_os = "linux")]
fn lower_priority() {
    // SAFETY: plain system calls on the calling thread's own id; a failure (which only
    // leaves the priority as it was) is ignored.
    unsafe {
        let tid = libc::gettid();
        libc::setpriority(libc::PRIO_PROCESS, tid as libc::id_t, 10);
    }
}

#[cfg(not(target_os = "linux"))]
fn lower_priority() {}

/// Points between the top of the grid and the Nyquist frequency where the limits hold
/// (and half as many to the octave under the grid, down to near DC).
const GUARD_POINTS: usize = 16;

/// `r` (from the grid's first frequency `first` to its last, `last`) with an unweighted
/// point after its last for each of `guard`: a lift there held to the edge's limit
/// tapered ([`super::outside_hi_db`]), a cut free.
fn guarded(r: &Region, guard: &[f64], first: f64, last: f64) -> Region {
    let ext = |v: &[f64], x: &dyn Fn(f64) -> f64| -> Vec<f64> {
        v.iter()
            .copied()
            .chain(guard.iter().map(|&f| x(f)))
            .collect()
    };
    let end = r.lo.len() - 1;
    Region {
        a: ext(&r.a, &|_| 0.0),
        b: ext(&r.b, &|_| 0.0),
        v: ext(&r.v, &|_| 0.0),
        lo: ext(&r.lo, &|_| f64::NEG_INFINITY),
        hi: ext(&r.hi, &|f| {
            super::outside_hi_db(f, first, last, r.hi[0], r.hi[end])
        }),
    }
}

/// One independent part of a fit: the regions it scores and the filters it moves
/// (indices into the whole bank).
pub(super) struct Part {
    pub regions: Vec<usize>,
    pub filters: Vec<usize>,
    pub f_range: (f64, f64),
}

/// What [`refine`] works on.
pub(super) struct Job<'a> {
    /// The solve's grid; the dense one ([`super::dense_points`]), `on_grid[i]` the dense
    /// index of grid point `i`.
    pub grid: &'a [f64],
    pub dense: &'a [f64],
    pub on_grid: &'a [usize],
    pub fs: f64,
    /// Each channel's error against the measurements and its limits, on the dense grid.
    pub regions: &'a [Region],
    /// Each channel's ideal curve as an aim, on the solve's grid: the squared distance
    /// from it, under the channel's limits.
    pub aims: &'a [Region],
    /// Peaking filters' Qs stay within `q_range` (a shelf's Q is held); gains within each
    /// filter's own bounds; frequencies within each [`Part::f_range`].
    pub q_range: (f64, f64),
    pub engine: Engine,
    /// The previous solution's filters and the repeatability floor, dB RMS: the fit
    /// must beat them by more than the floor to replace them.
    pub previous: Option<(&'a [Filt], f64)>,
}

/// Where a candidate starts: each of the part's filters as `[f0 Hz, gain dB, Q]`, and
/// whether it is placed (one that is not is placed greedily, see [`Fit::fill`]).
#[derive(Clone)]
struct Seed {
    vals: Vec<[f64; 3]>,
    placed: Vec<bool>,
}

impl Seed {
    /// Nothing placed but the shelves, at 0 dB.
    fn greedy(slots: &[Filt]) -> Self {
        Seed {
            vals: slots.iter().map(|f| [f.v[0], 0.0, f.v[2]]).collect(),
            placed: slots.iter().map(|f| f.kind != Kind::Peak).collect(),
        }
    }

    /// The previous solution's filters, each in a free place of its owner and kind;
    /// `None` if they do not fit the bank.
    fn previous(slots: &[Filt], prev: &[Filt]) -> Option<Self> {
        let mut s = Seed {
            vals: slots.iter().map(|f| [f.v[0], 0.0, f.v[2]]).collect(),
            placed: vec![false; slots.len()],
        };
        for p in prev
            .iter()
            .filter(|p| slots.iter().any(|f| f.owner == p.owner))
        {
            let k = (0..slots.len())
                .find(|&k| !s.placed[k] && slots[k].owner == p.owner && slots[k].kind == p.kind)?;
            (s.vals[k], s.placed[k]) = (p.v, true);
        }
        for (placed, f) in s.placed.iter_mut().zip(slots) {
            *placed |= f.kind != Kind::Peak;
        }
        Some(s)
    }

    /// The seed exactly as it is, as parameters (a filter not placed at 0 dB).
    fn params(&self) -> Vec<f64> {
        self.vals
            .iter()
            .zip(&self.placed)
            .flat_map(|(v, &p)| [v[0].log2(), if p { v[1] } else { 0.0 }, v[2].log2()])
            .collect()
    }
}

/// A fitted candidate: its cost on the dense grid against the measurements, limits held
/// stiffly, and its parameters and their bounds.
struct Cand {
    cost: f64,
    x: Vec<f64>,
    lo: Vec<f64>,
    hi: Vec<f64>,
}

/// One part's fit: its filters as the bank holds them, and the three costs.
struct Fit<'a> {
    job: &'a Job<'a>,
    f_range: (f64, f64),
    slots: &'a [Filt],
    /// Distance from the ideal curves, on the solve's grid; and with the limits held on
    /// the dense one.
    aim: Evaluator,
    aim_dense: Evaluator,
    /// Smooth textbook-arithmetic mirrors of `aim` and `aim_dense` when `job.engine`
    /// quantizes coefficients (`Engine::EasyEffects`), so greedy placement and LM do not
    /// stall on `f32` quantization plateaus before the final engine polish.
    aim_smooth: Option<Evaluator>,
    aim_dense_smooth: Option<Evaluator>,
    /// Error against the measurements, on the dense grid: what a candidate is judged by.
    dense: Evaluator,
}

impl Fit<'_> {
    /// The output's fixed bank, each peaking filter's gain read off the ideal curve at
    /// its centre (the mean over the channels it serves; a per-channel trim beside
    /// shared filters starts at 0 dB), less what its neighbours add there.
    fn bank(&self) -> Seed {
        /// Neighbours [`super::OUTPUT_BW_SPACINGS`] spacings wide add about this much.
        const OVERLAP: f64 = 1.8;
        let grid = self.job.grid;
        let shared = self.slots.iter().any(|f| f.owner == Owner::Shared);
        let gain = |k: usize, f: &Filt| -> f64 {
            if f.kind != Kind::Peak || (shared && f.owner != Owner::Shared) {
                return 0.0;
            }
            let i = grid.partition_point(|&g| g < f.v[0]).min(grid.len() - 1);
            let (mut t, mut w) = (0.0, 0.0);
            for (r, reg) in self.aim.regions.iter().enumerate() {
                if self.aim.applies[r].contains(&k) {
                    t -= reg.b[i];
                    w += reg.v[i];
                }
            }
            if w > 0.0 { t / w / OVERLAP } else { 0.0 }
        };
        Seed {
            vals: self
                .slots
                .iter()
                .enumerate()
                .map(|(k, f)| [f.v[0], gain(k, f), f.v[2]])
                .collect(),
            placed: vec![true; self.slots.len()],
        }
    }

    /// Bounds of filter `k`'s parameters (peaking filters allow frequency to move
    /// freely; Q below [`LOW_BAND_HZ`] is capped dynamically by [`clamp_low_band_q`]).
    fn bounds(&self, k: usize, _f0: f64) -> ([f64; 3], [f64; 3]) {
        let s = &self.slots[k];
        let (f_lo, f_hi) = self.f_range;
        let (q_lo, q_hi) = self.job.q_range;
        if s.kind != Kind::Peak {
            let q = s.v[2].log2();
            return ([f_lo.log2(), s.lo[1], q], [f_hi.log2(), s.hi[1], q]);
        }
        let q_lo = q_lo.min(q_hi);
        (
            [f_lo.log2(), s.lo[1], q_lo.log2()],
            [f_hi.log2(), s.hi[1], q_hi.log2()],
        )
    }

    /// `seed` as parameters within their bounds; a filter not placed is held at 0 dB.
    fn start(&self, seed: &Seed) -> (Vec<f64>, Vec<f64>, Vec<f64>) {
        let (mut x, mut lo, mut hi) = (Vec::new(), Vec::new(), Vec::new());
        for (k, (v, &placed)) in seed.vals.iter().zip(&seed.placed).enumerate() {
            let p = [v[0].log2(), v[1], v[2].log2()];
            if placed {
                let (l, h) = self.bounds(k, v[0]);
                x.extend((0..3).map(|j| p[j].clamp(l[j], h[j])));
                lo.extend(l);
                hi.extend(h);
            } else {
                let held = [p[0], 0.0, p[2]];
                x.extend(held);
                lo.extend(held);
                hi.extend(held);
            }
        }
        (x, lo, hi)
    }

    /// Place every filter not yet placed, one at a time: on the lobe (a stretch of one
    /// sign) of the remaining difference from the ideal curve that holds the most squared
    /// error, at its largest point, with that point's gain and the lobe's width; then all
    /// placed filters are fitted together for a few steps. A filter left with nothing to
    /// do stays at 0 dB.
    fn fill(
        &self,
        ev: &Evaluator,
        mut placed: Vec<bool>,
        x: &mut [f64],
        lo: &mut [f64],
        hi: &mut [f64],
        stop: Stop<'_>,
    ) -> Option<()> {
        let grid = self.job.grid;
        let n = grid.len();
        let (f_lo, f_hi) = self.f_range;
        let oct: Vec<f64> = grid.iter().map(|f| f.log2()).collect();
        let width = |i: usize| 0.5 * (oct[(i + 1).min(n - 1)] - oct[i.saturating_sub(1)]);
        for k in 0..self.slots.len() {
            if placed[k] {
                continue;
            }
            if stop() {
                return None;
            }
            let (g_lo, g_hi) = (self.slots[k].lo[1].min(0.0), self.slots[k].hi[1].max(0.0));
            let curves = ev.curves(x);
            // The weighted mean, over the regions this filter passes, of what is left.
            let (mut res, mut w) = (vec![0.0; n], vec![0.0; n]);
            for (r, c) in curves.iter().enumerate() {
                if !ev.applies[r].contains(&k) {
                    continue;
                }
                let reg = &ev.regions[r];
                for i in 0..n {
                    res[i] += -reg.b[i] - reg.v[i] * c[i];
                    w[i] += reg.v[i];
                }
            }
            for i in 0..n {
                let inside = grid[i] >= f_lo && grid[i] <= f_hi && w[i] > 0.0;
                res[i] = if inside {
                    (res[i] / w[i]).clamp(g_lo, g_hi)
                } else {
                    0.0
                };
            }
            // The lobe with the most squared error: (error, from, to).
            let mut best: Option<(f64, usize, usize)> = None;
            let mut i = 0;
            while i < n {
                if res[i] == 0.0 {
                    i += 1;
                    continue;
                }
                let mut j = i;
                while j < n && res[j] * res[i] > 0.0 {
                    j += 1;
                }
                let e: f64 = (i..j).map(|p| w[p] * res[p] * res[p] * width(p)).sum();
                if best.is_none_or(|b| e > b.0) {
                    best = Some((e, i, j));
                }
                i = j;
            }
            let Some((e, a, b)) = best else { break };
            if e < 1e-9 {
                break;
            }
            let top = (a..b)
                .max_by(|&p, &q| res[p].abs().total_cmp(&res[q].abs()))
                .unwrap_or(a);
            let area: f64 = (a..b).map(|p| res[p].abs() * width(p)).sum();
            let bw = (area / res[top].abs()).clamp(0.05, 4.0);
            let (l, h) = self.bounds(k, grid[top]);
            let p = [oct[top], res[top], super::q_of_bw(bw).log2()];
            for j in 0..3 {
                x[3 * k + j] = p[j].clamp(l[j], h[j]);
                lo[3 * k + j] = l[j];
                hi[3 * k + j] = h[j];
            }
            placed[k] = true;
            polish(ev, x, lo, hi, SOFT, GREEDY_ITERS, stop)?;
        }
        Some(())
    }

    /// The candidate grown from `seed`: filled, then fitted to the ideal curve.
    fn run(&self, seed: &Seed, stop: Stop<'_>) -> Option<Cand> {
        let (mut x, mut lo, mut hi) = self.start(seed);
        let smooth = self.aim_smooth.as_ref().unwrap_or(&self.aim);
        self.fill(smooth, seed.placed.clone(), &mut x, &mut lo, &mut hi, stop)?;
        polish(smooth, &mut x, &lo, &hi, SOFT, CURVE_ITERS, stop)?;
        if let (Some(s_aim), Some(s_dense)) = (&self.aim_smooth, &self.aim_dense_smooth) {
            polish(s_aim, &mut x, &lo, &hi, STIFF, POLISH_ITERS, stop)?;
            polish(s_dense, &mut x, &lo, &hi, STIFF, DENSE_ITERS, stop)?;
        }
        self.finish(x, lo, hi, stop)
    }

    /// `x` fitted to the ideal curve with stiff limits: on the solve's grid, then with
    /// the limits held on the dense one.
    fn finish(&self, mut x: Vec<f64>, lo: Vec<f64>, hi: Vec<f64>, stop: Stop<'_>) -> Option<Cand> {
        polish(&self.aim, &mut x, &lo, &hi, STIFF, POLISH_ITERS, stop)?;
        polish(&self.aim_dense, &mut x, &lo, &hi, STIFF, DENSE_ITERS, stop)?;
        Some(self.scored(x, lo, hi))
    }

    fn scored(&self, x: Vec<f64>, lo: Vec<f64>, hi: Vec<f64>) -> Cand {
        Cand {
            cost: self.dense.cost(&x, STIFF, &mut Vec::new()),
            x,
            lo,
            hi,
        }
    }
}

/// Fit every filter of `fl` (frequency, gain, Q), each part on its own (see the module
/// text); `fl` holds the output's bank (its gains are not read) and ends as the fit.
/// Returns, per part, whether the previous solution was kept (its filters are then in
/// `fl` exactly as they were, the bank's other places at 0 dB); `None` if stopped.
pub(super) fn refine(
    job: &Job<'_>,
    fl: &mut [Filt],
    parts: &[Part],
    stop: Stop<'_>,
) -> Option<Vec<bool>> {
    use rayon::prelude::*;
    // Past the top of the grid, up to the output's Nyquist frequency, nothing is
    // measured: the limits of the grid's last point hold there, so no filter stacks a
    // peak the preamp would then have to take off everything else.
    let (first, top) = (job.grid[0], job.grid[job.grid.len() - 1]);
    let mut guard = super::below_grid(first, GUARD_POINTS as f64 / 8.0);
    guard.extend(
        (1..=GUARD_POINTS)
            .map(|k| top * (0.499 * job.fs / top).powf(k as f64 / GUARD_POINTS as f64))
            .filter(|&f| f > top),
    );
    let guarded = |r: &Region| guarded(r, &guard, first, top);
    let trace = std::env::var_os("FLATFIELD_FIT_TRACE").is_some();
    let bank: &[Filt] = fl;
    let one = |part: &Part| -> Option<(Vec<[f64; 3]>, bool)> {
        let started = std::time::Instant::now();
        let slots: Vec<Filt> = part.filters.iter().map(|&k| bank[k]).collect();
        let on_engine = |engine: Engine, f: &[f64], r: Vec<Region>| Evaluator {
            engine,
            ..Evaluator::new(
                &f.iter().chain(&guard).copied().collect::<Vec<_>>(),
                job.fs,
                &r.iter().collect::<Vec<_>>(),
                &slots,
                &part.regions,
            )
        };
        let on = |f: &[f64], r: Vec<Region>| on_engine(job.engine, f, r);
        let each = |f: &dyn Fn(usize) -> Region| -> Vec<Region> {
            part.regions.iter().map(|&r| f(r)).collect()
        };
        // The aim on the dense grid: the curve where the solve's grid has it, the limits
        // everywhere.
        let aim_dense = |r: usize| {
            let (aim, d) = (&job.aims[r], &job.regions[r]);
            let spread = |v: &[f64]| {
                let mut out = vec![0.0; d.lo.len()];
                for (&k, x) in job.on_grid.iter().zip(v) {
                    out[k] = *x;
                }
                out
            };
            let all = Region {
                a: spread(&aim.a),
                b: spread(&aim.b),
                v: spread(&aim.v),
                lo: d.lo.clone(),
                hi: d.hi.clone(),
            };
            guarded(&all)
        };
        let smooth = job.engine != Engine::Textbook;
        let fit = Fit {
            job,
            f_range: part.f_range,
            slots: &slots,
            aim: on(job.grid, each(&|r| guarded(&job.aims[r]))),
            aim_dense: on(job.dense, each(&aim_dense)),
            aim_smooth: smooth
                .then(|| on_engine(Engine::Textbook, job.grid, each(&|r| guarded(&job.aims[r])))),
            aim_dense_smooth: smooth
                .then(|| on_engine(Engine::Textbook, job.dense, each(&aim_dense))),
            dense: on(job.dense, each(&|r| guarded(&job.regions[r]))),
        };
        let previous = job
            .previous
            .and_then(|(p, floor)| Some((Seed::previous(&slots, p)?, floor)));
        let mut seeds = vec![("greedy", Seed::greedy(&slots)), ("bank", fit.bank())];
        seeds.extend(previous.iter().map(|(s, _)| ("previous", s.clone())));
        let mut cands: Vec<Cand> = seeds
            .par_iter()
            .map(|(_, s)| fit.run(s, stop))
            .collect::<Option<_>>()?;
        let mut names: Vec<&str> = seeds.iter().map(|s| s.0).collect();
        // The lowest cost against the measurements; among those within [`TIE_DB`] of
        // it, the one closest to the ideal curve.
        let lowest = |cands: &[Cand]| {
            let err = |c: &Cand| (c.cost.max(0.0) / fit.dense.weight.max(1e-12)).sqrt();
            let best = cands.iter().map(err).fold(f64::INFINITY, f64::min);
            (0..cands.len())
                .filter(|&i| err(&cands[i]) <= best + TIE_DB)
                .min_by(|&a, &b| {
                    fit.aim
                        .rms(&cands[a].x)
                        .total_cmp(&fit.aim.rms(&cands[b].x))
                })
                .unwrap_or(0)
        };
        // The global search, around the best so far.
        let b = &cands[lowest(&cands)];
        let mut y = b.x.clone();
        search(
            fit.aim_smooth.as_ref().unwrap_or(&fit.aim),
            &mut y,
            &b.lo,
            &b.hi,
            stop,
        );
        if y != b.x {
            let c = fit.finish(y, b.lo.clone(), b.hi.clone(), stop)?;
            cands.push(c);
            names.push("search");
        }
        let best = lowest(&cands);
        if trace {
            let all: Vec<String> = names
                .iter()
                .zip(&cands)
                .map(|(n, c)| {
                    format!(
                        "{n} {:.3} ({:.3} from the ideal, cost {:.1})",
                        fit.dense.rms(&c.x),
                        fit.aim.rms(&c.x),
                        c.cost
                    )
                })
                .collect();
            eprintln!(
                "fit, {} filters, dB RMS: {}; kept {}; {:.0} ms",
                slots.len(),
                all.join(", "),
                names[best],
                started.elapsed().as_secs_f64() * 1e3
            );
        }
        let x = cands.swap_remove(best).x;
        // Hysteresis: the previous solution stays, exactly, unless it now passes a limit,
        // violates the low-band Q bound, or the fit is better by more than the repeatability floor.
        if let Some((seed, floor)) = &previous {
            let was = seed.params();
            let (before, after) = (fit.dense.rms(&was), fit.dense.rms(&x));
            let within = fit.dense.violation(&was) <= LIMIT_SLACK_DB + floor;
            let low_ok = seed
                .vals
                .iter()
                .zip(&seed.placed)
                .zip(&slots)
                .all(|((v, &pl), s)| {
                    !pl || s.kind != Kind::Peak
                        || v[0] >= LOW_BAND_HZ
                        || v[2] <= low_band_q_max(v[0], job.fs) + 1e-6
                });
            if trace {
                eprintln!(
                    "fit: previous {before:.3} dB RMS, new {after:.3}, floor {floor:.3}, \
                     previous within limits: {within}"
                );
            }
            if within && low_ok && before - after <= *floor {
                let vals = seed.vals.iter().zip(&seed.placed);
                return Some((
                    vals.map(|(v, &p)| [v[0], if p { v[1] } else { 0.0 }, v[2]])
                        .collect(),
                    true,
                ));
            }
        }
        if stop() {
            return None;
        }
        Some((
            x.chunks(3)
                .map(|p| [p[0].exp2(), p[1], p[2].exp2()])
                .collect(),
            false,
        ))
    };
    let run = || -> Vec<Option<(Vec<[f64; 3]>, bool)>> { parts.par_iter().map(one).collect() };
    let fitted = match pool() {
        Some(p) => p.install(run),
        None => run(),
    };
    let mut kept = Vec::with_capacity(parts.len());
    for (part, values) in parts.iter().zip(fitted) {
        let (values, same) = values?;
        for (&k, v) in part.filters.iter().zip(values) {
            fl[k].v = v;
        }
        kept.push(same);
    }
    (!stop()).then_some(kept)
}

/// Evaluations per second of [`Evaluator::cost`] on a made-up fit of 32 filters on 480
/// points: on one thread, and on the fit's own threads together.
#[must_use]
pub fn evals_per_second() -> (f64, f64) {
    use rayon::prelude::*;
    const N: usize = 4_000;
    let (ev, x) = Evaluator::synthetic(32, 480);
    let batch = |n: usize| {
        let mut scratch = Vec::new();
        (0..n).map(|_| ev.cost(&x, SOFT, &mut scratch)).sum::<f64>()
    };
    let t = std::time::Instant::now();
    std::hint::black_box(batch(N));
    let single = N as f64 / t.elapsed().as_secs_f64();
    let Some(p) = pool() else {
        return (single, single);
    };
    let threads = p.current_num_threads();
    let t = std::time::Instant::now();
    p.install(|| (0..threads).into_par_iter().map(|_| batch(N)).sum::<f64>());
    (single, (threads * N) as f64 / t.elapsed().as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rayon::prelude::*;
    use std::collections::HashSet;
    use std::sync::Mutex;

    /// Two solves at once share the one pool: together they never run on more threads
    /// than it has, and none of them is a caller's thread.
    #[test]
    fn concurrent_fits_share_one_pool() {
        let p = pool().expect("the fit's pool starts");
        let size = p.current_num_threads();
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        assert!(size <= cores.saturating_sub(1).max(1), "{size} of {cores}");
        let seen: Mutex<HashSet<std::thread::ThreadId>> = Mutex::new(HashSet::new());
        let (ev, x) = Evaluator::synthetic(32, 480);
        let work = || {
            assert!(std::ptr::eq(pool().expect("pool"), p), "a second pool");
            p.install(|| {
                (0..400).into_par_iter().for_each(|_| {
                    seen.lock().unwrap().insert(std::thread::current().id());
                    std::hint::black_box(ev.cost(&x, SOFT, &mut Vec::new()));
                });
            });
        };
        let callers: Vec<std::thread::ThreadId> = std::thread::scope(|s| {
            let hs = [
                s.spawn(|| (work(), std::thread::current().id()).1),
                s.spawn(|| (work(), std::thread::current().id()).1),
            ];
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let seen = seen.into_inner().unwrap();
        assert!(
            seen.len() <= size,
            "{} threads on a pool of {size}",
            seen.len()
        );
        assert!(
            callers.iter().all(|c| !seen.contains(c)),
            "a fit ran on its caller's thread"
        );
    }
}
