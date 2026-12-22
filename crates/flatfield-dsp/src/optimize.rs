//! PEQ correction optimizer (SPEC §7.3, §7.5 "perfection pipeline", §7.5.1 channel modes).
//!
//! The error of a correction `C` for one channel is the weighted sum over every position
//! `p` and grid point `f` of `w(f)·v_p·(d_p(f) + C(f))²`, where `d_p` is that position's
//! deviation from the target (see [`crate::target::prepare`]). Positions are never
//! collapsed into one curve; the sum is evaluated from per-frequency moments
//! (`Σv·d²`, `Σv·d`, `Σv`), which is exact. The §7.2 limits on the combined correction
//! (`min_db ≤ C ≤ max_db` per frequency) are enforced by a stiff quadratic penalty.
//!
//! Algorithm: [`ideal`] is a fine fixed bank of peaking filters (1/6 octave, at
//! [`IDEAL_FS`]) whose gains alone are solved, as a bounded, regularized least-squares
//! problem ([`solve_gains`]; Eilers & Marx 1996 for the difference penalty): the
//! theoretical best under the limits, one answer that moves continuously with the data
//! (fault #17). [`realize`] then fits an output's own filters (exactly its count; every
//! frequency, gain and Q free within what the output stores) to that ideal curve under
//! the same limits ([`fit`]: several starts, the best against the measurements kept),
//! rounds them to the output's decimals and holds the limits exactly
//! ([`enforce_limits`]). [`solve_from`] keeps a previous correction unless the new one
//! beats it by more than the measured repeatability, so a closed measure loop does not
//! chase noise. Rationale and references: `docs/dsp-rationale.md`, "Correction
//! optimizer".

use crate::biquad::{Biquad, FilterSpec};
use crate::correction::{ChannelCorrection, ChannelMode, Constraints, Correction};
use crate::fast_eval::{
    Mag2Poly, add_scaled_curve_exact, dot4_exact, eval_polys_db, filter_db_u_exact,
    filter_mag2_u_exact, four_sin2_scalar, gram_weighted_exact, ten_log10_scalar,
};
use crate::response::log_grid;
use crate::target::{BankDensity, ChannelRegion, WEIGHT_FLOOR};

/// Whose filter arithmetic a format's fit predicts with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    /// The cookbook sections in double precision ([`Biquad::new`]).
    Textbook,
    /// EasyEffects' own ([`crate::engine_model`]): the same sections in single precision.
    EasyEffects,
}

/// Asked inside the solver's iteration loops whether to give up: a solve nobody waits
/// for (Stop, a stale knob change) then ends within milliseconds and returns nothing.
pub type Stop<'a> = &'a (dyn Fn() -> bool + Sync);

/// The [`Stop`] of a solve that always runs to the end.
#[must_use]
pub fn never() -> bool {
    false
}

/// Sample rate the ideal is evaluated at: high enough that no bilinear cramping shows
/// below 20 kHz, so the ideal is not limited by any one output's rate.
pub const IDEAL_FS: f64 = 192_000.0;
/// Ideal bank: filters per octave.
pub const BANK_PER_OCTAVE: f64 = 6.0;
/// Ideal bank: each filter's bandwidth, octaves (twice the spacing).
pub const BANK_BW_OCT: f64 = 2.0 / BANK_PER_OCTAVE;
/// An output's bank: each filter's bandwidth in units of the bank's local spacing.
pub const OUTPUT_BW_SPACINGS: f64 = 1.25;
/// Regularization of every bank solve: on each gain, and on the difference of
/// neighbouring gains (per dB², against a squared dB error of weight 1 per grid point).
pub const REG_GAIN: f64 = 1e-3;
pub const REG_DIFF: f64 = 0.1;
/// Clip-safety margin under the largest positive gain, dB (§7.2).
pub const PREAMP_MARGIN_DB: f64 = 0.5;
/// Default link frequency for [`ChannelMode::LinkedHf`], Hz (near Schroeder).
pub const LINK_HZ: f64 = 500.0;
/// Gain bound of the per-channel trims in [`ChannelMode::GlobalResidual`], dB.
pub const RESIDUAL_GAIN_DB: f64 = 3.0;

/// Weights of the limit penalty relative to a unit-weight squared dB error: solves run
/// with the soft one first, then finish with the stiff one (so the limit holds to a few
/// hundredths of a dB).
const SOFT: f64 = 1e2;
const STIFF: f64 = 1e5;
const BANK_ITERS: usize = 40;
/// Newton steps on each linearized model, at most.
const INNER_ITERS: usize = 50;
/// An output's solve holds the limits on a grid this many times denser than the analysis
/// grid (192 points/octave on the 48 points/octave grid), so the emitted curve cannot slip
/// past a limit between grid points.
const DENSE: usize = 4;

/// A point of the denser grid: grid point `i`, or step `k` of `DENSE` between grid points
/// `i` and `i + 1`.
#[derive(Clone, Copy, Debug)]
enum Pt {
    Grid(usize),
    Between(usize, usize),
}

/// Every grid point, plus the in-between points of the intervals `split` marks.
fn dense_points(freqs: &[f64], split: &[bool]) -> (Vec<Pt>, Vec<f64>) {
    let mut pts = Vec::new();
    for i in 0..freqs.len() {
        pts.push(Pt::Grid(i));
        if split.get(i) == Some(&true) {
            pts.extend((1..DENSE).map(|k| Pt::Between(i, k)));
        }
    }
    let f = pts
        .iter()
        .map(|p| match *p {
            Pt::Grid(i) => freqs[i],
            Pt::Between(i, k) => freqs[i] * (freqs[i + 1] / freqs[i]).powf(k as f64 / DENSE as f64),
        })
        .collect();
    (pts, f)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Peak,
    LowShelf,
    HighShelf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    Shared,
    Channel(usize),
}

/// One bank filter: values `[f0 Hz, gain dB, Q]` and their bounds (only the gain is ever
/// free).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Filt {
    kind: Kind,
    owner: Owner,
    v: [f64; 3],
    lo: [f64; 3],
    hi: [f64; 3],
}

impl Filt {
    fn spec(&self) -> FilterSpec {
        let [f0, gain_db, q] = self.v;
        match self.kind {
            Kind::Peak => FilterSpec::Peaking { f0, q, gain_db },
            Kind::LowShelf => FilterSpec::LowShelf { f0, q, gain_db },
            Kind::HighShelf => FilterSpec::HighShelf { f0, q, gain_db },
        }
    }

    fn applies(&self, region: usize) -> bool {
        match self.owner {
            Owner::Shared => true,
            Owner::Channel(c) => c == region,
        }
    }

    fn db(&self, g: &Grid) -> Vec<f64> {
        let mut out = vec![0.0; g.len()];
        filt_db(self.spec(), g, &mut out);
        out
    }

    fn mag2(&self, g: &Grid) -> Vec<f64> {
        let mut out = vec![0.0; g.len()];
        filt_mag2(self.spec(), g, &mut out);
        out
    }
}

/// `u = e^{−jω} − 1` and `u²` at each grid point for one sample rate, stored SoA for AVX2.
struct Grid {
    fs: f64,
    u0: Vec<f64>,
    u1: Vec<f64>,
    u2: Vec<f64>,
    u3: Vec<f64>,
}

impl Grid {
    fn new(freqs: &[f64], fs: f64) -> Self {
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
        Grid { fs, u0, u1, u2, u3 }
    }

    fn len(&self) -> usize {
        self.u0.len()
    }
}

#[inline]
fn poly_sums(spec: FilterSpec, fs: f64) -> [f64; 6] {
    let b = Biquad::new(spec, fs);
    [
        b.b0 + b.b1 + b.b2,
        b.b1 + 2.0 * b.b2,
        b.b2,
        1.0 + b.a1 + b.a2,
        b.a1 + 2.0 * b.a2,
        b.a2,
    ]
}

/// Magnitude in dB of one cookbook section at every grid point.
fn filt_db(spec: FilterSpec, g: &Grid, out: &mut [f64]) {
    let c = poly_sums(spec, g.fs);
    filter_db_u_exact(c, &g.u0, &g.u1, &g.u2, &g.u3, out);
}

/// `|H|²` of one section at every grid point (see [`filt_db`]).
fn filt_mag2(spec: FilterSpec, g: &Grid, out: &mut [f64]) {
    let c = poly_sums(spec, g.fs);
    filter_mag2_u_exact(c, &g.u0, &g.u1, &g.u2, &g.u3, out);
}

/// One channel's error as per-frequency moments: cost at `f` for correction `c` is
/// `a + 2·b·c + v·c²` plus the limit penalty. `v` and `a`, `b` carry the frequency weight.
struct Region {
    a: Vec<f64>,
    b: Vec<f64>,
    v: Vec<f64>,
    lo: Vec<f64>,
    hi: Vec<f64>,
}

impl Region {
    fn from_channel(freqs: &[f64], ch: &ChannelRegion) -> Self {
        let n = ch.weight.len();
        let (mut a, mut b) = (vec![0.0; n], vec![0.0; n]);
        for (d, &v) in ch.deviation_db.iter().zip(&ch.position_weights) {
            for i in 0..n {
                let shift = ch.pair_offset_db.get(i).copied().unwrap_or(0.0);
                let e = d[i] - shift;
                a[i] += ch.weight[i] * v * e * e;
                b[i] += ch.weight[i] * v * e;
            }
        }
        // Below the weight floor the missing weight holds the correction at 0 dB: there
        // the data say little, so the answer must not float on side effects.
        let floor = WEIGHT_FLOOR;
        let (lo, hi) = crate::target::toward_limits(freqs, ch);
        let v = ch
            .weight
            .iter()
            .zip(&ch.held)
            .map(|(&w, &held)| if held { w.max(floor) } else { w })
            .collect();
        Region { a, b, v, lo, hi }
    }

