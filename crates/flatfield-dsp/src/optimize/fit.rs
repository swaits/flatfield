//! The free-parameter fit: every filter's frequency, gain and Q moved to minimize the
//! error of the predicted corrected output against the house curve.
//!
//! [`super::solve_gains`] solves gains on a fixed bank; that is the seed. From it,
//! [`refine`] runs a bounded Levenberg–Marquardt polish, optionally a seeded global search
//! (`heuropt`; off by default, see [`Search`]) around the polished point, and a last
//! polish on the dense grid, never ending above the seed's cost. Every step is deterministic: the
//! search's seed is fixed and candidates are evaluated by a pure function, in order, so
//! the answer is bit-identical whatever the number of threads.
//!
//! The cost is one pure function over flat precomputed arrays ([`Evaluator::cost`]): no
//! allocation once its scratch has grown, so it can be profiled alone.

use std::sync::OnceLock;

use heuropt::prelude::{
    CmaEs, CmaEsConfig, DifferentialEvolution, DifferentialEvolutionConfig, Evaluation, IpopCmaEs,
    IpopCmaEsConfig, Objective, ObjectiveSpace, Optimizer, Problem, RealBounds,
};

use super::{Engine, Filt, Kind, REG_GAIN, Region, SOFT, STIFF, Stop};
use crate::biquad::{Biquad, FilterSpec};

/// The sharpest filter the fit may place (a sixth of an octave wide): narrower ones
/// follow one microphone spot's detail, not the speaker.
pub const FIT_Q_MAX: f64 = 8.65;
/// The widest peaking filter the fit may place (about three octaves).
pub const FIT_Q_MIN: f64 = 0.4;
/// How far a filter may move from its place in the bank, octaves, and its Q from the
/// bank's (as a factor): within these the fit moves continuously with the data (the
/// closed measure loop gets that from a warm start instead, [`super::solve_from`]).
/// Off by default; `FLATFIELD_FIT_BOUNDED` (a diagnostic) applies both and the pull of
/// [`HOME`], to measure what they cost.
pub const REACH_OCT: f64 = 1.0 / 3.0;
pub const REACH_Q: f64 = 2.0;
/// EasyEffects rounds very low, sharp bells by level (20 Hz at Q 12: ±0.1 dB): a filter
/// that can sit below this frequency, Hz, keeps its Q at or under [`LOW_BAND_Q_MAX`].
pub const LOW_BAND_HZ: f64 = 40.0;
pub const LOW_BAND_Q_MAX: f64 = 4.0;
/// The pull of each filter's frequency and Q back to its place in the bank, per squared
/// [`UNIT`] moved, against a squared dB error of weight 1 per point: without it a filter
/// doing little drifts freely, and the fit jumps between equally good layouts when the
/// data move by hundredths of a dB.
pub const HOME: f64 = 3.0;
/// The tie-break's weight on each point's squared lift, against a squared dB error of
/// weight 1: among fits as close to the curve, the one needing the smallest preamp.
pub const TIE_LIFT: f64 = 0.01;
/// ...taken only if it costs no more than this of RMS error, dB (far under any
/// measured repeatability).
pub const TIE_FLOOR_DB: f64 = 0.05;
/// Seed of the global search (any fixed number: the result must not depend on a clock).
pub const SEARCH_SEED: u64 = 0x00F1_A7F1_E1D0;
/// The global search's population and generations (CMA-ES).
const SEARCH_POP: usize = 32;
const SEARCH_GENS: usize = 120;
/// One unit of the search's coordinates, per parameter: octaves of frequency, dB of
/// gain, octaves of Q.
const UNIT: [f64; 3] = [0.25, 2.0, 0.5];
/// The search box, in units either side of its start.
const BOX: f64 = 6.0;
/// Levenberg–Marquardt steps: on the solve grid before and after the search, and on the
/// dense grid at the end.
const POLISH_ITERS: usize = 60;
const DENSE_ITERS: usize = 40;
/// A warm start's polish: this many steps at most. (Steps at a fixed damping, taken
/// without comparing costs, were tried for a smoother map: against the stiff limit
/// penalty they diverged on one channel of the jitter fixture, so each step is still
/// accepted only if it lowers the cost; `polish`'s `damp` is left for that experiment.)
const WARM_ITERS: usize = 6;

