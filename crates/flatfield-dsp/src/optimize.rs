//! PEQ correction optimizer (SPEC §7.3, §7.5 "perfection pipeline", §7.5.1 channel modes).
//!
//! The error of a correction `C` for one channel is the weighted sum over every position
//! `p` and grid point `f` of `w(f)·v_p·(d_p(f) + C(f))²`, where `d_p` is that position's
//! deviation from the target (see [`crate::target::prepare`]). Positions are never
//! collapsed into one curve; the sum is evaluated from per-frequency moments
//! (`Σv·d²`, `Σv·d`, `Σv`), which is exact. The §7.2 limits on the combined correction
//! (`min_db ≤ C ≤ max_db` per frequency) are enforced by a stiff quadratic penalty.
//!
//! Algorithm: every solve is a fixed bank of peaking filters whose gains alone are
//! solved, as a bounded, regularized least-squares problem ([`solve_gains`]; Eilers &
//! Marx 1996 for the difference penalty). No step chooses which filters to place, so the
//! answer moves continuously with the data (fault #17). [`ideal`] solves a fine bank
//! (1/6 octave, at [`IDEAL_FS`]): the theoretical best, for display and the
//! "vs ideal" report. [`realize`] re-solves under each output's own limits: a bank of
//! exactly the output's filter count, spaced over the correction range by the scenario's
//! fixed density table ([`crate::target::Rules::bank_density`]) with Q matched to the local
//! spacing (as a graphic EQ), fitted to the per-spot data, then rounded to the output's
//! decimals. Rationale and references: `docs/dsp-rationale.md`, "Correction
//! optimizer".

use crate::biquad::{Biquad, FilterSpec};
use crate::correction::{ChannelCorrection, ChannelMode, Constraints, Correction};
use crate::response::log_grid;
use crate::target::{BankDensity, ChannelRegion, WEIGHT_FLOOR};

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
/// Linked-HF unties the channels where their boost limits differ: fully tied up to
/// [`UNTIE_FROM_DB`] of difference, fully free from [`UNTIE_TO_DB`], smoothly between.
pub const UNTIE_FROM_DB: f64 = 2.0;
pub const UNTIE_TO_DB: f64 = 3.0;
/// The limits' difference counts this far either side of a point, octaves.
pub const UNTIE_REACH_OCT: f64 = 0.5;

/// Weight in `[0, 1]` of the Linked-HF tie at a point where the channels' boost limits
/// span `spread` dB. One shared curve must stay under every channel's boost limit, so where
/// one channel's spots disagree (a low limit) the tie would cap the other channel's boost
/// too, though its own spots agree. Where the limits differ by more than
/// [`UNTIE_TO_DB`] each channel follows its own data under its own limit; the weight
/// falls smoothly (cubic smoothstep) so the solve moves continuously with the data.
pub fn tie_weight(spread: f64) -> f64 {
    if spread.is_nan() || spread >= UNTIE_TO_DB {
        return 0.0;
    }
    let t = ((spread - UNTIE_FROM_DB) / (UNTIE_TO_DB - UNTIE_FROM_DB)).clamp(0.0, 1.0);
    1.0 - t * t * (3.0 - 2.0 * t)
}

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
enum Kind {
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

/// `u = e^{−jω} − 1` and `u²` at each grid point for one sample rate.
struct Grid {
    fs: f64,
    u: Vec<(f64, f64)>,
    u2: Vec<(f64, f64)>,
}

impl Grid {
    fn new(freqs: &[f64], fs: f64) -> Self {
        let u: Vec<(f64, f64)> = freqs
            .iter()
            .map(|&f| {
                let w = 2.0 * std::f64::consts::PI * f / fs;
                (-2.0 * (0.5 * w).sin().powi(2), -w.sin())
            })
            .collect();
        let u2 = u
            .iter()
            .map(|&(r, i)| (r * r - i * i, 2.0 * r * i))
            .collect();
        Grid { fs, u, u2 }
    }