    /// This region on the points `pts` of a denser grid (see [`dense_points`]): the error
    /// moments stay on the grid points; the limits hold at every point, between two grid
    /// points the tighter of theirs, so the emitted curve cannot slip past a limit between
    /// grid points (a boost just below the LF cutoff, a narrow peak over the cap). A grid
    /// point takes the tighter limit of its neighbours too: a continuous curve that honours
    /// both adjacent intervals honours their limits at the point (with the LF cutoff
    /// between two grid points, the upper one may not boost either).
    fn densify(&self, pts: &[Pt]) -> Self {
        let n = self.v.len();
        let m = pts.len();
        let mut r = Region {
            a: vec![0.0; m],
            b: vec![0.0; m],
            v: vec![0.0; m],
            lo: vec![0.0; m],
            hi: vec![0.0; m],
        };
        for (k, p) in pts.iter().enumerate() {
            let near = match *p {
                Pt::Grid(i) => {
                    r.a[k] = self.a[i];
                    r.b[k] = self.b[i];
                    r.v[k] = self.v[i];
                    i.saturating_sub(1)..=(i + 1).min(n - 1)
                }
                Pt::Between(i, _) => i..=i + 1,
            };
            r.lo[k] = self.lo[near.clone()]
                .iter()
                .copied()
                .fold(f64::MIN, f64::max);
            r.hi[k] = self.hi[near].iter().copied().fold(f64::MAX, f64::min);
        }
        r
    }

    /// This region with each point under the tighter limit of its neighbours too: what
    /// [`Self::densify`] holds an output's curve to at the grid points, so the ideal is
    /// the best under the very limits an output is held to (along a limit's ramp an
    /// output could otherwise never follow the ideal closer than one grid step).
    fn tightened(mut self) -> Self {
        let n = self.v.len();
        let near = |i: usize| i.saturating_sub(1)..=(i + 1).min(n - 1);
        let lo = (0..n)
            .map(|i| self.lo[near(i)].iter().copied().fold(f64::MIN, f64::max))
            .collect();
        let hi = (0..n)
            .map(|i| self.hi[near(i)].iter().copied().fold(f64::MAX, f64::min))
            .collect();
        (self.lo, self.hi) = (lo, hi);
        self
    }

    fn violation(&self, i: usize, c: f64) -> f64 {
        if c > self.hi[i] {
            c - self.hi[i]
        } else if c < self.lo[i] {
            c - self.lo[i]
        } else {
            0.0
        }
    }

    fn cost_at(&self, i: usize, c: f64, pen: f64) -> f64 {
        let e = (self.a[i] + 2.0 * self.b[i] * c + self.v[i] * c * c).max(0.0);
        e + pen * self.violation(i, c).powi(2)
    }

    /// Gauss–Newton weight and half-gradient of the cost at `f_i` w.r.t. `C(f_i)`.
    fn normal_at(&self, i: usize, c: f64, pen: f64) -> (f64, f64) {
        let viol = self.violation(i, c);
        let h = if viol != 0.0 { pen } else { 0.0 };
        (self.v[i] + h, self.b[i] + self.v[i] * c + pen * viol)
    }
}

/// Each region's correction in dB from the filters' `|H|²` (`lin`): one product and one
/// logarithm per point instead of a logarithm per filter.
fn curves(n_regions: usize, fl: &[Filt], lin: &[Vec<f64>], n: usize) -> Vec<Vec<f64>> {
    (0..n_regions)
        .map(|r| {
            let mut c = vec![1.0; n];
            for (f, rk) in fl.iter().zip(lin) {
                if f.applies(r) {
                    for (ci, x) in c.iter_mut().zip(rk) {
                        *ci *= x;
                    }
                }
            }
            for ci in &mut c {
                *ci = 10.0 * ci.log10();
            }
            c
        })
        .collect()
}

/// Solve the symmetric positive-definite `m·x = rhs` by Cholesky into `y`; `false` if not PD.
/// Hoists row slices so the inner `O(n³)` loops are bounds-check-free while preserving exact
/// left-to-right IEEE-754 subtraction order (0-ULP bit-identical).
fn cholesky_solve_into(m: &mut [f64], rhs: &[f64], y: &mut [f64], n: usize) -> bool {
    let m = &mut m[..n * n];
    let rhs = &rhs[..n];
    let y = &mut y[..n];
    for j in 0..n {
        let row_j = j * n;
        let mut s = m[row_j + j];
        for &v in &m[row_j..row_j + j] {
            s -= v * v;
        }
        if s.is_nan() || s <= 0.0 {
            return false;
        }
        let d = s.sqrt();
        m[row_j + j] = d;
        for i in j + 1..n {
            let row_i = i * n;
            let mut s = m[row_i + j];
            let (top, bot) = m.split_at_mut(row_i);
            let rj = &top[row_j..row_j + j];
            let ri = &bot[..j];
            for (&a, &b) in ri.iter().zip(rj) {
                s -= a * b;
            }
            bot[j] = s / d;
        }
    }
    for i in 0..n {
        let row_i = i * n;
        let mut s = rhs[i];
        for (&a, &b) in m[row_i..row_i + i].iter().zip(&y[..i]) {
            s -= a * b;
        }
        y[i] = s / m[row_i + i];
    }
    for i in (0..n).rev() {
        let mut s = y[i];
        for k in i + 1..n {
            s -= m[k * n + i] * y[k];
        }
        y[i] = s / m[i * n + i];
    }
    y.iter().all(|x| x.is_finite())
}

/// Deterministic xorshift64* generator (test fixtures).
#[cfg(test)]
struct Rng(u64);

#[cfg(test)]
impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn unit(&mut self) -> f64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// The ideal correction of every channel (§7.5 step 1): a fixed bank of
/// peaking filters (see [`bank`]) whose gains alone are solved, at [`IDEAL_FS`].
#[derive(Clone, Debug, PartialEq)]
pub struct Ideal {
    /// Each channel's bank, with its solved gains.
    pub filters: Vec<Vec<FilterSpec>>,
    /// Each channel's ideal correction in dB on the grid.
    pub curves_db: Vec<Vec<f64>>,
}

/// The ideal bank on `freqs`: a peaking filter every 1/[`BANK_PER_OCTAVE`] octave from
/// the grid's first to its last frequency, each [`BANK_BW_OCT`] octaves wide.
fn bank(freqs: &[f64]) -> (Vec<f64>, f64) {
    let (lo, hi) = (freqs[0], freqs[freqs.len() - 1]);
    let n = ((hi / lo).log2() * BANK_PER_OCTAVE).round() as usize;
    let centres = (0..=n)
        .map(|k| lo * 2f64.powf(k as f64 / BANK_PER_OCTAVE))
        .collect();
    let q = 2f64.powf(BANK_BW_OCT / 2.0) / (2f64.powf(BANK_BW_OCT) - 1.0);
    (centres, q)
}

/// A bank filter of `owner`, its gain free within `lo..=hi` dB.
fn bank_filt(owner: Owner, kind: Kind, f0: f64, q: f64, lo: f64, hi: f64) -> Filt {
    Filt {
        kind,
        owner,
        v: [f0, 0.0, q],
        lo: [f0, lo, q],
        hi: [f0, hi, q],
    }
}

/// Ideal bank gains are free within this, dB (far outside any limit: never binding).
const BANK_GAIN_DB: f64 = 60.0;