/// Which global search runs between the two polishes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Search {
    /// Polish only.
    None,
    CmaEs,
    IpopCmaEs,
    DifferentialEvolution,
}

impl Search {
    /// Polish only, unless `FLATFIELD_FIT_SEARCH` (a diagnostic, for comparing the
    /// algorithms on one recording) names a search: `cma`, `ipop`, `de`. On the owner's
    /// session of 2026-12-07 CMA-ES ended within 4 % of the polish-only cost either way
    /// (better on two of four fits, worse on two) at ten to twenty times the time.
    fn chosen() -> Self {
        match std::env::var("FLATFIELD_FIT_SEARCH").as_deref() {
            Ok("cma") => Search::CmaEs,
            Ok("ipop") => Search::IpopCmaEs,
            Ok("de") => Search::DifferentialEvolution,
            _ => Search::None,
        }
    }
}

/// One fit's data, flat: the grid, each region's error moments and limits per point, and
/// which filters each region passes. Parameters are three per filter:
/// `[log2(f0 Hz), gain dB, log2(Q)]`.
pub struct Evaluator {
    fs: f64,
    /// Per point: `u = e^{−jω} − 1` and `u²`, as `[u.re, u.im, u².re, u².im]`.
    u: Vec<[f64; 4]>,
    /// Per region, per point: `[b, v, lo, hi]` (see [`Region`]).
    regions: Vec<Vec<[f64; 4]>>,
    /// Per region: the filters it passes.
    applies: Vec<Vec<usize>>,
    kinds: Vec<Kind>,
    /// `Σ a` over every region and point: the cost of no correction at all.
    base: f64,
    /// `Σ v` over every region and point: the cost over it is a mean squared error, dB².
    weight: f64,
    /// Whose filter arithmetic the cost predicts with.
    engine: Engine,
    /// Weight of the squared lift (correction above 0 dB) at every point: the tie-break
    /// toward the smallest preamp ([`TIE_LIFT`]), 0 otherwise.
    lift: f64,
    /// Each filter's place in the bank (its parameters at the seed), or empty: every
    /// frequency and Q is pulled back to it with weight [`HOME`] per squared [`UNIT`].
    home: Vec<f64>,
}

/// A filter's six polynomial sums (see [`super::filt_mag2`]).
type Coef = [f64; 6];