    fn len(&self) -> usize {
        self.u.len()
    }
}

/// Magnitude in dB of one cookbook section at every grid point. Each polynomial
/// `c0 + c1·z⁻¹ + c2·z⁻²` is evaluated as `(c0+c1+c2) + (c1+2c2)·u + c2·u²` with
/// `u = z⁻¹ − 1`: low-frequency sections have their zeros and poles near `z = 1`, where the
/// plain `cos ω` form loses most of its digits (a 40 Hz section at 192 kHz came out with
/// ~1e-3 dB of noise, enough to stall the optimizer); this form keeps them.
fn filt_db(spec: FilterSpec, g: &Grid, out: &mut [f64]) {
    filt_mag2(spec, g, out);
    for o in out.iter_mut() {
        *o = 10.0 * o.log10();
    }
}

/// `|H|²` of one section at every grid point (see [`filt_db`]).
fn filt_mag2(spec: FilterSpec, g: &Grid, out: &mut [f64]) {
    let b = Biquad::new(spec, g.fs);
    let mag2 = |c0: f64, c1: f64, c2: f64, u: (f64, f64), u2: (f64, f64)| {
        let (s0, s1) = (c0 + c1 + c2, c1 + 2.0 * c2);
        let re = s0 + s1 * u.0 + c2 * u2.0;
        let im = s1 * u.1 + c2 * u2.1;
        re * re + im * im
    };
    for ((o, &u), &u2) in out.iter_mut().zip(&g.u).zip(&g.u2) {
        let num = mag2(b.b0, b.b1, b.b2, u, u2);
        let den = mag2(1.0, b.a1, b.a2, u, u2);
        *o = num / den;
    }
}

/// One channel's error as per-frequency moments: cost at `f` for correction `c` is
/// `a + 2·b·c + v·c²` plus the limit penalty. `v` and `a`, `b` carry the frequency weight.
/// Where `tie` is non-zero (Linked-HF above the link), this channel's filters must add up
/// to the same curve as every other tied channel's filters, held by the same penalty as
/// the limits times the tie weight, so the channels' corrections there are identical
/// (§7.5.1) except where their boost limits differ (see [`tie_weight`]).
struct Region {
    a: Vec<f64>,
    b: Vec<f64>,
    v: Vec<f64>,
    lo: Vec<f64>,
    hi: Vec<f64>,
    /// Empty, or one tie weight in `[0, 1]` per point.
    tie: Vec<f64>,
}

impl Region {
    fn from_channel(ch: &ChannelRegion) -> Self {
        let n = ch.weight.len();
        let (mut a, mut b) = (vec![0.0; n], vec![0.0; n]);
        for (d, &v) in ch.deviation_db.iter().zip(&ch.position_weights) {
            for i in 0..n {
                a[i] += ch.weight[i] * v * d[i] * d[i];
                b[i] += ch.weight[i] * v * d[i];
            }
        }
        // Below the weight floor the missing weight holds the correction at 0 dB: there
        // the data say little, so the answer must not float on side effects.
        let floor = WEIGHT_FLOOR;
        let v = ch
            .weight
            .iter()
            .zip(&ch.in_range)
            .map(|(&w, &inr)| if inr { w.max(floor) } else { w })
            .collect();
        Region {
            a,
            b,
            v,
            lo: ch.min_db.clone(),
            hi: ch.max_db.clone(),
            tie: Vec::new(),
        }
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
            tie: Vec::new(),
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

/// Solve the symmetric positive-definite `m·x = rhs` by Cholesky; `None` if not PD.
fn cholesky_solve(m: &mut [f64], rhs: &[f64], n: usize) -> Option<Vec<f64>> {
    for j in 0..n {
        let mut s = m[j * n + j];
        for k in 0..j {
            s -= m[j * n + k] * m[j * n + k];
        }
        if s.is_nan() || s <= 0.0 {
            return None;
        }
        let d = s.sqrt();
        m[j * n + j] = d;
        for i in j + 1..n {
            let mut s = m[i * n + j];
            for k in 0..j {
                s -= m[i * n + k] * m[j * n + k];
            }
            m[i * n + j] = s / d;
        }
    }
    let mut y = vec![0.0; n];
    for i in 0..n {
        let mut s = rhs[i];
        for k in 0..i {
            s -= m[i * n + k] * y[k];
        }
        y[i] = s / m[i * n + i];
    }
    for i in (0..n).rev() {
        let mut s = y[i];
        for k in i + 1..n {
            s -= m[k * n + i] * y[k];
        }
        y[i] = s / m[i * n + i];
    }
    y.iter().all(|x| x.is_finite()).then_some(y)
}

/// Dot product with four independent accumulators (lets the compiler vectorize).
fn dot4(a: &[f64], b: &[f64]) -> f64 {
    let mut acc = [0.0; 4];
    let ((ca, ra), (cb, rb)) = (a.as_chunks::<4>(), b.as_chunks::<4>());
    let tail: f64 = ra.iter().zip(rb).map(|(x, y)| x * y).sum();
    for (x, y) in ca.iter().zip(cb) {
        for k in 0..4 {
            acc[k] += x[k] * y[k];
        }
    }
    acc.iter().sum::<f64>() + tail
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
/// ties plus `rg·Σg²` and `rd·Σ(g_{k+1} − g_k)²` along each of `chains`, the limits by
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
    if nf == 0 {
        return !stop();
    }
    let applies: Vec<Vec<usize>> = (0..regions.len())
        .map(|r| (0..nf).filter(|&k| fl[k].applies(r)).collect())
        .collect();
    let (lo, hi): (Vec<f64>, Vec<f64>) = fl.iter().map(|f| (f.lo[1], f.hi[1])).unzip();
    // The tied channels (each owns every filter that applies to it) and the tie weight
    // `w` at each point (the same for all of them).
    let tied_r: Vec<usize> = (0..regions.len())
        .filter(|&r| !regions[r].tie.is_empty())
        .collect();
    for &r in &tied_r {
        assert!(
            applies[r].iter().all(|&k| fl[k].owner == Owner::Channel(r)),
            "a tied channel owns all its filters"
        );
    }
    let nt = tied_r.len() as f64;
    let w: Vec<f64> = tied_r
        .first()
        .map_or(vec![0.0; n], |&r| regions[r].tie.clone());
    let sum = |db: &[Vec<f64>], idx: &[usize]| -> Vec<f64> {
        let mut c = vec![0.0; n];
        for &k in idx {
            for (ci, x) in c.iter_mut().zip(&db[k]) {
                *ci += x;
            }
        }
        c
    };
    // The tie: each tied channel's curve minus the tied channels' mean curve. Its square,
    // times the penalty and `w`, is the tie's cost.
    let tie_residuals = |db: &[Vec<f64>]| -> Vec<Vec<f64>> {
        let os: Vec<Vec<f64>> = tied_r.iter().map(|&r| sum(db, &applies[r])).collect();
        os.iter()
            .map(|o| {
                (0..n)
                    .map(|i| o[i] - os.iter().map(|p| p[i]).sum::<f64>() / nt)
                    .collect()
            })
            .collect()
    };
    // The first point the tie weighs (the cross terms are summed from there).
    let w0 = w.iter().position(|&x| x > 0.0).unwrap_or(n);
    // Position of region `r` among the tied ones.
    let tied_at = |r: usize| tied_r.iter().position(|&t| t == r);
    // Cost of per-filter dB responses `db` (true or modelled) at gains `x`.
    let cost = |db: &[Vec<f64>], x: &[f64], pen: f64| -> f64 {
        let d: f64 = chains
            .iter()
            .flat_map(|ch| ch.windows(2).map(|w| (x[w[1]] - x[w[0]]).powi(2)))
            .sum();
        let mut t = rg * x.iter().map(|v| v * v).sum::<f64>() + rd * d;
        for (r, reg) in regions.iter().enumerate() {
            let c = sum(db, &applies[r]);
            t += (0..n).map(|i| reg.cost_at(i, c[i], pen)).sum::<f64>();
        }
        t + pen
            * tie_residuals(db)
                .iter()
                .map(|e| e.iter().zip(&w).map(|(e, w)| w * e * e).sum::<f64>())
                .sum::<f64>()
    };
    let db_of = |x: &[f64]| -> Vec<Vec<f64>> {
        fl.iter()
            .zip(x)
            .map(|(f, &gain)| {
                Filt {
                    v: [f.v[0], gain, f.v[2]],
                    ..*f
                }
                .db(g)
            })
            .collect()
    };
    let mut jac = vec![0.0; nf * n];
    let mut a = vec![0.0; nf * nf];
    let mut grad = vec![0.0; nf];
    let mut hj = vec![0.0; n];
    let mut x: Vec<f64> = fl.iter().map(|f| f.v[1]).collect();
    for pen in [SOFT, STIFF] {
        let mut db = db_of(&x);
        let mut now = cost(&db, &x, pen);
        for _ in 0..BANK_ITERS {
            if stop() {
                return false;
            }
            const H: f64 = 1e-4;
            let up: Vec<f64> = x.iter().map(|v| v + H).collect();
            let db1 = db_of(&up);
            for k in 0..nf {
                for ((o, a), b) in jac[k * n..(k + 1) * n].iter_mut().zip(&db1[k]).zip(&db[k]) {
                    *o = (a - b) / H;
                }
            }
            // Each filter's own second-order term (its response depends on its gain
            // alone), weighted by the residual: with it the steps are Newton steps, not
            // Gauss–Newton ones, which crawl where the residual stays large (positions
            // that disagree). Only its convex part is kept, so every model stays convex.
            const H2: f64 = 1e-2;
            let (dp, dm) = (
                db_of(&x.iter().map(|v| v + H2).collect::<Vec<_>>()),
                db_of(&x.iter().map(|v| v - H2).collect::<Vec<_>>()),
            );
            let d2 = |k: usize, i: usize| (dp[k][i] - 2.0 * db[k][i] + dm[k][i]) / (H2 * H2);
            let mut curv = vec![0.0; nf];
            for (r, reg) in regions.iter().enumerate() {
                let c = sum(&db, &applies[r]);
                let gv: Vec<f64> = (0..n).map(|i| reg.normal_at(i, c[i], pen).1).collect();
                for &k in &applies[r] {
                    curv[k] += (0..n).map(|i| gv[i] * d2(k, i)).sum::<f64>();
                }
            }
            for (p, e) in tie_residuals(&db).iter().enumerate() {
                for &k in &applies[tied_r[p]] {
                    curv[k] += pen * (0..n).map(|i| w[i] * e[i] * d2(k, i)).sum::<f64>();
                }
            }
            for v in &mut curv {
                *v = v.max(0.0);
            }
            let bend =
                |y: &[f64]| -> f64 { (0..nf).map(|k| curv[k] * (y[k] - x[k]).powi(2)).sum() };
            // The model: filter k's response is `db[k] + jac[k]·(y[k] − x[k])`.
            let model = |y: &[f64]| -> Vec<Vec<f64>> {
                (0..nf)
                    .map(|k| {
                        let d = y[k] - x[k];
                        db[k]
                            .iter()
                            .zip(&jac[k * n..(k + 1) * n])
                            .map(|(b, j)| b + j * d)
                            .collect()
                    })
                    .collect()
            };
            let mut y = x.clone();
            let mut mdb = db.clone();
            let mut mnow = now;
            for _ in 0..INNER_ITERS {
                if stop() {
                    return false;
                }
                a.fill(0.0);
                grad.fill(0.0);
                let mut add = |idx: &[usize], hv: &[f64], gv: &[f64]| {
                    for (p, &k) in idx.iter().enumerate() {
                        let jk = &jac[k * n..(k + 1) * n];
                        grad[k] += dot4(jk, gv);
                        for ((o, j), h) in hj.iter_mut().zip(jk).zip(hv) {
                            *o = j * h;
                        }
                        for &m in &idx[p..] {
                            let v = dot4(&hj, &jac[m * n..(m + 1) * n]);
                            a[k * nf + m] += v;
                            if m != k {
                                a[m * nf + k] += v;
                            }
                        }
                    }
                };
                // The tie: residual `e_s` of channel `s` moves with filter `k` of channel
                // `s` as `(δ_rs − 1/T)·J_k` in every `e_r`, so (as `Σ_r e_r = 0`) the
                // half-gradient is `pen·Σ w·J_k·e_s` and the curvature between `k` of `s`
                // and `m` of `t` is `pen·(δ_st − 1/T)·Σ w·J_k·J_m`. A tied channel owns
                // all its filters, so its own (`s = t`) part joins the channel's error
                // terms point by point; only the cross terms need their own pass.
                let es = tie_residuals(&mdb);
                for (r, reg) in regions.iter().enumerate() {
                    let c = sum(&mdb, &applies[r]);
                    let (mut hv, mut gv): (Vec<f64>, Vec<f64>) =
                        (0..n).map(|i| reg.normal_at(i, c[i], pen)).unzip();
                    if let Some(p) = tied_at(r) {
                        for i in 0..n {
                            hv[i] += pen * (1.0 - 1.0 / nt) * w[i];
                            gv[i] += pen * w[i] * es[p][i];
                        }
                    }
                    add(&applies[r], &hv, &gv);
                }
                for (p, &s) in tied_r.iter().enumerate() {
                    for &k in &applies[s] {
                        let jk = &jac[k * n..(k + 1) * n];
                        for ((o, j), wi) in hj.iter_mut().zip(jk).zip(&w) {
                            *o = -pen / nt * j * wi;
                        }
                        for &t in &tied_r[p + 1..] {
                            for &m in &applies[t] {
                                let v = dot4(&hj[w0..], &jac[m * n + w0..(m + 1) * n]);
                                a[k * nf + m] += v;
                                a[m * nf + k] += v;
                            }
                        }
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
                let neg: Vec<f64> = grad.iter().map(|v| -v).collect();
                let Some(step) = cholesky_solve(&mut a, &neg, nf) else {
                    break;
                };
                // Backtrack on the model (cheap: no filter is evaluated).
                let mut t = 1.0;
                let accepted = loop {
                    let trial: Vec<f64> = (0..nf)
                        .map(|k| (y[k] + t * step[k]).clamp(lo[k], hi[k]))
                        .collect();
                    let tdb = model(&trial);
                    let tc = cost(&tdb, &trial, pen) + bend(&trial);
                    if tc < mnow {
                        break Some((trial, tdb, tc));
                    }
                    t *= 0.5;
                    if t < 1e-6 {
                        break None;
                    }
                };
                let Some((trial, tdb, tc)) = accepted else {
                    break;
                };
                let moved = (0..nf).map(|k| (trial[k] - y[k]).abs()).fold(0.0, f64::max);
                (y, mdb, mnow) = (trial, tdb, tc);
                if moved < 1e-9 {
                    break;
                }
            }
            // Step to the model's minimum on the true responses, backtracking.
            let mut t = 1.0;
            let accepted = loop {
                let trial: Vec<f64> = (0..nf).map(|k| x[k] + t * (y[k] - x[k])).collect();
                let tdb = db_of(&trial);
                let tc = cost(&tdb, &trial, pen);
                if tc < now {
                    break Some((trial, tdb, tc));
                }
                t *= 0.5;
                if t < 1e-4 {
                    break None;
                }
            };
            let Some((trial, tdb, tc)) = accepted else {
                break;
            };
            let moved = (0..nf).map(|k| (trial[k] - x[k]).abs()).fold(0.0, f64::max);
            (x, db, now) = (trial, tdb, tc);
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
        let reg = Region::from_channel(ch);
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
    let used = |i: &usize| channels.iter().any(|ch| ch.in_range[*i]);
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
/// the output's own bank ([`layout`] over [`bank_range`]) solved against every channel's per-spot data
/// under the §7.2 limits, rounded as the output stores it. `ideal` is only the reference
/// of the "vs ideal" report.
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
    realize_with(freqs, channels, ideal, c, mode, true, stop)
}

/// [`realize`], rounding to the output's decimals only if `round` (unrounded, the
/// correction shows the solve's own sensitivity to the data).
fn realize_with(
    freqs: &[f64],
    channels: &[ChannelRegion],
    ideal: &Ideal,
    c: &Constraints,
    mode: ChannelMode,
    round: bool,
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
    let dips = dip_protection(freqs, channels);
    // Every filter of the bank, and one chain (neighbours in frequency) per owner.
    let mut fl: Vec<Filt> = Vec::new();
    let mut chains: Vec<Vec<usize>> = Vec::new();
    // The difference penalty runs along the peaking filters only.
    let mut add = |owner: Owner, bank: &[Member], lim: f64| {
        let (glo, ghi) = (c.gain_min_db.max(-lim), c.gain_max_db.min(lim));
        let mut chain = Vec::new();
        for &(kind, f0, q) in bank {
            fl.push(bank_filt(owner, kind, f0, q, glo, ghi));
            if kind == Kind::Peak {
                chain.push(fl.len() - 1);
            }
        }
        chains.push(chain);
    };
    let open = f64::INFINITY;
    match mode {
        ChannelMode::PerChannel => {
            let bank = layout(lo, hi, n, c.shelves, density, &dips, c);
            for ci in 0..nch {
                add(Owner::Channel(ci), &bank, open);
            }
        }
        ChannelMode::Global => add(
            Owner::Shared,
            &layout(lo, hi, n, c.shelves, density, &dips, c),
            open,
        ),
        // Each channel its own bank, tied to the same curve above the link (see
        // [`tie_weight`]), so every channel passes exactly `n` filters.
        ChannelMode::LinkedHf { .. } => {
            let bank = layout(lo, hi, n, c.shelves, density, &dips, c);
            for ci in 0..nch {
                add(Owner::Channel(ci), &bank, open);
            }
        }
        // A shared bank, and a coarse bank of small trims per channel.
        ChannelMode::GlobalResidual => {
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
    let tie_hz = match mode {
        ChannelMode::LinkedHf { link_hz } => Some(link_hz),
        _ => None,
    };
    let (pts, f) = dense_points(freqs, &vec![true; freqs.len().saturating_sub(1)]);
    let mut regions: Vec<Region> = channels
        .iter()
        .map(|ch| Region::from_channel(ch).densify(&pts))
        .collect();
    if let Some(link) = tie_hz {
        // The boost limits' spread at each point, then its largest value within
        // `UNTIE_REACH_OCT` either side: a bank filter is about that wide, so a narrower
        // gap in the tie could not be used (the tie on both sides holds the filters).
        let spread: Vec<f64> = (0..f.len())
            .map(|k| {
                let his = regions.iter().map(|r| r.hi[k]);
                his.clone().fold(f64::MIN, f64::max) - his.fold(f64::MAX, f64::min)
            })
            .collect();
        let reach = 2f64.powf(UNTIE_REACH_OCT);
        let tie: Vec<f64> = (0..f.len())
            .map(|k| {
                if f[k] <= link {
                    return 0.0;
                }
                let (a, b) = (
                    f.partition_point(|&x| x < f[k] / reach),
                    f.partition_point(|&x| x <= f[k] * reach),
                );
                tie_weight(spread[a..b].iter().copied().fold(f64::MIN, f64::max))
            })
            .collect();
        for r in &mut regions {
            r.tie.clone_from(&tie);
        }
    }
    let g = Grid::new(&f, c.sample_rate);
    if !solve_gains(&regions, &g, &mut fl, &chains, REG_GAIN, REG_DIFF, stop) {
        return None;
    }
    if round {
        for fi in &mut fl {
            let s = c.quantize(fi.spec());
            let (f0, q) = s.f0_q();
            fi.v = [f0, s.gain_db(), q];
        }
    }
    enforce_limits(freqs, channels, c, &mut fl, stop);
    if stop() {
        return None;
    }
    if round {
        // A 0 dB peaking filter is no filter at all.
        fl.retain(|fi| fi.v[1] != 0.0);
    }
    Some(build(freqs, channels, ideal, c, mode, &fl))
}

/// Points per octave of the grid [`enforce_limits`] checks.
const LIMIT_CHECK_PPO: f64 = 384.0;
/// How far past a limit the emitted correction may sit, dB: a filter skirt this small is
/// inaudible, while chasing smaller ones with gain steps costs the fit (at 1e-6 dB the
/// laptop fixture lost 0.13 dB RMS; at 0.04 dB it loses 0.017 dB).
const LIMIT_SLACK_DB: f64 = 0.04;

/// The limit penalty in `solve_gains` keeps the fit inside each frequency's limits only
/// approximately, and rounding moves it again, so this last step makes the emitted
/// filters respect them exactly (§7.2): on a dense grid (between two solve-grid points the
/// tighter of their limits holds), while any channel's combined filters pass a limit, the
/// filter pushing furthest past it at the worst point is moved toward 0 dB, by at least
/// one rounding step. Only the filters' gains change, never toward a larger magnitude.
fn enforce_limits(
    freqs: &[f64],
    channels: &[ChannelRegion],
    c: &Constraints,
    fl: &mut [Filt],
    stop: Stop<'_>,
) {
    if freqs.len() < 2 || fl.is_empty() {
        return;
    }
    let (f_lo, f_hi) = (freqs[0], freqs[freqs.len() - 1]);
    let n = ((f_hi / f_lo).log2() * LIMIT_CHECK_PPO).ceil() as usize + 1;
    let dense: Vec<f64> = (0..n)
        .map(|k| f_lo * (f_hi / f_lo).powf(k as f64 / (n - 1) as f64))
        .collect();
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
            near.iter()
                .map(|&(a, b)| {
                    (
                        ch.min_db[a].max(ch.min_db[b]),
                        ch.max_db[a].min(ch.max_db[b]),
                    )
                })
                .unzip()
        })
        .collect();
    let g = Grid::new(&dense, c.sample_rate);
    // Steps per dB of the output's gain rounding (as `Constraints::quantize` rounds).
    let per_db = c.gain_decimals.map(|d| 10f64.powi(d as i32));
    let mut db: Vec<Vec<f64>> = fl.iter().map(|fi| fi.db(&g)).collect();
    for _ in 0..4 * fl.len() + 64 {
        if stop() {
            return;
        }
        // The worst violation: (amount, channel, point, too high).
        let mut worst: Option<(f64, usize, usize, bool)> = None;
        for (ci, (lo, hi)) in lim.iter().enumerate() {
            let mut total = vec![0.0; n];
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
    corr.preamp_db = preamp_db(&corr, c.sample_rate, c.freq_min_hz);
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
pub fn preamp_db(corr: &Correction, fs: f64, f_lo: f64) -> f64 {
    let mut probe = log_grid(f_lo.clamp(1e-3, 1.0), 0.4999 * fs, 192);
    for ch in 0..corr.channels.len() {
        probe.extend(corr.filters_for(ch).iter().map(|s| s.f0_q().0));
    }
    probe.retain(|&f| f > 0.0 && f < 0.5 * fs);
    probe.sort_by(f64::total_cmp);
    probe.dedup();
    let flat = Correction {
        preamp_db: 0.0,
        ..corr.clone()
    };
    let mut peak: f64 = 0.0;
    for ch in 0..corr.channels.len() {
        let at = |f: f64| flat.response_db(ch, fs, &[f])[0];
        peak = peak.max(at(0.0)).max(at(0.5 * fs));
        let r = flat.response_db(ch, fs, &probe);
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

#[cfg(test)]
mod tests;