/// The gains of `fl` alone, centres and Qs held, minimizing the regions' error, limits and
/// plus `rg·Σg²` and `rd·Σ(g_{k+1} − g_k)²` along each of `chains`, the limits by
/// the penalty (soft, then stiff). Sequential linearization: each filter's dB response is
/// linearized in its gain around the current gains; that model (a bounded, regularized
/// least squares with a piecewise-quadratic limit penalty: strictly convex) is minimized
/// exactly by Newton steps on its active set (Hintermüller, Ito & Kunisch 2002), and the
/// step is taken on the true responses with backtracking. A cookbook section's dB
/// response is nearly linear in its gain, so a few relinearizations converge; minimizing
/// each model fully keeps the stiff penalty from stalling the outer steps, so the answer
/// (one, by strict convexity) moves continuously with the data. Gains at a bound whose
/// descent points outward are held. Every bank in this module is solved with it.
fn solve_gains(
    regions: &[Region],
    g: &Grid,
    fl: &mut [Filt],
    chains: &[Vec<usize>],
    rg: f64,
    rd: f64,
    stop: Stop<'_>,
) -> bool {
    let (nf, n) = (fl.len(), g.len());
    let nreg = regions.len();
    if nf == 0 {
        return !stop();
    }
    let applies: Vec<Vec<usize>> = (0..nreg)
        .map(|r| (0..nf).filter(|&k| fl[k].applies(r)).collect())
        .collect();
    let (lo, hi): (Vec<f64>, Vec<f64>) = fl.iter().map(|f| (f.lo[1], f.hi[1])).unzip();

    let eval_db_and_curves = |x: &[f64], db_buf: &mut [f64], cs: &mut [Vec<f64>]| {
        for k in 0..nf {
            let f = &fl[k];
            let spec = Filt {
                v: [f.v[0], x[k], f.v[2]],
                ..*f
            }
            .spec();
            filt_db(spec, g, &mut db_buf[k * n..(k + 1) * n]);
        }
        for r in 0..nreg {
            let c = &mut cs[r];
            c.fill(0.0);
            for &k in &applies[r] {
                let dk = &db_buf[k * n..(k + 1) * n];
                for i in 0..n {
                    c[i] += dk[i];
                }
            }
        }
    };

    let cost_curves = |cs: &[Vec<f64>], x: &[f64], pen: f64| -> f64 {
        let d: f64 = chains
            .iter()
            .flat_map(|ch| ch.windows(2).map(|w| (x[w[1]] - x[w[0]]).powi(2)))
            .sum();
        let mut t = rg * x.iter().map(|v| v * v).sum::<f64>() + rd * d;
        for (reg, c) in regions.iter().zip(cs) {
            t += (0..n).map(|i| reg.cost_at(i, c[i], pen)).sum::<f64>();
        }
        t
    };

    let mut db = vec![0.0; nf * n];
    let mut tdb = vec![0.0; nf * n];
    let mut jac = vec![0.0; nf * n];
    let mut tmp1 = vec![0.0; n];
    let mut tmp2 = vec![0.0; n];
    let mut a_base = vec![0.0; nf * nf];
    let mut a = vec![0.0; nf * nf];
    let mut grad = vec![0.0; nf];
    let mut neg = vec![0.0; nf];
    let mut step = vec![0.0; nf];
    let mut trial = vec![0.0; nf];
    let mut curv = vec![0.0; nf];
    let mut hj = vec![0.0; n];
    let mut hv = vec![0.0; n];
    let mut gv = vec![0.0; n];
    let mut c_x: Vec<Vec<f64>> = vec![vec![0.0; n]; nreg];
    let mut c_y: Vec<Vec<f64>> = vec![vec![0.0; n]; nreg];
    let mut c_try: Vec<Vec<f64>> = vec![vec![0.0; n]; nreg];
    let mut gv_all: Vec<Vec<f64>> = vec![vec![0.0; n]; nreg];
    let mut x: Vec<f64> = fl.iter().map(|f| f.v[1]).collect();
    let mut y = vec![0.0; nf];

    eval_db_and_curves(&x, &mut db, &mut c_x);
    for pen in [SOFT, STIFF] {
        let mut now = cost_curves(&c_x, &x, pen);
        for _ in 0..BANK_ITERS {
            if stop() {
                return false;
            }
            const H: f64 = 1e-4;
            for k in 0..nf {
                let f = &fl[k];
                let spec_h = Filt {
                    v: [f.v[0], x[k] + H, f.v[2]],
                    ..*f
                }
                .spec();
                filt_db(spec_h, g, &mut tmp1);
                let dk = &db[k * n..(k + 1) * n];
                let jk = &mut jac[k * n..(k + 1) * n];
                for i in 0..n {
                    jk[i] = (tmp1[i] - dk[i]) / H;
                }
            }
            const H2: f64 = 1e-2;
            curv.fill(0.0);
            for (r, reg) in regions.iter().enumerate() {
                let cr = &c_x[r];
                let gvr = &mut gv_all[r];
                for i in 0..n {
                    gvr[i] = reg.normal_at(i, cr[i], pen).1;
                }
            }
            // Evaluate `filt_db(x ± H2)` once per filter instead of once per (region, filter).
            for k in 0..nf {
                let f = &fl[k];
                let sp = Filt {
                    v: [f.v[0], x[k] + H2, f.v[2]],
                    ..*f
                }
                .spec();
                let sm = Filt {
                    v: [f.v[0], x[k] - H2, f.v[2]],
                    ..*f
                }
                .spec();
                filt_db(sp, g, &mut tmp1);
                filt_db(sm, g, &mut tmp2);
                let dk = &db[k * n..(k + 1) * n];
                for i in 0..n {
                    tmp1[i] = (tmp1[i] - 2.0 * dk[i] + tmp2[i]) / (H2 * H2);
                }
                let mut ck = 0.0;
                for (r, gvr) in gv_all.iter().enumerate() {
                    if fl[k].applies(r) {
                        let mut crk = 0.0;
                        for i in 0..n {
                            crk += gvr[i] * tmp1[i];
                        }
                        ck += crk;
                    }
                }
                curv[k] = ck.max(0.0);
            }
            // Precompute the constant part of the Gauss–Newton Hessian `J^T diag(v) J`
            // ONCE per outer iteration using the 4-column tiled AVX2 kernel.
            a_base.fill(0.0);
            grad.fill(0.0);
            gv.fill(0.0);
            for (r, reg) in regions.iter().enumerate() {
                gram_weighted_exact(
                    &jac,
                    &applies[r],
                    &reg.v,
                    &gv,
                    &mut hj,
                    n,
                    &mut a_base,
                    &mut grad,
                    nf,
                );
            }

            let bend =
                |yv: &[f64]| -> f64 { (0..nf).map(|k| curv[k] * (yv[k] - x[k]).powi(2)).sum() };
            y.copy_from_slice(&x);
            for r in 0..nreg {
                c_y[r].copy_from_slice(&c_x[r]);
            }
            let mut mnow = now;
            for _ in 0..INNER_ITERS {
                if stop() {
                    return false;
                }
                grad.fill(0.0);
                let mut any_viol = false;
                for (r, reg) in regions.iter().enumerate() {
                    let cr = &c_y[r];
                    for (i, &cv) in cr.iter().enumerate() {
                        if reg.violation(i, cv) != 0.0 {
                            any_viol = true;
                            break;
                        }
                    }
                    if any_viol {
                        break;
                    }
                }
                if !any_viol {
                    a.copy_from_slice(&a_base);
                    for (r, reg) in regions.iter().enumerate() {
                        let idx = &applies[r];
                        let cr = &c_y[r];
                        for i in 0..n {
                            gv[i] = reg.b[i] + reg.v[i] * cr[i];
                        }
                        for &k in idx {
                            let jk = &jac[k * n..(k + 1) * n];
                            grad[k] += dot4_exact(jk, &gv);
                        }
                    }
                } else {
                    a.fill(0.0);
                    for (r, reg) in regions.iter().enumerate() {
                        let idx = &applies[r];
                        let cr = &c_y[r];
                        for i in 0..n {
                            let (h, g_val) = reg.normal_at(i, cr[i], pen);
                            hv[i] = h;
                            gv[i] = g_val;
                        }
                        gram_weighted_exact(&jac, idx, &hv, &gv, &mut hj, n, &mut a, &mut grad, nf);
                    }
                }
                for k in 0..nf {
                    a[k * nf + k] += rg + curv[k];
                    grad[k] += rg * y[k] + curv[k] * (y[k] - x[k]);
                }
                for ch in chains {
                    for w in ch.windows(2) {
                        let (p, q) = (w[0], w[1]);
                        let d = y[q] - y[p];
                        grad[p] -= rd * d;
                        grad[q] += rd * d;
                        a[p * nf + p] += rd;
                        a[q * nf + q] += rd;
                        a[p * nf + q] -= rd;
                        a[q * nf + p] -= rd;
                    }
                }
                for k in 0..nf {
                    let tol = 1e-9 * (1.0 + y[k].abs());
                    let (at_lo, at_hi) = (y[k] <= lo[k] + tol, y[k] >= hi[k] - tol);
                    if (at_lo && grad[k] > 0.0) || (at_hi && grad[k] < 0.0) {
                        for p in 0..nf {
                            a[k * nf + p] = 0.0;
                            a[p * nf + k] = 0.0;
                        }
                        a[k * nf + k] = 1.0;
                        grad[k] = 0.0;
                    }
                }
                for k in 0..nf {
                    neg[k] = -grad[k];
                }
                if !cholesky_solve_into(&mut a, &neg, &mut step, nf) {
                    break;
                }
                // Backtrack on the model (cheap: no filter is evaluated, zero allocations).
                let mut t = 1.0;
                let accepted = loop {
                    for k in 0..nf {
                        trial[k] = (y[k] + t * step[k]).clamp(lo[k], hi[k]);
                    }
                    for r in 0..nreg {
                        let cr = &mut c_try[r];
                        cr.fill(0.0);
                        for &k in &applies[r] {
                            let dk_val = trial[k] - x[k];
                            let dbk = &db[k * n..(k + 1) * n];
                            let jk = &jac[k * n..(k + 1) * n];
                            add_scaled_curve_exact(cr, dbk, jk, dk_val);
                        }
                    }
                    let tc = cost_curves(&c_try, &trial, pen) + bend(&trial);
                    if tc < mnow {
                        break Some(tc);
                    }
                    t *= 0.5;
                    if t < 1e-6 {
                        break None;
                    }
                };
                let Some(tc) = accepted else {
                    break;
                };
                let moved = (0..nf).map(|k| (trial[k] - y[k]).abs()).fold(0.0, f64::max);
                y.copy_from_slice(&trial);
                for r in 0..nreg {
                    c_y[r].copy_from_slice(&c_try[r]);
                }
                mnow = tc;
                if moved < 1e-9 {
                    break;
                }
            }
            // Step to the model's minimum on the true responses, backtracking.
            let mut t = 1.0;
            let accepted = loop {
                for k in 0..nf {
                    trial[k] = x[k] + t * (y[k] - x[k]);
                }
                eval_db_and_curves(&trial, &mut tdb, &mut c_try);
                let tc = cost_curves(&c_try, &trial, pen);
                if tc < now {
                    break Some(tc);
                }
                t *= 0.5;
                if t < 1e-4 {
                    break None;
                }
            };
            let Some(tc) = accepted else {
                break;
            };
            let moved = (0..nf).map(|k| (trial[k] - x[k]).abs()).fold(0.0, f64::max);
            x.copy_from_slice(&trial);
            db.copy_from_slice(&tdb);
            for r in 0..nreg {
                c_x[r].copy_from_slice(&c_try[r]);
            }
            now = tc;
            if moved < 1e-7 {
                break;
            }
        }
    }
    for (f, v) in fl.iter_mut().zip(&x) {
        f.v[1] = *v;
    }
    true
}