impl Evaluator {
    fn new(freqs: &[f64], fs: f64, regions: &[&Region], fl: &[Filt], who: &[usize]) -> Self {
        let u = freqs
            .iter()
            .map(|&f| {
                let w = 2.0 * std::f64::consts::PI * f / fs;
                let (r, i) = (-2.0 * (0.5 * w).sin().powi(2), -w.sin());
                [r, i, r * r - i * i, 2.0 * r * i]
            })
            .collect();
        Evaluator {
            fs,
            u,
            regions: regions
                .iter()
                .map(|r| {
                    (0..freqs.len())
                        .map(|i| [r.b[i], r.v[i], r.lo[i], r.hi[i]])
                        .collect()
                })
                .collect(),
            applies: who
                .iter()
                .map(|&r| (0..fl.len()).filter(|&k| fl[k].applies(r)).collect())
                .collect(),
            kinds: fl.iter().map(|f| f.kind).collect(),
            base: regions.iter().map(|r| r.a.iter().sum::<f64>()).sum(),
            weight: regions.iter().map(|r| r.v.iter().sum::<f64>()).sum(),
            engine: Engine::Textbook,
            lift: 0.0,
            home: Vec::new(),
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
        for (pts, idx) in self.regions.iter().zip(&self.applies) {
            for (p, u) in pts.iter().zip(&self.u) {
                let (mut num, mut den) = (1.0f64, 1.0f64);
                for &k in idx {
                    let c = &scratch[k];
                    let (nr, ni) = (c[0] + c[1] * u[0] + c[2] * u[2], c[1] * u[1] + c[2] * u[3]);
                    let (dr, di) = (c[3] + c[4] * u[0] + c[5] * u[2], c[4] * u[1] + c[5] * u[3]);
                    num *= nr * nr + ni * ni;
                    den *= dr * dr + di * di;
                }
                let c = 10.0 * (num / den).log10();
                let [b, v, lo, hi] = *p;
                let viol = (c - hi).max(0.0) + (c - lo).min(0.0);
                let up = c.max(0.0);
                total += (2.0 * b + v * c) * c + pen * viol * viol + self.lift * up * up;
            }
        }
        total
            + REG_GAIN * x.iter().skip(1).step_by(3).map(|g| g * g).sum::<f64>()
            + (0..self.home.len())
                .filter(|p| p % 3 != 1)
                .map(|p| HOME * ((x[p] - self.home[p]) / UNIT[p % 3]).powi(2))
                .sum::<f64>()
    }

    /// The largest correction at any point of any region, dB (0 if none lifts).
    fn peak(&self, x: &[f64]) -> f64 {
        let n = self.u.len();
        let (mut db, mut peak) = (vec![0.0; n], 0.0f64);
        for idx in &self.applies {
            let mut c = vec![0.0; n];
            for &k in idx {
                self.filter_db(k, &x[3 * k..3 * k + 3], &mut db);
                for (ci, d) in c.iter_mut().zip(&db) {
                    *ci += d;
                }
            }
            peak = c.iter().copied().fold(peak, f64::max);
        }
        peak
    }

    /// Filter `k`'s dB response at every point, for parameters `x` (its three), by the
    /// textbook arithmetic whatever the engine: the polish differences it for its
    /// Jacobian, and an engine that rounds its coefficients to single precision has no
    /// usable difference at that step (its cost still decides every step taken).
    fn filter_db(&self, k: usize, x: &[f64], out: &mut [f64]) {
        let c = self.coef(k, x, Engine::Textbook);
        for (o, u) in out.iter_mut().zip(&self.u) {
            let (nr, ni) = (c[0] + c[1] * u[0] + c[2] * u[2], c[1] * u[1] + c[2] * u[3]);
            let (dr, di) = (c[3] + c[4] * u[0] + c[5] * u[2], c[4] * u[1] + c[5] * u[3]);
            *o = 10.0 * ((nr * nr + ni * ni) / (dr * dr + di * di)).log10();
        }
    }
}

/// Bounded Levenberg–Marquardt on `x` (Marquardt 1963; bounds by projection, a parameter
/// at a bound whose descent points outward held): the Jacobian of each filter's dB
/// response by forward differences (a filter's response depends on its own three
/// parameters alone). Never accepts a step that raises the cost. With `damp`, instead,
/// exactly `iters` steps at that fixed damping, each taken as it is: no step is chosen
/// by comparing costs, so the result moves smoothly with the data (a warm start's
/// polish). `None` if stopped.
#[allow(clippy::too_many_arguments)]
fn polish(
    ev: &Evaluator,
    x: &mut [f64],
    lo: &[f64],
    hi: &[f64],
    pen: f64,
    iters: usize,
    damp: Option<f64>,
    stop: Stop<'_>,
) -> Option<f64> {
    const H: f64 = 1e-6;
    let (np, n) = (x.len(), ev.u.len());
    let nf = np / 3;
    let mut scratch = Vec::new();
    let mut now = ev.cost(x, pen, &mut scratch);
    let mut lambda = damp.unwrap_or(1e-2);
    let (mut db, mut jac) = (vec![0.0; nf * n], vec![0.0; np * n]);
    let (mut tmp, mut hj, mut c) = (vec![0.0; n], vec![0.0; n], vec![0.0; n]);
    let (mut hv, mut gv) = (vec![0.0; n], vec![0.0; n]);
    let (mut a, mut grad) = (vec![0.0; np * np], vec![0.0; np]);
    for _ in 0..iters {
        if stop() {
            return None;
        }
        for k in 0..nf {
            let xk = [x[3 * k], x[3 * k + 1], x[3 * k + 2]];
            ev.filter_db(k, &xk, &mut db[k * n..(k + 1) * n]);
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
                for ((o, t), d) in col.iter_mut().zip(&tmp).zip(&db[k * n..(k + 1) * n]) {
                    *o = (t - d) / H;
                }
            }
        }
        a.fill(0.0);
        grad.fill(0.0);
        for (pts, idx) in ev.regions.iter().zip(&ev.applies) {
            c.fill(0.0);
            for &k in idx {
                for (ci, d) in c.iter_mut().zip(&db[k * n..(k + 1) * n]) {
                    *ci += d;
                }
            }
            for i in 0..n {
                let [b, v, l, h] = pts[i];
                let viol = (c[i] - h).max(0.0) + (c[i] - l).min(0.0);
                let up = c[i].max(0.0);
                hv[i] =
                    v + if viol == 0.0 { 0.0 } else { pen } + if up > 0.0 { ev.lift } else { 0.0 };
                gv[i] = b + v * c[i] + pen * viol + ev.lift * up;
            }
            let cols: Vec<usize> = idx
                .iter()
                .flat_map(|&k| (3 * k..3 * k + 3).filter(|&p| hi[p] > lo[p]))
                .collect();
            for (q, &p) in cols.iter().enumerate() {
                let jp = &jac[p * n..(p + 1) * n];
                grad[p] += super::dot4(jp, &gv);
                for ((o, j), h) in hj.iter_mut().zip(jp).zip(&hv) {
                    *o = j * h;
                }
                for &m in &cols[q..] {
                    let v = super::dot4(&hj, &jac[m * n..(m + 1) * n]);
                    a[p * np + m] += v;
                    if m != p {
                        a[m * np + p] += v;
                    }
                }
            }
        }
        for k in 0..nf {
            let p = 3 * k + 1;
            a[p * np + p] += REG_GAIN;
            grad[p] += REG_GAIN * x[p];
        }
        for p in (0..ev.home.len()).filter(|p| p % 3 != 1) {
            let w = HOME / (UNIT[p % 3] * UNIT[p % 3]);
            a[p * np + p] += w;
            grad[p] += w * (x[p] - ev.home[p]);
        }
        let held: Vec<bool> = (0..np)
            .map(|p| {
                hi[p] <= lo[p]
                    || (x[p] <= lo[p] && grad[p] > 0.0)
                    || (x[p] >= hi[p] && grad[p] < 0.0)
            })
            .collect();
        let mut accepted = None;
        for _ in 0..12 {
            let mut m = a.clone();
            let mut rhs: Vec<f64> = grad.iter().map(|g| -g).collect();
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
            if let Some(step) = super::cholesky_solve(&mut m, &rhs, np) {
                // A fixed-damping step moves no parameter further than a quarter of its
                // [`UNIT`]: a filter doing little has almost no curvature, and its
                // undamped step would throw it across the band.
                let reach = |p: usize| {
                    if damp.is_some() {
                        0.25 * UNIT[p % 3]
                    } else {
                        f64::INFINITY
                    }
                };
                let trial: Vec<f64> = (0..np)
                    .map(|p| (x[p] + step[p].clamp(-reach(p), reach(p))).clamp(lo[p], hi[p]))
                    .collect();
                let tc = ev.cost(&trial, pen, &mut scratch);
                if tc < now || damp.is_some() {
                    accepted = Some((trial, tc));
                    if damp.is_none() {
                        lambda = (lambda / 3.0).max(1e-9);
                    }
                    break;
                }
            }
            if damp.is_some() {
                break;
            }
            lambda *= 4.0;
        }
        let Some((trial, tc)) = accepted else {
            break;
        };
        let gain = now - tc;
        x.copy_from_slice(&trial);
        now = tc;
        if damp.is_none() && gain < 1e-7 * (1.0 + now) {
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
}

impl Around<'_> {
    fn params(&self, z: &[f64], out: &mut Vec<f64>) {
        out.clear();
        out.extend(
            (0..z.len())
                .map(|p| (self.start[p] + z[p] * UNIT[p % 3]).clamp(self.lo[p], self.hi[p])),
        );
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
        // A stopped solve's result is thrown away: answer at once.
        if (self.stop)() {
            return Evaluation::new(vec![f64::MAX]);
        }
        SCRATCH.with_borrow_mut(|(x, coef)| {
            self.params(z, x);
            Evaluation::new(vec![self.ev.cost(x, SOFT, coef)])
        })
    }
}

/// Run `algo` around `x`; `x` moves only to a point that costs less.
fn search(ev: &Evaluator, x: &mut [f64], lo: &[f64], hi: &[f64], algo: Search, stop: Stop<'_>) {
    let start = x.to_vec();
    let problem = Around {
        ev,
        start: &start,
        lo,
        hi,
        stop,
    };
    let bounds = RealBounds::new(vec![(-BOX, BOX); x.len()]);
    let best = match algo {
        Search::None => return,
        Search::CmaEs => {
            CmaEs::new(
                CmaEsConfig {
                    population_size: SEARCH_POP,
                    generations: SEARCH_GENS,
                    initial_sigma: 0.3,
                    eigen_decomposition_period: 4,
                    initial_mean: Some(vec![0.0; x.len()]),
                    seed: SEARCH_SEED,
                },
                bounds,
            )
            .run(&problem)
            .best
        }
        Search::IpopCmaEs => {
            IpopCmaEs::new(
                IpopCmaEsConfig {
                    initial_population_size: SEARCH_POP / 2,
                    total_generations: SEARCH_GENS,
                    initial_sigma: 0.3,
                    eigen_decomposition_period: 4,
                    stall_generations: Some(20),
                    seed: SEARCH_SEED,
                },
                bounds,
            )
            .run(&problem)
            .best
        }
        Search::DifferentialEvolution => {
            DifferentialEvolution::new(
                DifferentialEvolutionConfig {
                    population_size: SEARCH_POP,
                    generations: SEARCH_GENS,
                    differential_weight: 0.7,
                    crossover_probability: 0.9,
                    seed: SEARCH_SEED,
                },
                // DE starts from points spread over its whole box: a small one, so they
                // start near the polished fit.
                RealBounds::new(vec![(-1.0, 1.0); x.len()]),
            )
            .run(&problem)
            .best
        }
    };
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

/// Points between the top of the grid and the Nyquist frequency where the limits hold.
const GUARD_POINTS: usize = 16;

/// `r` with `extra` unweighted points after its last, under the last point's limits.
fn guarded(r: &Region, extra: usize) -> Region {
    let ext = |v: &[f64], x: f64| -> Vec<f64> {
        v.iter()
            .copied()
            .chain(std::iter::repeat_n(x, extra))
            .collect()
    };
    let last = r.lo.len() - 1;
    Region {
        a: ext(&r.a, 0.0),
        b: ext(&r.b, 0.0),
        v: ext(&r.v, 0.0),
        lo: ext(&r.lo, r.lo[last]),
        hi: ext(&r.hi, r.hi[last]),
    }
}

/// One independent part of a fit: the regions it scores and the filters it moves
/// (indices into the whole bank).
pub(super) struct Part {
    pub regions: Vec<usize>,
    pub filters: Vec<usize>,
}

/// What [`refine`] did, for reports.
#[derive(Clone, Copy, Debug, Default)]
pub struct Trace {
    /// Cost (weighted squared dB error, limits and regularization) of the seed, after
    /// the first polish, after the search, and at the end.
    pub cost: [f64; 4],
}

/// Move every filter of `fl` (frequency, gain, Q) to minimize the regions' error, from
/// the gains [`super::solve_gains`] found. `grid` is the solve's grid, `dense` and
/// `regions` the dense one (see [`super::dense_points`]) with `on_grid[i]` the dense
/// index of grid point `i`. Each part is fitted on its own; frequencies stay within
/// `f_lo..=f_hi`, gains within each filter's bounds, Qs within `q_lo..=q_hi` (a shelf's Q
/// is held). `false` if stopped.
#[allow(clippy::too_many_arguments)]
pub(super) fn refine(
    grid: &[f64],
    dense: &[f64],
    on_grid: &[usize],
    fs: f64,
    regions: &[Region],
    fl: &mut [Filt],
    parts: &[Part],
    (f_lo, f_hi): (f64, f64),
    (q_lo, q_hi): (f64, f64),
    engine: Engine,
    warm: bool,
    stop: Stop<'_>,
) -> bool {
    use rayon::prelude::*;
    let algo = Search::chosen();
    let free = std::env::var_os("FLATFIELD_FIT_BOUNDED").is_none();
    // Past the top of the grid, up to the output's Nyquist frequency, nothing is
    // measured: the limits of the grid's last point hold there, so no filter stacks a
    // peak the preamp would then have to take off everything else.
    let top = grid[grid.len() - 1];
    let guard: Vec<f64> = (1..=GUARD_POINTS)
        .map(|k| top * (0.499 * fs / top).powf(k as f64 / GUARD_POINTS as f64))
        .filter(|&f| f > top)
        .collect();
    let trace = std::env::var_os("FLATFIELD_FIT_TRACE").is_some();
    let one = |part: &Part| -> Option<Vec<[f64; 3]>> {
        let started = std::time::Instant::now();
        let mine: Vec<Filt> = part.filters.iter().map(|&k| fl[k]).collect();
        let coarse: Vec<Region> = part
            .regions
            .iter()
            .map(|&r| {
                let d = &regions[r];
                let pick = |v: &[f64]| on_grid.iter().map(|&i| v[i]).collect();
                Region {
                    a: pick(&d.a),
                    b: pick(&d.b),
                    v: pick(&d.v),
                    lo: pick(&d.lo),
                    hi: pick(&d.hi),
                }
            })
            .collect();
        let fine: Vec<Region> = part
            .regions
            .iter()
            .map(|&r| guarded(&regions[r], guard.len()))
            .collect();
        let coarse: Vec<Region> = coarse.iter().map(|r| guarded(r, guard.len())).collect();
        let with_guard = |f: &[f64]| -> Vec<f64> { f.iter().chain(&guard).copied().collect() };
        let on = |f: &[f64], r: &[Region], lift: f64, home: &[f64]| Evaluator {
            engine,
            lift,
            home: home.to_vec(),
            ..Evaluator::new(
                &with_guard(f),
                fs,
                &r.iter().collect::<Vec<_>>(),
                &mine,
                &part.regions,
            )
        };
        let (mut x, mut lo, mut hi) = (Vec::new(), Vec::new(), Vec::new());
        for f in &mine {
            let [f0, gain, q] = f.v;
            // Each filter stays near its place in the bank ([`REACH_OCT`], [`REACH_Q`]),
            // so the fit moves continuously with the data; a shelf's Q is held.
            let (reach, reach_q) = if free {
                (64.0, 1e6)
            } else {
                (REACH_OCT.exp2(), REACH_Q)
            };
            let mut q_top = q_hi.min(q * reach_q);
            if engine == Engine::EasyEffects && f0 / reach < LOW_BAND_HZ {
                q_top = q_top.min(LOW_BAND_Q_MAX);
            }
            let (ql, qh) = if f.kind == Kind::Peak {
                let ql = q_lo.max(q / reach_q).min(q);
                (ql, q_top.max(ql))
            } else {
                (q, q)
            };
            x.extend([f0.log2(), gain, q.clamp(ql, qh).log2()]);
            lo.extend([f_lo.max(f0 / reach).min(f0).log2(), f.lo[1], ql.log2()]);
            hi.extend([f_hi.min(f0 * reach).max(f0).log2(), f.hi[1], qh.log2()]);
        }
        let home: Vec<f64> = if free { Vec::new() } else { x.clone() };
        let (ev, ev_dense) = (on(grid, &coarse, 0.0, &home), on(dense, &fine, 0.0, &home));
        let mut scratch = Vec::new();
        let mut cost = [0.0; 4];
        cost[0] = ev_dense.cost(&x, STIFF, &mut scratch);
        // A warm start is already a fit: only the last polish runs, so it moves no
        // further than the new data pull it.
        if !warm {
            polish(&ev, &mut x, &lo, &hi, STIFF, POLISH_ITERS, None, stop)?;
        }
        cost[1] = ev_dense.cost(&x, STIFF, &mut scratch);
        let t_polish = started.elapsed();
        if algo != Search::None && !warm {
            search(&ev, &mut x, &lo, &hi, algo, stop);
            polish(&ev, &mut x, &lo, &hi, STIFF, POLISH_ITERS, None, stop)?;
        }
        cost[2] = ev_dense.cost(&x, STIFF, &mut scratch);
        let t_search = started.elapsed();
        if warm {
            polish(&ev_dense, &mut x, &lo, &hi, STIFF, WARM_ITERS, None, stop)?;
        } else {
            polish(&ev_dense, &mut x, &lo, &hi, STIFF, DENSE_ITERS, None, stop)?;
        }
        cost[3] = ev_dense.cost(&x, STIFF, &mut scratch);
        // The tie-break: the same polish with a small weight on every lift, kept if it
        // costs no more than [`TIE_FLOOR_DB`] of error.
        let rms = |c: f64| (c.max(0.0) / ev_dense.weight.max(1e-12)).sqrt();
        let mut y = x.clone();
        if !warm {
            let tie = on(dense, &fine, TIE_LIFT, &home);
            polish(&tie, &mut y, &lo, &hi, STIFF, DENSE_ITERS, None, stop)?;
        }
        let tied = ev_dense.cost(&y, STIFF, &mut scratch);
        let (peak_best, peak_tied) = (ev_dense.peak(&x), ev_dense.peak(&y));
        let take = !warm && rms(tied) - rms(cost[3]) <= TIE_FLOOR_DB && peak_tied < peak_best;
        if trace {
            eprintln!(
                "fit tie-break: error {:.3} -> {:.3} dB RMS, largest lift {peak_best:.2} -> \
                 {peak_tied:.2} dB: {}",
                rms(cost[3]),
                rms(tied),
                if take { "taken" } else { "left" }
            );
        }
        if take {
            (x, cost[3]) = (y, tied);
        }
        if stop() {
            return None;
        }
        if trace {
            eprintln!(
                "fit {algo:?}: {} filters, cost seed {:.2} -> polish {:.2} -> search {:.2} -> \
                 dense {:.2}; {:.0} ms polish, {:.0} ms search+polish, {:.0} ms total",
                mine.len(),
                cost[0],
                cost[1],
                cost[2],
                cost[3],
                t_polish.as_secs_f64() * 1e3,
                (t_search - t_polish).as_secs_f64() * 1e3,
                started.elapsed().as_secs_f64() * 1e3
            );
        }
        // Never worse than the seed.
        if cost[3] >= cost[0] {
            return Some(mine.iter().map(|f| f.v).collect());
        }
        Some(
            x.chunks(3)
                .map(|p| [p[0].exp2(), p[1], p[2].exp2()])
                .collect(),
        )
    };
    let run = || -> Vec<Option<Vec<[f64; 3]>>> { parts.par_iter().map(one).collect() };
    let fitted = match pool() {
        Some(p) => p.install(run),
        None => run(),
    };
    for (part, values) in parts.iter().zip(fitted) {
        let Some(values) = values else {
            return false;
        };
        for (&k, v) in part.filters.iter().zip(values) {
            fl[k].v = v;
        }
    }
    !stop()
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