/// Each channel's dB curve from a solved bank.
fn bank_curves(nch: usize, fl: &[Filt], g: &Grid) -> Vec<Vec<f64>> {
    let resp: Vec<Vec<f64>> = fl.iter().map(|f| f.mag2(g)).collect();
    curves(nch, fl, &resp, g.len())
}

/// Solve the ideal per channel: the bank's gains minimizing the channel's error
/// plus `REG_GAIN·Σg² + REG_DIFF·Σ(g_{k+1} − g_k)²` (see [`solve_gains`]), from all gains
/// at 0 dB.
pub fn ideal(freqs: &[f64], channels: &[ChannelRegion]) -> Ideal {
    ideal_until(freqs, channels, &never).expect("a solve that never stops ends")
}

/// [`ideal`] that gives up as soon as `stop` returns true; `None` when it gave up.
pub fn ideal_until(freqs: &[f64], channels: &[ChannelRegion], stop: Stop<'_>) -> Option<Ideal> {
    let g = Grid::new(freqs, IDEAL_FS);
    let (centres, q) = bank(freqs);
    let one = |ch: &ChannelRegion| {
        let reg = Region::from_channel(freqs, ch).tightened();
        let mut fl: Vec<Filt> = centres
            .iter()
            .map(|&f0| {
                bank_filt(
                    Owner::Shared,
                    Kind::Peak,
                    f0,
                    q,
                    -BANK_GAIN_DB,
                    BANK_GAIN_DB,
                )
            })
            .collect();
        let chain: Vec<usize> = (0..fl.len()).collect();
        if !solve_gains(
            std::slice::from_ref(&reg),
            &g,
            &mut fl,
            &[chain],
            REG_GAIN,
            REG_DIFF,
            stop,
        ) {
            return None;
        }
        let curve = bank_curves(1, &fl, &g).remove(0);
        Some((fl.iter().map(Filt::spec).collect::<Vec<_>>(), curve))
    };
    let (filters, curves_db) = per_thread(channels, one)
        .into_iter()
        .collect::<Option<Vec<_>>>()?
        .into_iter()
        .unzip();
    Some(Ideal { filters, curves_db })
}

/// Balance opposing symmetric speaker pairs (`Left`/`Right`, `Surround Left`/`Surround Right`,
/// etc.) to their common weakest-link achievable envelope.
///
/// Solo channels (`Center`, `Subwoofer`, `LFE`, mono) and [`ChannelMode::Global`] (which
/// already shares one EQ) are left completely untouched.
pub fn balance_pairs(
    freqs: &[f64],
    regions: &mut [ChannelRegion],
    ideal_sol: &mut Ideal,
    mode: ChannelMode,
) {
    balance_pairs_until(freqs, regions, ideal_sol, mode, &never)
        .expect("a solve that never stops ends")
}

/// [`balance_pairs`] that gives up as soon as `stop` returns true; `None` when it gave up.
#[must_use]
pub fn balance_pairs_until(
    freqs: &[f64],
    regions: &mut [ChannelRegion],
    ideal_sol: &mut Ideal,
    mode: ChannelMode,
    stop: Stop<'_>,
) -> Option<()> {
    balance_pairs_partly_until(freqs, regions, ideal_sol, mode, 1.0, stop)
}

/// [`balance_pairs_until`] matching each pair's shared edges in full but only `share`
/// (0..=1) of its common envelope: 1 is the full rule, 0 the shared edges alone.
#[must_use]
pub fn balance_pairs_partly_until(
    freqs: &[f64],
    regions: &mut [ChannelRegion],
    ideal_sol: &mut Ideal,
    mode: ChannelMode,
    share: f64,
    stop: Stop<'_>,
) -> Option<()> {
    assert_eq!(
        regions.len(),
        ideal_sol.curves_db.len(),
        "one ideal per channel"
    );
    assert_eq!(
        regions.len(),
        ideal_sol.filters.len(),
        "one filter bank per channel"
    );
    if mode == ChannelMode::Global || regions.len() < 2 {
        return Some(());
    }
    let names: Vec<&str> = regions.iter().map(|r| r.name.as_str()).collect();
    let pairs = crate::target::symmetric_pairs(&names);
    if pairs.is_empty() {
        return Some(());
    }

    let mut to_resolve = vec![false; regions.len()];
    for &(a, b) in &pairs {
        if stop() {
            return None;
        }
        let common_low = regions[a].playable_low_hz.max(regions[b].playable_low_hz);
        let common_high = regions[a].hf_cutoff_hz.min(regions[b].hf_cutoff_hz);
        if common_low >= common_high {
            continue;
        }
        let env_a = achievable_envelope_db(freqs, &regions[a], &ideal_sol.curves_db[a]);
        let env_b = achievable_envelope_db(freqs, &regions[b], &ideal_sol.curves_db[b]);
        let common_env: Vec<f64> = env_a
            .iter()
            .zip(&env_b)
            .map(|(&x, &y)| share * x.min(y).min(0.0))
            .collect();

        let changed_env = common_env.iter().any(|&x| x < -1e-4);
        let changed_a =
            common_low > regions[a].playable_low_hz || common_high < regions[a].hf_cutoff_hz;
        let changed_b =
            common_low > regions[b].playable_low_hz || common_high < regions[b].hf_cutoff_hz;
        if !changed_env && !changed_a && !changed_b {
            continue;
        }
        apply_pair_envelope(freqs, &mut regions[a], common_low, common_high, &common_env);
        apply_pair_envelope(freqs, &mut regions[b], common_low, common_high, &common_env);
        to_resolve[a] = true;
        to_resolve[b] = true;
    }

    let paired_regions: Vec<ChannelRegion> = regions
        .iter()
        .enumerate()
        .filter(|&(ci, _)| to_resolve[ci])
        .map(|(_, r)| r.clone())
        .collect();
    if !paired_regions.is_empty() {
        let updated = ideal_until(freqs, &paired_regions, stop)?;
        let mut ui = 0;
        for ci in 0..regions.len() {
            if to_resolve[ci] {
                ideal_sol.filters[ci] = updated.filters[ui].clone();
                ideal_sol.curves_db[ci] = updated.curves_db[ui].clone();
                ui += 1;
            }
        }
    }
    Some(())
}

/// One channel's 1/3-octave smoothed achievable response relative to the house curve
/// (`ideal_after - target`), with quiet points interpolated/held so noise-masked bands do
/// not inject fake 0 dB plateaus into the 1/3-octave window.
fn achievable_envelope_db(freqs: &[f64], ch: &ChannelRegion, ideal_curve: &[f64]) -> Vec<f64> {
    let n = freqs.len();
    let raw: Vec<f64> = (0..n)
        .map(|i| {
            let mean_dev: f64 = ch
                .deviation_db
                .iter()
                .zip(&ch.position_weights)
                .map(|(d, &w)| w * d[i])
                .sum();
            mean_dev + ideal_curve[i]
        })
        .collect();
    let filled = fill_quiet(freqs, &raw, &ch.quiet);
    let power: Vec<f64> = filled
        .iter()
        .map(|&d| 10f64.powf(d.clamp(-80.0, 40.0) / 10.0))
        .collect();
    crate::smoothing::fractional_octave(freqs, &power, 3.0)
        .into_iter()
        .map(|p| 10.0 * p.max(1e-24).log10())
        .collect()
}

/// Fill `quiet` points by log-frequency linear interpolation between neighbouring non-quiet
/// points (holding the nearest edge value at the ends, or `0.0` if every point is quiet).
fn fill_quiet(freqs: &[f64], values: &[f64], quiet: &[bool]) -> Vec<f64> {
    let n = values.len();
    if !quiet.iter().any(|&q| q) {
        return values.to_vec();
    }
    let valid: Vec<usize> = (0..n).filter(|&i| !quiet[i]).collect();
    if valid.is_empty() {
        return vec![0.0; n];
    }
    let mut out = values.to_vec();
    let first = valid[0];
    out[..first].fill(values[first]);
    let last = *valid.last().unwrap();
    out[(last + 1)..].fill(values[last]);
    for w in valid.windows(2) {
        let (a, b) = (w[0], w[1]);
        if b - a <= 1 {
            continue;
        }
        let span = (freqs[b] / freqs[a]).log2();
        for i in (a + 1)..b {
            let t = ((freqs[i] / freqs[a]).log2() / span).clamp(0.0, 1.0);
            out[i] = values[a] + t * (values[b] - values[a]);
        }
    }
    out
}

/// Apply the pair's common playable edges (`common_low..=common_high`) and smoothed
/// achievable envelope (`common_env <= 0`) to `reg`, keeping `target_db` and `deviation_db`
/// anchored to the unaltered house curve.
fn apply_pair_envelope(
    freqs: &[f64],
    reg: &mut ChannelRegion,
    common_low: f64,
    common_high: f64,
    common_env: &[f64],
) {
    let n = freqs.len();
    let low_raised = common_low > reg.playable_low_hz;
    let high_lowered = common_high < reg.hf_cutoff_hz;
    let cut_floor = reg.min_db.iter().copied().fold(0.0f64, f64::min);
    let top = reg.max_db.iter().copied().fold(0.0f64, f64::max);

    reg.playable_low_hz = common_low;
    reg.hf_cutoff_hz = common_high;
    reg.pair_offset_db = common_env.to_vec();

    for i in 0..n {
        let f = freqs[i];
        if f < common_low || f > common_high {
            reg.in_range[i] = false;
        }
        if low_raised && f < common_low {
            reg.weight[i] = 0.0;
            reg.max_db[i] = 0.0;
            reg.held[i] = false;
        } else if low_raised && f == common_low {
            reg.max_db[i] = 0.0;
        }
        if high_lowered && f > common_high {
            reg.weight[i] = 0.0;
            reg.max_db[i] = 0.0;
            reg.held[i] = false;
            // Allow cuts (and HighShelf/peaking skirts) to roll off smoothly past
            // `common_high` where the common envelope is negative, rather than clamping a
            // shelf or peaking skirt to 0 dB one bin above `common_high`.
            if !reg.quiet[i] && common_env[i] < -0.1 && cut_floor < 0.0 {
                reg.min_db[i] = reg.min_db[i].min(cut_floor);
            }
        }
    }

    if top > 0.0 && (low_raised || high_lowered) {
        let slope = top / crate::target::BOOST_RAMP_OCT;
        let oct: Vec<f64> = freqs.iter().map(|f| f.log2()).collect();
        for i in 1..n {
            reg.max_db[i] = reg.max_db[i].min(reg.max_db[i - 1] + slope * (oct[i] - oct[i - 1]));
        }
        for i in (0..n - 1).rev() {
            reg.max_db[i] = reg.max_db[i].min(reg.max_db[i + 1] + slope * (oct[i + 1] - oct[i]));
        }
    }
}

/// `f` on every item, each on its own thread, results in order.
fn per_thread<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    std::thread::scope(|s| {
        let f = &f;
        let hs: Vec<_> = items.iter().map(|x| s.spawn(move || f(x))).collect();
        hs.into_iter()
            .map(|h| h.join().expect("optimizer thread panicked"))
            .collect()
    })
}

#[cfg(test)]
fn min(x: &[f64]) -> f64 {
    x.iter().copied().fold(f64::INFINITY, f64::min)
}

#[cfg(test)]
fn max(x: &[f64]) -> f64 {
    x.iter().copied().fold(f64::NEG_INFINITY, f64::max)
}

/// One channel's result in a realization.
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelReport {
    pub name: String,
    /// Position-weighted RMS error vs the target over the correction range, dB.
    pub error_vs_target_db: f64,
    /// Weighted RMS difference from this channel's ideal correction curve, dB.
    pub error_vs_ideal_db: f64,
}

/// A realized correction and its per-channel errors.
#[derive(Clone, Debug, PartialEq)]
pub struct Realized {
    pub correction: Correction,
    pub channels: Vec<ChannelReport>,
}
/// Q of a peaking filter `bw` octaves wide.
fn q_of_bw(bw: f64) -> f64 {
    2f64.powf(bw / 2.0) / (2f64.powf(bw) - 1.0)
}

/// The band an output's bank spans: the first to the last grid frequency inside any
/// channel's correction range (set by the rules, never by the measured data), within what
/// the output can place.
fn bank_range(freqs: &[f64], channels: &[ChannelRegion], c: &Constraints) -> (f64, f64) {
    let used = |i: &usize| channels.iter().any(|ch| ch.held[*i]);
    let first = (0..freqs.len()).find(used).unwrap_or(0);
    let last = (0..freqs.len()).rev().find(used).unwrap_or(freqs.len() - 1);
    let top = c.freq_max_hz.min(0.49 * c.sample_rate);
    (
        freqs[first].clamp(c.freq_min_hz, top),
        freqs[last].clamp(c.freq_min_hz, top),
    )
}

/// Q of the bank's edge shelves (Butterworth).
const SHELF_Q: f64 = std::f64::consts::FRAC_1_SQRT_2;

/// One member of an output's bank, as the output stores it.
type Member = (Kind, f64, f64);

/// An output bank's local spacing over a protected dip and its ramp, octaves: fine
/// enough to follow a V-shaped boost limit about a third of an octave wide (see
/// [`dip_protection`]).
pub const DIP_SPACING_OCT: f64 = 1.0 / 8.0;
/// A point counts as fully protected once its boost limit is this share of the cap below
/// the cap (smooth from 0).
const DIP_FROM_SHARE: f64 = 0.5;
const DIP_FULL_SHARE: f64 = 0.9;
/// At most this share of an output's peaking filters goes to the protected dips; the rest
/// keeps the scenario's density.
const DIP_MAX_SHARE: f64 = 0.6;
/// The protection spreads this far either side of a protected point, tapering to 0.
const DIP_REACH_OCT: f64 = 0.4;
/// ...then tapers to 0 over this many octaves more.
const DIP_TAPER_OCT: f64 = 0.3;
/// Cells per octave of the numeric layout of [`peak_layout`].
const LAYOUT_CELLS_PER_OCT: f64 = 192.0;

/// How protected each grid point is, in `[0, 1]`, over every channel: how far the boost
/// limit there falls below the channel's cap (a de-weighted, position-dependent dip, its
/// boost-limit ramp, or a distortion mask; [`crate::target::prepare`]), or how much of a
/// dip a room-free reading fills there ([`ChannelRegion::filled_dip`]), a cubic
/// smoothstep reaching 1 at [`DIP_FULL_SHARE`] of the cap. Known before any solve, and
/// continuous in the data. Not counted below the LF cutoff's own boost ramp (that edge
/// is no dip) or outside the correction range.
fn dip_protection(freqs: &[f64], channels: &[ChannelRegion]) -> Vec<(f64, f64)> {
    let mut p = vec![0.0f64; freqs.len()];
    for ch in channels {
        let cap = ch
            .max_db
            .iter()
            .zip(&ch.in_range)
            .filter(|(_, r)| **r)
            .fold(0.0f64, |m, (x, _)| m.max(*x));
        if cap <= 0.0 {
            continue;
        }
        let from = ch.lf_cutoff_hz * 2f64.powf(crate::target::BOOST_RAMP_OCT);
        for (i, pi) in p.iter_mut().enumerate() {
            if !ch.in_range[i] || freqs[i] < from {
                continue;
            }
            // Protected (its limit held down), or filled (a room-free dip as deep, which
            // the bank must follow up rather than hold down).
            let share = ((cap - ch.max_db[i]) / cap).max(ch.filled_dip[i]);
            let t = ((share - DIP_FROM_SHARE) / (DIP_FULL_SHARE - DIP_FROM_SHARE)).clamp(0.0, 1.0);
            *pi = pi.max(t * t * (3.0 - 2.0 * t));
        }
    }
    // Spread over the shoulders: the ideal's boost peaks just past each ramp.
    let reach = DIP_REACH_OCT + DIP_TAPER_OCT;
    let oct: Vec<f64> = freqs.iter().map(|f| f.log2()).collect();
    let spread: Vec<f64> = (0..freqs.len())
        .map(|i| {
            let a = oct.partition_point(|&x| x < oct[i] - reach);
            let b = oct.partition_point(|&x| x <= oct[i] + reach);
            (a..b)
                .map(|j| {
                    let d = (oct[j] - oct[i]).abs() - DIP_REACH_OCT;
                    p[j] * (1.0 - (d / DIP_TAPER_OCT).max(0.0))
                })
                .fold(0.0, f64::max)
        })
        .collect();
    freqs.iter().copied().zip(spread).collect()
}

/// Centres and bandwidths (octaves) of `peaks` peaking filters from `lo` to `hi` (both
/// included; a single one sits at their geometric mean): evenly spaced in density-weighted
/// octaves, each [`OUTPUT_BW_SPACINGS`] local spacings wide. The density is the scenario's
/// (`density` as in [`BankDensity`]), raised over protected dips (`dips`: `(Hz,
/// protection)` as [`dip_protection`] gives, sorted by frequency) to a local spacing of
/// [`DIP_SPACING_OCT`] at full protection. The filters a dip gains come out of the rest
/// of the band in proportion to its density, so the count never changes; no step chooses
/// a filter, and the layout moves continuously with the protection.
fn peak_layout(
    lo: f64,
    hi: f64,
    peaks: usize,
    density: BankDensity,
    dips: &[(f64, f64)],
) -> Vec<(f64, f64)> {
    let oct = (hi / lo).log2().max(1e-6);
    match peaks {
        0 => return Vec::new(),
        1 => return vec![((lo * hi).sqrt(), oct.max(1.0))],
        _ => {}
    }
    let rho = |f: f64| {
        density
            .iter()
            .find(|&&(a, b, _)| f >= a && f < b)
            .map_or(1.0, |b| b.2)
    };
    let prot = |f: f64| -> f64 {
        let k = dips.partition_point(|d| d.0 < f);
        if k == 0 || k == dips.len() {
            return 0.0;
        }
        let ((fa, pa), (fb, pb)) = (dips[k - 1], dips[k]);
        let t = ((f / fa).log2() / (fb / fa).log2()).clamp(0.0, 1.0);
        pa + t * (pb - pa)
    };
    // Segments of constant scenario density, in octaves above `lo`, cut into cells of at
    // most 1/LAYOUT_CELLS_PER_OCT octave: (start, end, density, protection).
    let mut cuts: Vec<f64> = density
        .iter()
        .flat_map(|&(a, b, _)| [a, b])
        .filter(|&f| f > lo && f < hi)
        .map(|f| (f / lo).log2())
        .chain([0.0, oct])
        .collect();
    cuts.sort_by(f64::total_cmp);
    cuts.dedup();
    let mut cells: Vec<(f64, f64, f64, f64)> = Vec::new();
    for w in cuts.windows(2) {
        let r = rho(lo * 2f64.powf(0.5 * (w[0] + w[1])));
        let m = (((w[1] - w[0]) * LAYOUT_CELLS_PER_OCT).ceil() as usize).max(1);
        for j in 0..m {
            let a = w[0] + (w[1] - w[0]) * j as f64 / m as f64;
            let b = w[0] + (w[1] - w[0]) * (j + 1) as f64 / m as f64;
            cells.push((a, b, r, prot(lo * 2f64.powf(0.5 * (a + b)))));
        }
    }
    assert!(
        cells.iter().all(|s| s.2 > 0.0),
        "bank density must be positive"
    );
    // A cell's density at bank step `step`: a fully protected one is spaced
    // DIP_SPACING_OCT apart. The dips' pull on the count is capped at DIP_MAX_SHARE.
    let gaps = (peaks - 1) as f64;
    let pull: f64 = cells.iter().map(|c| (c.1 - c.0) * c.3).sum::<f64>() / DIP_SPACING_OCT;
    let scale = if pull > 0.0 {
        (DIP_MAX_SHARE * gaps / pull).min(1.0)
    } else {
        1.0
    };
    let dens = |c: &(f64, f64, f64, f64), step: f64| c.2.max(scale * c.3 * step / DIP_SPACING_OCT);
    let total = |step: f64| -> f64 { cells.iter().map(|c| (c.1 - c.0) * dens(c, step)).sum() };
    // The step at which the peaks span the band: `gaps · step = total(step)`, one root
    // since the left side grows faster (by the cap above); found by bisection.
    let base = total(0.0);
    let step = if pull == 0.0 {
        base / gaps
    } else {
        let (mut a, mut b) = (base / gaps, base / ((1.0 - DIP_MAX_SHARE) * gaps));
        for _ in 0..200 {
            let m = 0.5 * (a + b);
            if gaps * m < total(m) { a = m } else { b = m }
        }
        0.5 * (a + b)
    };
    // Each filter OUTPUT_BW_SPACINGS local spacings wide; over a protected dip as wide as
    // the ideal's filters ([`BANK_BW_OCT`], two spacings), so neighbours overlap enough
    // to hold a plateau beside the notch.
    let bw = |c: &(f64, f64, f64, f64), step: f64, r: f64| {
        (OUTPUT_BW_SPACINGS * step / r).max(scale * c.3 * 2.0 * DIP_SPACING_OCT)
    };
    (0..peaks)
        .map(|k| {
            let mut u = step * k as f64;
            for c in &cells {
                let r = dens(c, step);
                let w = (c.1 - c.0) * r;
                if u <= w {
                    return (lo * 2f64.powf((c.0 + u / r).min(c.1)), bw(c, step, r));
                }
                u -= w;
            }
            // The last centre, past the end by rounding only.
            let c = &cells[cells.len() - 1];
            (hi, bw(c, step, dens(c, step)))
        })
        .collect()
}

/// An output's bank of `n` filters over `lo..=hi`, in frequency order: with `shelves` (and
/// room for them) a low shelf at `lo` and a high shelf at `hi`, which set the level
/// outside the band (so a cut inside it need not leak past the band's edges), and the
/// peaking filters of [`peak_layout`]. Centres and Qs are as the output stores them.
fn layout(
    lo: f64,
    hi: f64,
    n: usize,
    shelves: bool,
    density: BankDensity,
    dips: &[(f64, f64)],
    c: &Constraints,
) -> Vec<Member> {
    let edges = shelves && n >= 4;
    let peaks = peak_layout(lo, hi, if edges { n - 2 } else { n }, density, dips);
    let stored = |kind: Kind, f0: f64, q: f64| -> Member {
        let spec = match kind {
            Kind::Peak => FilterSpec::Peaking {
                f0,
                q,
                gain_db: 0.0,
            },
            Kind::LowShelf => FilterSpec::LowShelf {
                f0,
                q,
                gain_db: 0.0,
            },
            Kind::HighShelf => FilterSpec::HighShelf {
                f0,
                q,
                gain_db: 0.0,
            },
        };
        let (f0, q) = c.quantize(spec).f0_q();
        (kind, f0, q)
    };
    let mut out: Vec<Member> = Vec::with_capacity(n);
    if edges {
        out.push(stored(Kind::LowShelf, lo, SHELF_Q));
    }
    out.extend(
        peaks
            .iter()
            .map(|&(f0, bw)| stored(Kind::Peak, f0, q_of_bw(bw))),
    );
    if edges {
        out.push(stored(Kind::HighShelf, hi, SHELF_Q));
    }
    out
}

/// Realize the correction for one output (§7.5 steps 2–4) in one channel mode (§7.5.1):
/// the output's own filters fitted to every channel's ideal curve under the §7.2 limits
/// ([`fit`]; [`layout`] over [`bank_range`] is one of its starts), rounded as the output
/// stores it.
///
/// # Panics
///
/// Panics if `mode` needs per-channel filters and `c.per_channel` is false, or if
/// `ideal` and `channels` disagree in length.
pub fn realize(
    freqs: &[f64],
    channels: &[ChannelRegion],
    ideal: &Ideal,
    c: &Constraints,
    mode: ChannelMode,
) -> Realized {
    realize_until(freqs, channels, ideal, c, mode, &never).expect("a solve that never stops ends")
}

/// [`realize`] that gives up as soon as `stop` returns true; `None` when it gave up.
#[must_use]
pub fn realize_until(
    freqs: &[f64],
    channels: &[ChannelRegion],
    ideal: &Ideal,
    c: &Constraints,
    mode: ChannelMode,
    stop: Stop<'_>,
) -> Option<Realized> {
    realize_with(
        freqs,
        channels,
        ideal,
        c,
        mode,
        true,
        Engine::Textbook,
        None,
        stop,
    )
}

/// [`realize_until`] for an output whose filters `engine` runs.
#[must_use]
pub fn realize_for(
    freqs: &[f64],
    channels: &[ChannelRegion],
    ideal: &Ideal,
    c: &Constraints,
    mode: ChannelMode,
    engine: Engine,
    stop: Stop<'_>,
) -> Option<Realized> {
    realize_with(freqs, channels, ideal, c, mode, true, engine, None, stop)
}

/// The repeatability floor to pass to [`solve_from`] when none was measured, dB RMS:
/// the least a repeated sweep at one spot differs by, band means compared
/// ([`crate::repeats::floor_db`]).
pub const REPEAT_FLOOR_DB: f64 = 0.1;

/// [`realize_for`] with `previous`, the correction solved for nearly the same
/// measurements (the measure loop's last filter set): it is returned exactly as it was,
/// unless it now passes a limit or the new solve is closer to the curve by more than
/// `floor_db` (dB RMS, the measured repeatability: what a repeated sweep moves by with
/// nothing changed). So a change in the measurements below what repeats moves nothing
/// at all, and a real one replaces the correction with the best fit of the new data. A
/// loop that measures through its own correction must call this from its second round
/// on. `previous` must be for the same output, channels and mode.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn solve_from(
    previous: &Realized,
    floor_db: f64,
    freqs: &[f64],
    channels: &[ChannelRegion],
    ideal: &Ideal,
    c: &Constraints,
    mode: ChannelMode,
    engine: Engine,
    stop: Stop<'_>,
) -> Option<Realized> {
    let seed = Some((&previous.correction, floor_db));
    realize_with(freqs, channels, ideal, c, mode, true, engine, seed, stop)
}

/// `previous`' filters as the bank holds them: values as they are, gains free within
/// the output's range (a per-channel trim beside shared filters within
/// [`RESIDUAL_GAIN_DB`]).
fn bank_of(previous: &Correction, c: &Constraints) -> Vec<Filt> {
    let trims = !previous.shared.is_empty();
    let filt = |owner: Owner, s: &FilterSpec| -> Option<Filt> {
        let kind = match s {
            FilterSpec::Peaking { .. } => Kind::Peak,
            FilterSpec::LowShelf { .. } => Kind::LowShelf,
            FilterSpec::HighShelf { .. } => Kind::HighShelf,
            _ => return None,
        };
        let lim = if trims && owner != Owner::Shared {
            RESIDUAL_GAIN_DB
        } else {
            f64::INFINITY
        };
        let (f0, q) = s.f0_q();
        let (lo, hi) = (c.gain_min_db.max(-lim), c.gain_max_db.min(lim));
        let mut f = bank_filt(owner, kind, f0, q, lo, hi);
        f.v[1] = s.gain_db();
        Some(f)
    };
    let shared = previous
        .shared
        .iter()
        .filter_map(|s| filt(Owner::Shared, s));
    let own = previous.channels.iter().enumerate().flat_map(|(ci, ch)| {
        ch.filters
            .iter()
            .filter_map(move |s| filt(Owner::Channel(ci), s))
    });
    shared.chain(own).collect()
}

/// [`realize`], rounding to the output's decimals only if `round` (unrounded, the
/// correction shows the solve's own sensitivity to the data).
#[allow(clippy::too_many_arguments)]
fn realize_with(
    freqs: &[f64],
    channels: &[ChannelRegion],
    ideal: &Ideal,
    c: &Constraints,
    mode: ChannelMode,
    round: bool,
    engine: Engine,
    previous: Option<(&Correction, f64)>,
    stop: Stop<'_>,
) -> Option<Realized> {
    let nch = channels.len();
    assert_eq!(ideal.curves_db.len(), nch, "one ideal per channel");
    assert!(
        c.per_channel || mode == ChannelMode::Global,
        "{mode:?} needs an output with per-channel filters"
    );
    let (lo, hi) = bank_range(freqs, channels, c);
    let n = c.max_filters;
    let density = channels.first().map_or(&[][..], |ch| ch.bank_density);
    // Every filter of the bank.
    let mut fl: Vec<Filt> = Vec::new();
    let mut add = |owner: Owner, bank: &[Member], lim: f64| {
        let (glo, ghi) = (c.gain_min_db.max(-lim), c.gain_max_db.min(lim));
        fl.extend(
            bank.iter()
                .map(|&(kind, f0, q)| bank_filt(owner, kind, f0, q, glo, ghi)),
        );
    };
    let open = f64::INFINITY;
    let mut per_ch_ranges: Vec<(f64, f64)> = Vec::new();
    match mode {
        ChannelMode::PerChannel | ChannelMode::LinkedHf { .. } => {
            for (ci, ch) in channels.iter().enumerate() {
                let single = std::slice::from_ref(ch);
                let (ch_lo, ch_hi) = bank_range(freqs, single, c);
                let dips = dip_protection(freqs, single);
                let bank = layout(ch_lo, ch_hi, n, c.shelves, ch.bank_density, &dips, c);
                add(Owner::Channel(ci), &bank, open);
                per_ch_ranges.push((ch_lo, ch_hi));
            }
        }
        ChannelMode::Global => {
            let dips = dip_protection(freqs, channels);
            add(
                Owner::Shared,
                &layout(lo, hi, n, c.shelves, density, &dips, c),
                open,
            );
        }
        // A shared bank, and a coarse bank of small trims per channel.
        ChannelMode::GlobalResidual => {
            let dips = dip_protection(freqs, channels);
            let r = if n < 2 { 0 } else { (n / 4).max(1) };
            add(
                Owner::Shared,
                &layout(lo, hi, n - r, c.shelves, density, &dips, c),
                open,
            );
            let trims = layout(lo, hi, r, false, density, &[], c);
            for ci in 0..nch {
                add(Owner::Channel(ci), &trims, RESIDUAL_GAIN_DB);
            }
        }
    }
    let (pts, f) = dense_points(freqs, &vec![true; freqs.len().saturating_sub(1)]);
    let regions: Vec<Region> = channels
        .iter()
        .map(|ch| Region::from_channel(freqs, ch).densify(&pts))
        .collect();
    // The bank is one seed of the fit, in which every filter's frequency, gain and Q
    // move (see [`fit`]). Channels that share no filter are fitted each on their own.
    let all =
        |owner: Owner| -> Vec<usize> { (0..fl.len()).filter(|&k| fl[k].owner == owner).collect() };
    let parts: Vec<fit::Part> = if fl.iter().any(|f| f.owner == Owner::Shared) {
        vec![fit::Part {
            regions: (0..nch).collect(),
            filters: (0..fl.len()).collect(),
            f_range: (lo, hi),
        }]
    } else {
        (0..nch)
            .map(|ci| fit::Part {
                regions: vec![ci],
                filters: all(Owner::Channel(ci)),
                f_range: per_ch_ranges.get(ci).copied().unwrap_or((lo, hi)),
            })
            .collect()
    };
    let on_grid: Vec<usize> = (0..pts.len())
        .filter(|&k| matches!(pts[k], Pt::Grid(_)))
        .collect();
    // Each channel's ideal curve as the fit's first aim, under the channel's limits.
    let aims: Vec<Region> = (0..nch)
        .map(|ci| {
            let w = |i: usize| {
                if channels[ci].in_range[i] {
                    1.0
                } else {
                    fit::OUTSIDE_WEIGHT
                }
            };
            let t = &ideal.curves_db[ci];
            Region {
                a: (0..freqs.len()).map(|i| w(i) * t[i] * t[i]).collect(),
                b: (0..freqs.len()).map(|i| -w(i) * t[i]).collect(),
                v: (0..freqs.len()).map(w).collect(),
                lo: on_grid.iter().map(|&k| regions[ci].lo[k]).collect(),
                hi: on_grid.iter().map(|&k| regions[ci].hi[k]).collect(),
            }
        })
        .collect();
    let before = previous.map(|(p, floor)| (bank_of(p, c), floor));
    let kept = fit::refine(
        &fit::Job {
            grid: freqs,
            dense: &f,
            on_grid: &on_grid,
            fs: c.sample_rate,
            regions: &regions,
            aims: &aims,
            q_range: (c.q_min.max(fit::FIT_Q_MIN), c.q_max.min(fit::FIT_Q_MAX)),
            engine,
            previous: before.as_ref().map(|(b, floor)| (&b[..], *floor)),
        },
        &mut fl,
        &parts,
        stop,
    )?;
    // A channel whose previous filters were kept: nothing below touches them.
    let mut fixed = vec![false; nch];
    let mut fixed_filter = vec![false; fl.len()];
    for (part, &same) in parts.iter().zip(&kept) {
        for &r in &part.regions {
            fixed[r] = same;
        }
        for &k in &part.filters {
            fixed_filter[k] = same;
        }
    }
    if round {
        for (fi, _) in fl.iter_mut().zip(&fixed_filter).filter(|(_, same)| !**same) {
            let s = c.quantize(fi.spec());
            let (f0, mut q) = s.f0_q();
            if fi.kind == Kind::Peak && f0 < fit::LOW_BAND_HZ {
                let max_q = fit::low_band_q_max(f0, c.sample_rate);
                if q > max_q {
                    q = match c.q_decimals {
                        Some(d) => {
                            let p = 10f64.powi(d as i32);
                            (max_q * p).floor() / p
                        }
                        None => max_q,
                    }
                    .max(c.q_min);
                }
            }
            fi.v = [f0, s.gain_db(), q];
        }
    }
    enforce_limits(freqs, channels, c, &mut fl, &fixed, stop);
    if stop() {
        return None;
    }
    if round || fixed.contains(&true) {
        // A 0 dB peaking filter is no filter at all.
        fl.retain(|fi| fi.v[1] != 0.0);
    }
    let mut realized = build(freqs, channels, ideal, c, mode, &fl);
    if let Some((prev, _)) = previous
        && !fixed.is_empty()
        && fixed.iter().all(|&f| f)
    {
        // Kept exactly: the last correction as it was, level trims and preamp
        // included. `build` recomputes the trims from the new measurements'
        // anchors, which would move the correction under the floor.
        realized.correction = prev.clone();
    }
    Some(realized)
}

/// Points per octave of the grid [`enforce_limits`] checks.
const LIMIT_CHECK_PPO: f64 = 384.0;
/// How far past a limit the emitted correction may sit, dB: a filter skirt this small is
/// inaudible, while chasing smaller ones with gain steps costs the fit (at 1e-6 dB the
/// laptop fixture lost 0.13 dB RMS; at 0.04 dB it loses 0.017 dB).
const LIMIT_SLACK_DB: f64 = 0.04;

/// Every rate an output may play at: a filter file states no rate, and each host
/// computes the filters at its own, so the headroom must hold at all of them.
pub const PLAYBACK_RATES: [f64; 6] = [44_100.0, 48_000.0, 88_200.0, 96_000.0, 176_400.0, 192_000.0];

/// The most a correction may lift at `f` outside the solve's grid `first..=last` (Hz),
/// dB: the edge's own limit (`hi_first`, `hi_last`) continued and tapered toward 0 dB,
/// in proportion to the frequency under the grid (0 dB at DC) and inversely over it. A
/// peak at an edge falls off faster than this; a shelf still lifting where nothing is
/// heard does not, and would only cost headroom. A cut there costs nothing and is free.
#[must_use]
pub fn outside_hi_db(f: f64, first: f64, last: f64, hi_first: f64, hi_last: f64) -> f64 {
    if f < first {
        hi_first.max(0.0) * (f / first).max(0.0)
    } else {
        hi_last.max(0.0) * last / f.max(last)
    }
}

/// Points under the solve's grid, ascending: DC, then `per_octave` to the octave from
/// 1/64 of its first frequency (0.3 Hz under 20 Hz).
fn below_grid(first: f64, per_octave: f64) -> Vec<f64> {
    let n = (6.0 * per_octave).ceil() as usize;
    std::iter::once(0.0)
        .chain(
            (1..=n)
                .rev()
                .map(|k| first * 2f64.powf(-(k as f64) / per_octave)),
        )
        .collect()
}

/// The limit penalty in `solve_gains` keeps the fit inside each frequency's limits only
/// approximately, and rounding moves it again, so this last step makes the emitted
/// filters respect them exactly (§7.2): on a dense grid (between two solve-grid points the
/// tighter of their limits holds), while any channel's combined filters pass a limit, the
/// filter pushing furthest past it at the worst point is moved toward 0 dB, by at least
/// one rounding step. Only the filters' gains change, never toward a larger magnitude.
/// A channel marked in `fixed` is left as it is.
fn enforce_limits(
    freqs: &[f64],
    channels: &[ChannelRegion],
    c: &Constraints,
    fl: &mut [Filt],
    fixed: &[bool],
    stop: Stop<'_>,
) {
    if freqs.len() < 2 || fl.is_empty() {
        return;
    }
    let (f_lo, f_hi) = (freqs[0], freqs[freqs.len() - 1]);
    // The grid, then under it down to DC and over it up to Nyquist, where a lift holds
    // to the edge's limit tapered ([`outside_hi_db`]) and a cut is free.
    let inside = ((f_hi / f_lo).log2() * LIMIT_CHECK_PPO).ceil() as usize + 1;
    let mut dense = below_grid(f_lo, LIMIT_CHECK_PPO / 8.0);
    dense.extend((0..inside).map(|k| f_lo * (f_hi / f_lo).powf(k as f64 / (inside - 1) as f64)));
    let nyquist = 0.4999 * c.sample_rate;
    if nyquist > f_hi {
        let m = ((nyquist / f_hi).log2() * LIMIT_CHECK_PPO).ceil() as usize;
        dense.extend((1..=m).map(|k| f_hi * (nyquist / f_hi).powf(k as f64 / m as f64)));
    }
    let n = dense.len();
    // Each dense point's limits per channel: the tighter of its two neighbours'.
    let near: Vec<(usize, usize)> = dense
        .iter()
        .map(|&f| {
            let j = freqs.partition_point(|&g| g < f).min(freqs.len() - 1);
            if freqs[j] == f || j == 0 {
                (j, j)
            } else {
                (j - 1, j)
            }
        })
        .collect();
    let lim: Vec<(Vec<f64>, Vec<f64>)> = channels
        .iter()
        .map(|ch| {
            let (lo, hi) = crate::target::toward_limits(freqs, ch);
            let last = freqs.len() - 1;
            dense
                .iter()
                .zip(&near)
                .map(|(&f, &(a, b))| {
                    if f < f_lo || f > f_hi {
                        (
                            f64::NEG_INFINITY,
                            outside_hi_db(f, f_lo, f_hi, hi[0], hi[last]),
                        )
                    } else {
                        (lo[a].max(lo[b]), hi[a].min(hi[b]))
                    }
                })
                .unzip()
        })
        .collect();
    let g = Grid::new(&dense, c.sample_rate);
    // Steps per dB of the output's gain rounding (as `Constraints::quantize` rounds).
    let per_db = c.gain_decimals.map(|d| 10f64.powi(d as i32));
    let mut db: Vec<Vec<f64>> = fl.iter().map(|fi| fi.db(&g)).collect();
    let mut total = vec![0.0; n];
    for _ in 0..4 * fl.len() + 64 {
        if stop() {
            return;
        }
        // The worst violation: (amount, channel, point, too high).
        let mut worst: Option<(f64, usize, usize, bool)> = None;
        for (ci, (lo, hi)) in lim.iter().enumerate() {
            if fixed[ci] {
                continue;
            }
            total.fill(0.0);
            for (fi, d) in fl.iter().zip(&db) {
                if fi.applies(ci) {
                    for (t, x) in total.iter_mut().zip(d) {
                        *t += x;
                    }
                }
            }
            for k in 0..n {
                for (amount, high) in [(total[k] - hi[k], true), (lo[k] - total[k], false)] {
                    if amount > LIMIT_SLACK_DB && worst.is_none_or(|w| amount > w.0) {
                        worst = Some((amount, ci, k, high));
                    }
                }
            }
        }
        let Some((amount, ci, k, high)) = worst else {
            return;
        };
        // The filter pushing furthest in the offending direction at that point.
        let sign = if high { 1.0 } else { -1.0 };
        let Some(i) = (0..fl.len())
            .filter(|&i| fl[i].applies(ci) && sign * db[i][k] > 0.0)
            .max_by(|&a, &b| (sign * db[a][k]).total_cmp(&(sign * db[b][k])))
        else {
            return;
        };
        let gain = fl[i].v[1];
        // Response in dB scales about linearly with gain: shrink by the share needed,
        // then round toward 0 dB and always move at least one step.
        let share = (amount / (sign * db[i][k])).min(1.0);
        let mut new = gain * (1.0 - share);
        if let Some(m) = per_db {
            let (from, to) = ((gain * m).round(), (new * m).trunc());
            let to = if to.abs() < from.abs() {
                to
            } else {
                from - from.signum()
            };
            new = to / m;
        }
        fl[i].v[1] = new;
        db[i] = fl[i].db(&g);
    }
}

fn build(
    freqs: &[f64],
    channels: &[ChannelRegion],
    ideal: &Ideal,
    c: &Constraints,
    mode: ChannelMode,
    fl: &[Filt],
) -> Realized {
    let quietest = channels
        .iter()
        .map(|ch| ch.anchor_db)
        .fold(f64::INFINITY, f64::min);
    let mut corr = Correction {
        mode,
        preamp_db: 0.0,
        shared: fl
            .iter()
            .filter(|f| f.owner == Owner::Shared)
            .map(Filt::spec)
            .collect(),
        channels: channels
            .iter()
            .enumerate()
            .map(|(ci, ch)| ChannelCorrection {
                name: ch.name.clone(),
                gain_db: if c.per_channel {
                    quietest - ch.anchor_db
                } else {
                    0.0
                },
                // Inter-channel delay is not measured yet.
                delay_ms: 0.0,
                filters: fl
                    .iter()
                    .filter(|f| f.owner == Owner::Channel(ci))
                    .map(Filt::spec)
                    .collect(),
            })
            .collect(),
    };
    corr.preamp_db = playback_preamp_db(&corr, &PLAYBACK_RATES);
    let channels = channels
        .iter()
        .enumerate()
        .map(|(ci, ch)| {
            let offset = corr.preamp_db + corr.channels[ci].gain_db;
            let curve: Vec<f64> = corr
                .response_db(ci, c.sample_rate, freqs)
                .iter()
                .map(|x| x - offset)
                .collect();
            let (mut num, mut den) = (0.0, 0.0);
            for (((&inside, &w), &cv), &id) in ch
                .in_range
                .iter()
                .zip(&ch.weight)
                .zip(&curve)
                .zip(&ideal.curves_db[ci])
            {
                if inside {
                    num += w * (cv - id).powi(2);
                    den += w;
                }
            }
            ChannelReport {
                name: ch.name.clone(),
                error_vs_target_db: ch.rms_error_db(&curve),
                error_vs_ideal_db: if den > 0.0 { (num / den).sqrt() } else { 0.0 },
            }
        })
        .collect();
    Realized {
        correction: corr,
        channels,
    }
}

/// `−(largest positive gain of any channel's whole correction) − 0.5 dB` (§7.2), over every
/// frequency the output passes: DC and Nyquist exactly (where a low or a high shelf reaches
/// its full gain), a 192 points/octave grid from 1 Hz (or `f_lo` if lower) to just under
/// Nyquist, and every filter's own frequency, each local maximum refined by golden-section
/// search.
/// [`preamp_db`] that holds at every rate of `rates`: the lowest of them, from DC.
#[must_use]
pub fn playback_preamp_db(corr: &Correction, rates: &[f64]) -> f64 {
    rates
        .iter()
        .map(|&fs| preamp_db(corr, fs, 1.0))
        .fold(f64::INFINITY, f64::min)
}

pub fn preamp_db(corr: &Correction, fs: f64, f_lo: f64) -> f64 {
    let mut probe = log_grid(f_lo.clamp(1e-3, 1.0), 0.4999 * fs, 192);
    for ch in 0..corr.channels.len() {
        probe.extend(corr.filters_for(ch).iter().map(|s| s.f0_q().0));
    }
    probe.retain(|&f| f > 0.0 && f < 0.5 * fs);
    probe.sort_by(f64::total_cmp);
    probe.dedup();
    let mut peak: f64 = 0.0;
    for ch in 0..corr.channels.len() {
        let ch_filters = &corr.channels[ch].filters;
        let mut polys = Vec::with_capacity(corr.shared.len() + ch_filters.len());
        for &s in &corr.shared {
            polys.push(Mag2Poly::from_biquad(Biquad::new(s, fs)));
        }
        for &s in ch_filters {
            polys.push(Mag2Poly::from_biquad(Biquad::new(s, fs)));
        }
        let trim = corr.channels[ch].gain_db;
        let at = |f: f64| -> f64 {
            let ti = four_sin2_scalar(f, fs);
            let mut ratio = 1.0;
            for chunk in polys.chunks(8) {
                let (mut num, mut den) = (1.0, 1.0);
                for p in chunk {
                    let (nn, dd) = p.eval_pair(ti);
                    num *= nn;
                    den *= dd;
                }
                ratio *= num / den;
            }
            ten_log10_scalar(ratio) + trim
        };
        peak = peak.max(at(0.0)).max(at(0.5 * fs));
        let r = eval_polys_db(&polys, &probe, fs, trim);
        for i in 0..r.len() {
            peak = peak.max(r[i]);
            let left = i == 0 || r[i] >= r[i - 1];
            let right = i + 1 == r.len() || r[i] >= r[i + 1];
            if !(left && right) || r[i] <= 0.0 {
                continue;
            }
            // Golden-section search for the true maximum between the neighbours.
            let (mut a, mut b) = (
                probe[i.saturating_sub(1)].ln(),
                probe[(i + 1).min(r.len() - 1)].ln(),
            );
            let k = 0.5 * (5f64.sqrt() - 1.0);
            for _ in 0..60 {
                let (x1, x2) = (b - k * (b - a), a + k * (b - a));
                if at(x1.exp()) < at(x2.exp()) {
                    a = x1;
                } else {
                    b = x2;
                }
            }
            peak = peak.max(at((0.5 * (a + b)).exp()));
        }
    }
    -peak - PREAMP_MARGIN_DB
}

pub mod fit;
#[cfg(test)]
mod tests;
