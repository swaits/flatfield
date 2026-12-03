//! PEQ correction optimizer (SPEC §7.3, §7.5 "perfection pipeline", §7.5.1 channel modes).
//!
//! The error of a correction `C` for one channel is the weighted sum over every position
//! `p` and grid point `f` of `w(f)·v_p·(d_p(f) + C(f))²`, where `d_p` is that position's
//! deviation from the target (see [`crate::target::prepare`]). Positions are never
//! collapsed into one curve; the sum is evaluated from per-frequency moments
//! (`Σv·d²`, `Σv·d`, `Σv`), which is exact. The §7.2 limits on the combined correction
//! (`min_db ≤ C ≤ max_db` per frequency) are enforced by a stiff quadratic penalty; the
//! filter parameters are bounded by the output's [`Constraints`].
//!
//! Algorithm: greedy initialization (a peaking filter at the largest weighted
//! deviation, repeat) → bounded Levenberg–Marquardt (Levenberg 1944, Marquardt 1963) on
//! all `(ln f, gain, ln Q)` jointly → multi-start with deterministic seeds, keep the best →
//! prune filters contributing < 0.25 dB → re-refine. [`ideal`] solves each channel with a
//! generous filter budget and continuous values; [`realize`] then fits that ideal with the
//! output's own budget and filter types, re-optimizes against the per-position data under
//! the output's constraints, quantizes with [`Constraints::quantize`], and finishes with a
//! coordinate search over neighbouring quantized values. Rationale and references:
//! `docs/dsp-rationale.md`, "Correction optimizer".

use crate::biquad::{Biquad, FilterSpec};
use crate::correction::{ChannelCorrection, ChannelMode, Constraints, Correction};
use crate::response::log_grid;
use crate::target::{ChannelRegion, WEIGHT_FLOOR};

/// Sample rate the ideal is evaluated at: high enough that no bilinear cramping shows
/// below 20 kHz, so the ideal is not limited by any one output's rate.
pub const IDEAL_FS: f64 = 192_000.0;
/// Stage-A bank: filters per octave.
pub const BANK_PER_OCTAVE: f64 = 6.0;
/// Stage-A bank: each filter's bandwidth, octaves (twice the spacing).
pub const BANK_BW_OCT: f64 = 2.0 / BANK_PER_OCTAVE;
/// Stage-A regularization: on each gain, and on the difference of neighbouring gains
/// (per dB², against a squared dB error of weight 1 per grid point).
pub const REG_GAIN: f64 = 1e-3;
pub const REG_DIFF: f64 = 0.1;
/// Stage-B Q caps (§7.3, nearfield): above [`BASS_Q_HZ`] and for every boost a peaking
/// filter's Q stays at or below [`Q_CAP`]; cuts below it may reach [`BASS_CUT_Q_CAP`].
pub const Q_CAP: f64 = 6.0;
pub const BASS_CUT_Q_CAP: f64 = 10.0;
pub const BASS_Q_HZ: f64 = 300.0;
/// Filters whose largest effect where the error has weight is below this are removed, dB.
pub const PRUNE_DB: f64 = 0.25;
/// Clip-safety margin under the largest positive gain, dB (§7.2).
pub const PREAMP_MARGIN_DB: f64 = 0.5;
/// Default link frequency for [`ChannelMode::LinkedHf`], Hz (near Schroeder).
pub const LINK_HZ: f64 = 500.0;
/// Gain bound of the per-channel trims in [`ChannelMode::GlobalResidual`], dB.
pub const RESIDUAL_GAIN_DB: f64 = 3.0;

/// Weights of the limit penalty relative to a unit-weight squared dB error: solves run
/// with the soft one first (so LM can move along a limit), then finish with the stiff one
/// (so the limit holds to a few hundredths of a dB).
const SOFT: f64 = 1e2;
const STIFF: f64 = 1e5;
const BANK_ITERS: usize = 40;
const LM_ITERS: usize = 100;
/// Stage-B proximal weight on ln f0 and ln Q per Levenberg–Marquardt call.
const PROX: f64 = 10.0;
/// Proximal steps (stiff Levenberg–Marquardt calls) per refine.
const OUTER: usize = 4;
/// Stage-B regularization on each filter's gain, per dB² (see [`REG_GAIN`]).
const FIT_GAIN_REG: f64 = 0.01;
/// Greedy stops once the largest weighted fixable deviation is below this, dB.
const GREEDY_STOP_DB: f64 = 0.2;
/// The final solve and the coordinate search hold the limits on a grid this many times
/// denser than the analysis grid (192 points/octave on the 48 points/octave grid), in
/// every interval where the correction comes within [`NEAR_LIMIT_DB`] of a limit.
const DENSE: usize = 4;
const NEAR_LIMIT_DB: f64 = 1.0;

/// Largest Q of a peaking filter at `f0` with `gain_db` (see [`Q_CAP`]).
pub fn q_cap(f0: f64, gain_db: f64) -> f64 {
    if gain_db < 0.0 && f0 < BASS_Q_HZ {
        BASS_CUT_Q_CAP
    } else {
        Q_CAP
    }
}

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

/// One filter being optimized: values `[f0 Hz, gain dB, Q]` and their bounds.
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

    fn set_spec(&mut self, s: FilterSpec) {
        let (f0, q) = s.f0_q();
        self.v = [f0, s.gain_db(), q];
    }

    fn applies(&self, region: usize) -> bool {
        match self.owner {
            Owner::Shared => true,
            Owner::Channel(c) => c == region,
        }
    }

    /// LM works on `ln f0`, gain and `ln Q`.
    fn lm_get(&self, j: usize) -> f64 {
        if j == 1 { self.v[1] } else { self.v[j].ln() }
    }

    fn lm_set(&mut self, j: usize, x: f64) {
        let x = if j == 1 { x } else { x.exp() };
        let (lo, hi) = self.bounds(j);
        self.v[j] = x.clamp(lo, hi);
        // A changed centre or gain can move the Q cap.
        let (lo, hi) = self.bounds(2);
        self.v[2] = self.v[2].clamp(lo, hi);
    }

    /// Bounds of value `j`: the box, and for a peaking filter's Q also [`q_cap`].
    fn bounds(&self, j: usize) -> (f64, f64) {
        if j == 2 && self.kind == Kind::Peak {
            let hi = self.hi[2].min(q_cap(self.v[0], self.v[1]));
            (self.lo[2].min(hi), hi)
        } else {
            (self.lo[j], self.hi[j])
        }
    }

    fn clamp_all(&mut self) {
        for j in 0..3 {
            let (lo, hi) = self.bounds(j);
            self.v[j] = self.v[j].clamp(lo, hi);
        }
    }

    fn at_bound(&self, j: usize) -> (bool, bool) {
        let x = self.v[j];
        let tol = 1e-9 * (1.0 + x.abs());
        let (lo, hi) = self.bounds(j);
        (x <= lo + tol, x >= hi - tol)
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
/// Where `tied` is set (Linked-HF above the link), this channel's own filters must add up
/// to 0 dB, held by the same penalty as the limits, so every channel's correction there is
/// the shared one alone (§7.5.1).
struct Region {
    a: Vec<f64>,
    b: Vec<f64>,
    v: Vec<f64>,
    lo: Vec<f64>,
    hi: Vec<f64>,
    /// Empty, or one flag per point.
    tied: Vec<bool>,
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
            tied: Vec::new(),
        }
    }

    /// This region on the points `pts` of a denser grid (see [`dense_points`]): the error
    /// moments stay on the grid points; the limits hold at every point, between two grid
    /// points the tighter of theirs, so the emitted curve cannot slip past a limit between
    /// grid points (a boost just below the LF cutoff, a narrow peak over the cap). A grid
    /// point takes the tighter limit of its neighbours too: a continuous curve that honours
    /// both adjacent intervals honours their limits at the point (with the LF cutoff
    /// between two grid points, the upper one may not boost either). Where `tied` is
    /// given, this channel's own filters are tied there.
    fn densify(&self, pts: &[Pt], tied: Option<&[bool]>) -> Self {
        let n = self.v.len();
        let m = pts.len();
        let mut r = Region {
            a: vec![0.0; m],
            b: vec![0.0; m],
            v: vec![0.0; m],
            lo: vec![0.0; m],
            hi: vec![0.0; m],
            tied: tied.map_or(Vec::new(), <[bool]>::to_vec),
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

    /// Fit a correction curve: error `w·(C − curve)²`.
    fn from_curve(curve: &[f64], w: &[f64], lo: &[f64], hi: &[f64]) -> Self {
        Region {
            a: curve.iter().zip(w).map(|(c, w)| w * c * c).collect(),
            b: curve.iter().zip(w).map(|(c, w)| -w * c).collect(),
            v: w.to_vec(),
            lo: lo.to_vec(),
            hi: hi.to_vec(),
            tied: Vec::new(),
        }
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

/// Region `r`'s own (per-channel) filters alone, in dB, at the points `tied` marks (0
/// elsewhere: only those are ever read, and the logarithm is the costly part).
fn own_curve(r: usize, fl: &[Filt], lin: &[Vec<f64>], tied: &[bool]) -> Vec<f64> {
    let mut c = vec![1.0; tied.len()];
    for (f, rk) in fl.iter().zip(lin) {
        if f.owner == Owner::Channel(r) {
            for (ci, x) in c.iter_mut().zip(rk) {
                *ci *= x;
            }
        }
    }
    c.iter()
        .zip(tied)
        .map(|(x, &t)| if t { 10.0 * x.log10() } else { 0.0 })
        .collect()
}

/// Region `ri`'s cost: its fit and limits, and its tie.
fn region_cost(ri: usize, r: &Region, fl: &[Filt], resp: &[Vec<f64>], pen: f64) -> f64 {
    let n = r.v.len();
    let mut c = vec![1.0; n];
    for (f, rk) in fl.iter().zip(resp) {
        if f.applies(ri) {
            for (ci, x) in c.iter_mut().zip(rk) {
                *ci *= x;
            }
        }
    }
    let fit: f64 = (0..n).map(|i| r.cost_at(i, 10.0 * c[i].log10(), pen)).sum();
    if r.tied.is_empty() {
        return fit;
    }
    let own = own_curve(ri, fl, resp, &r.tied);
    fit + pen * own.iter().map(|x| x * x).sum::<f64>()
}

fn total_cost(regions: &[Region], fl: &[Filt], resp: &[Vec<f64>], pen: f64) -> f64 {
    let mu = FIT_GAIN_REG;
    regions
        .iter()
        .enumerate()
        .map(|(ri, r)| region_cost(ri, r, fl, resp, pen))
        .sum::<f64>()
        + mu * fl.iter().map(|f| f.v[1] * f.v[1]).sum::<f64>()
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

/// Bounded Levenberg–Marquardt on the free filters' `(ln f0, gain, ln Q)`. Parameters at a
/// bound whose descent direction points outward are held for that step (projected LM).
fn lm(regions: &[Region], g: &Grid, fl: &mut [Filt], free: &[bool], iters: usize, pen: f64) -> f64 {
    let n = g.len();
    let mut resp: Vec<Vec<f64>> = fl.iter().map(|f| f.mag2(g)).collect();
    // Proximal term on ln f0 and ln Q, anchored where this call starts: each call is a
    // locally well-posed step (proximal point method), so the fit cannot slide far along
    // a flat valley to a different compromise.
    let rho = PROX;
    let anchor: Vec<Filt> = fl.to_vec();
    let prox = |fl: &[Filt]| -> f64 {
        fl.iter()
            .zip(&anchor)
            .map(|(f, a)| rho * ((f.v[0] / a.v[0]).ln().powi(2) + (f.v[2] / a.v[2]).ln().powi(2)))
            .sum()
    };
    let mut cost = total_cost(regions, fl, &resp, pen) + prox(fl);
    let params: Vec<(usize, usize)> = (0..fl.len())
        .filter(|&k| free[k])
        .flat_map(|k| (0..3).map(move |j| (k, j)))
        .collect();
    let np = params.len();
    if np == 0 {
        return cost;
    }
    let mut lambda = 1e-3;
    let mut jac = vec![0.0; n * np];
    let (mut a, mut m, mut grad) = (vec![0.0; np * np], vec![0.0; np * np], vec![0.0; np]);
    let (mut hv, mut gv, mut hj) = (vec![0.0; n], vec![0.0; n], vec![0.0; n]);
    // Trial responses: only the free filters' entries are ever rewritten.
    let mut tresp = resp.clone();
    // Non-final stages stop early; the stiff one converges fully.
    let tol = if pen < STIFF { 1e-6 } else { 1e-9 };
    let db_per_ln = 10.0 / std::f64::consts::LN_10;
    for _ in 0..iters {
        for (c, &(k, j)) in params.iter().enumerate() {
            let m0 = &resp[k];
            let mut t = fl[k];
            let x = t.lm_get(j);
            let h = 1e-6 * (1.0 + x.abs());
            let x1 = if t.at_bound(j).1 { x - h } else { x + h };
            t.lm_set(j, x1);
            let dx = t.lm_get(j) - x;
            let m1 = t.mag2(g);
            // ln(1+x) to second order: the relative change is ~1e-6, so this is exact
            // to ~1e-18 and saves a logarithm per point. Columns are stored contiguously.
            let col = &mut jac[c * n..(c + 1) * n];
            if dx == 0.0 {
                col.fill(0.0);
                continue;
            }
            let s = db_per_ln / dx;
            for ((o, a), b) in col.iter_mut().zip(&m1).zip(m0.iter()) {
                let r = a / b - 1.0;
                *o = s * (r - 0.5 * r * r);
            }
        }
        let cs = curves(regions.len(), fl, &resp, n);
        a.fill(0.0);
        grad.fill(0.0);
        // JᵀHJ and Jᵀg as dot products over contiguous columns.
        let mut accumulate = |cols: &[usize], hv: &[f64], gv: &[f64]| {
            for (ci, &c1) in cols.iter().enumerate() {
                let j1 = &jac[c1 * n..(c1 + 1) * n];
                grad[c1] += j1.iter().zip(gv).map(|(j, g)| j * g).sum::<f64>();
                for ((o, j), h) in hj.iter_mut().zip(j1).zip(hv) {
                    *o = j * h;
                }
                for &c2 in &cols[ci..] {
                    let j2 = &jac[c2 * n..(c2 + 1) * n];
                    a[c1 * np + c2] += dot4(&hj, j2);
                }
            }
        };
        for (ri, reg) in regions.iter().enumerate() {
            let cols: Vec<usize> = (0..np).filter(|&c| fl[params[c].0].applies(ri)).collect();
            for i in 0..n {
                (hv[i], gv[i]) = reg.normal_at(i, cs[ri][i], pen);
            }
            accumulate(&cols, &hv, &gv);
            if !reg.tied.is_empty() {
                // The tie: residual `own(f)` with weight `pen` where tied.
                let own = own_curve(ri, fl, &resp, &reg.tied);
                let cols: Vec<usize> = (0..np)
                    .filter(|&c| fl[params[c].0].owner == Owner::Channel(ri))
                    .collect();
                for i in 0..n {
                    (hv[i], gv[i]) = if reg.tied[i] {
                        (pen, pen * own[i])
                    } else {
                        (0.0, 0.0)
                    };
                }
                accumulate(&cols, &hv, &gv);
            }
        }
        // The gain regularization.
        let mu = FIT_GAIN_REG;
        for (c, &(k, j)) in params.iter().enumerate() {
            if j == 1 {
                a[c * np + c] += mu;
                grad[c] += mu * fl[k].v[1];
            } else {
                a[c * np + c] += rho;
                grad[c] += rho * (fl[k].v[j] / anchor[k].v[j]).ln();
            }
        }
        // Hold parameters pressed against a bound.
        for (c, &(k, j)) in params.iter().enumerate() {
            let (at_lo, at_hi) = fl[k].at_bound(j);
            if (at_lo && grad[c] > 0.0) || (at_hi && grad[c] < 0.0) {
                for x in 0..np {
                    a[c * np + x] = 0.0;
                    a[x * np + c] = 0.0;
                }
                a[c * np + c] = 1.0;
                grad[c] = 0.0;
            }
        }
        for i in 0..np {
            for j in 0..i {
                a[i * np + j] = a[j * np + i];
            }
        }
        let eps = 1e-9 * (0..np).map(|i| a[i * np + i]).fold(0.0, f64::max) + 1e-12;
        let neg: Vec<f64> = grad.iter().map(|x| -x).collect();
        let prev = cost;
        loop {
            m.copy_from_slice(&a);
            for i in 0..np {
                m[i * np + i] += lambda * (a[i * np + i] + eps);
            }
            if let Some(d) = cholesky_solve(&mut m, &neg, np) {
                let mut trial = fl.to_vec();
                for (c, &(k, j)) in params.iter().enumerate() {
                    let x = trial[k].lm_get(j);
                    trial[k].lm_set(j, x + d[c]);
                }
                for k in (0..fl.len()).filter(|&k| free[k]) {
                    filt_mag2(trial[k].spec(), g, &mut tresp[k]);
                }
                let tc = total_cost(regions, &trial, &tresp, pen) + prox(&trial);
                if tc < cost {
                    fl.copy_from_slice(&trial);
                    std::mem::swap(&mut resp, &mut tresp);
                    cost = tc;
                    lambda = (lambda / 3.0).max(1e-12);
                    break;
                }
            }
            lambda *= 4.0;
            if lambda > 1e10 {
                return cost;
            }
        }
        if prev - cost <= tol * prev + 1e-12 {
            break;
        }
    }
    cost
}

/// Remove filters whose largest effect where the error has weight (which includes the
/// broad band above the upper limit) is under
/// [`PRUNE_DB`]. Returns whether any went.
fn prune(regions: &[Region], g: &Grid, fl: &mut Vec<Filt>) -> bool {
    let before = fl.len();
    // Merge near-duplicates first (same type and owner, centres within 1/12 octave, Q
    // within a factor 1.5): the solver can otherwise keep two filters that largely cancel.
    let mut merged = false;
    let mut k = 0;
    while k < fl.len() {
        let twin = (k + 1..fl.len()).find(|&m| {
            let (a, b) = (&fl[k], &fl[m]);
            a.kind == b.kind
                && a.owner == b.owner
                && (a.v[0] / b.v[0]).log2().abs() < 1.0 / 12.0
                && (a.v[2] / b.v[2]).ln().abs() < 1.5f64.ln()
        });
        if let Some(m) = twin {
            let b = fl.remove(m);
            let a = &mut fl[k];
            a.v = [
                (a.v[0] * b.v[0]).sqrt(),
                a.v[1] + b.v[1],
                (a.v[2] * b.v[2]).sqrt(),
            ];
            a.clamp_all();
            merged = true;
        } else {
            k += 1;
        }
    }
    fl.retain(|f| {
        let r = f.db(g);
        let peak = (0..r.len())
            .filter(|&i| (0..regions.len()).any(|ri| f.applies(ri) && regions[ri].v[i] > 0.0))
            .map(|i| r[i].abs())
            .fold(0.0, f64::max);
        peak >= PRUNE_DB
    });
    merged || fl.len() != before
}

/// LM on everything → prune → LM again.
fn refine(regions: &[Region], g: &Grid, fl: &mut Vec<Filt>) {
    let soft_then_stiff = |fl: &mut Vec<Filt>| {
        let all = vec![true; fl.len()];
        let it = LM_ITERS;
        lm(regions, g, fl, &all, it / 3, SOFT);
        for _ in 0..OUTER {
            lm(regions, g, fl, &all, it / 2, STIFF);
        }
    };
    soft_then_stiff(fl);
    if prune(regions, g, fl) {
        soft_then_stiff(fl);
    }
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

/// What one solve may place: owner, count, bounds `[f0, gain, Q]`, shelves.
#[derive(Clone, Copy, Debug)]
struct Plan {
    owner: Owner,
    budget: usize,
    lo: [f64; 3],
    hi: [f64; 3],
    shelves: bool,
}

impl Plan {
    fn filt(&self, kind: Kind, v: [f64; 3]) -> Filt {
        let mut f = Filt {
            kind,
            owner: self.owner,
            v,
            lo: self.lo,
            hi: self.hi,
        };
        f.clamp_all();
        f
    }
}

/// Greedy initialization on one region (Stage B), in batches: every lobe (a run of grid
/// points where the wanted change keeps its sign) whose largest weighted point is over
/// [`GREEDY_STOP_DB`] gets a filter at once: a peaking filter at that point, gain the
/// wanted change there, Q from the lobe's half-height width; a shelf when the point is the
/// edge of the band. All filters are then refined together, and the next batch goes to
/// the lobes of what is left. When the budget cannot hold a whole batch, the lobes with
/// the largest weighted area go first. The first batch is the lobes of the ideal itself;
/// no batch depends on an order of placement, and there is no random start.
fn greedy(reg: &Region, g: &Grid, freqs: &[f64], plan: &Plan, fl: &mut Vec<Filt>) {
    let n = freqs.len();
    let regs = std::slice::from_ref(reg);
    let usable: Vec<usize> = (0..n)
        .filter(|&i| reg.v[i] > 0.0 && freqs[i] >= plan.lo[0] && freqs[i] <= plan.hi[0])
        .collect();
    let (Some(&first), Some(&last)) = (usable.first(), usable.last()) else {
        return;
    };
    while fl.len() < plan.budget {
        let resp: Vec<Vec<f64>> = fl.iter().map(|f| f.mag2(g)).collect();
        let c = &curves(1, fl, &resp, n)[0];
        let mut fix = vec![0.0; n];
        for &i in &usable {
            let want = -(reg.b[i] + reg.v[i] * c[i]) / reg.v[i];
            let up = (reg.hi[i] - c[i]).min(plan.hi[1]).max(0.0);
            let down = (reg.lo[i] - c[i]).max(plan.lo[1]).min(0.0);
            fix[i] = want.clamp(down, up);
        }
        let score: Vec<f64> = (0..n).map(|i| reg.v[i] * fix[i].abs()).collect();
        // (area, first point, last point, largest point) of every lobe worth a filter.
        let mut lobes: Vec<(f64, usize, usize, usize)> = Vec::new();
        let mut k = 0;
        while k < usable.len() {
            let s = fix[usable[k]].signum();
            let start = k;
            while k < usable.len() && s != 0.0 && fix[usable[k]].signum() == s {
                k += 1;
            }
            if k == start {
                k += 1;
                continue;
            }
            let pts = &usable[start..k];
            let area: f64 = pts.iter().map(|&i| score[i]).sum();
            let top = pts
                .iter()
                .copied()
                .max_by(|&x, &y| score[x].total_cmp(&score[y]).then(y.cmp(&x)))
                .unwrap_or(pts[0]);
            if score[top] >= GREEDY_STOP_DB {
                lobes.push((area, pts[0], pts[pts.len() - 1], top));
            }
        }
        if lobes.is_empty() {
            break;
        }
        lobes.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        lobes.truncate(plan.budget - fl.len());
        for &(_, l0, r0, i) in &lobes {
            let (half, s) = (fix[i].abs() / 2.0, fix[i].signum());
            let (mut l, mut r) = (i, i);
            while l > l0 && fix[l - 1] * s > half {
                l -= 1;
            }
            while r < r0 && fix[r + 1] * s > half {
                r += 1;
            }
            fl.push(if plan.shelves && (i == first || i == last) {
                // The error runs off the band's edge: a shelf turning over where it halves.
                let (kind, f0) = if i == first {
                    (Kind::LowShelf, freqs[r])
                } else {
                    (Kind::HighShelf, freqs[l])
                };
                plan.filt(kind, [f0, fix[i], 0.7])
            } else {
                let bw = (freqs[r] / freqs[l]).log2().max(1.0 / 48.0);
                let q = 2f64.powf(bw / 2.0) / (2f64.powf(bw) - 1.0);
                plan.filt(Kind::Peak, [freqs[i], fix[i], q])
            });
        }
        let all = vec![true; fl.len()];
        lm(regs, g, fl, &all, 20, SOFT);
    }
}

/// The ideal correction of every channel (§7.5 step 1, "Stage A"): a fixed bank of
/// peaking filters (see [`bank`]) whose gains alone are solved, at [`IDEAL_FS`].
#[derive(Clone, Debug, PartialEq)]
pub struct Ideal {
    /// Each channel's bank, with its solved gains.
    pub filters: Vec<Vec<FilterSpec>>,
    /// Each channel's ideal correction in dB on the grid.
    pub curves_db: Vec<Vec<f64>>,
}

/// The Stage-A bank on `freqs`: a peaking filter every 1/[`BANK_PER_OCTAVE`] octave from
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

/// Stage A for one channel: the bank's gains minimizing the region's error plus
/// `REG_GAIN·Σg² + REG_DIFF·Σ(g_{k+1} − g_k)²`, the limits held by the penalty (soft, then
/// stiff). The dB response is linearized around the current gains (Gauss–Newton) with a
/// backtracking line search; every solve starts from all gains at 0 dB. With the
/// regularization the problem is strictly convex in the linearized gains, so it has one
/// answer, and that answer moves continuously with the data.
fn solve_bank(reg: &Region, g: &Grid, centres: &[f64], q: f64) -> Vec<f64> {
    let (nb, n) = (centres.len(), g.len());
    let (rg, rd) = (REG_GAIN, REG_DIFF);
    let spec = |k: usize, gain_db: f64| FilterSpec::Peaking {
        f0: centres[k],
        q,
        gain_db,
    };
    let response = |gains: &[f64]| -> Vec<Vec<f64>> {
        (0..nb)
            .map(|k| {
                let mut out = vec![0.0; n];
                filt_db(spec(k, gains[k]), g, &mut out);
                out
            })
            .collect()
    };
    let sum = |db: &[Vec<f64>]| -> Vec<f64> {
        let mut c = vec![0.0; n];
        for d in db {
            for (ci, x) in c.iter_mut().zip(d) {
                *ci += x;
            }
        }
        c
    };
    let penalty = |gains: &[f64]| -> f64 {
        let d: f64 = gains.windows(2).map(|w| (w[1] - w[0]).powi(2)).sum();
        rg * gains.iter().map(|x| x * x).sum::<f64>() + rd * d
    };
    let cost = |c: &[f64], gains: &[f64], pen: f64| -> f64 {
        (0..n).map(|i| reg.cost_at(i, c[i], pen)).sum::<f64>() + penalty(gains)
    };
    let mut gains = vec![0.0; nb];
    let (mut jac, mut a) = (vec![0.0; nb * n], vec![0.0; nb * nb]);
    let mut grad = vec![0.0; nb];
    for pen in [SOFT, STIFF] {
        let mut db = response(&gains);
        let mut c = sum(&db);
        let mut now = cost(&c, &gains, pen);
        for _ in 0..BANK_ITERS {
            const H: f64 = 1e-4;
            for k in 0..nb {
                let col = &mut jac[k * n..(k + 1) * n];
                filt_db(spec(k, gains[k] + H), g, col);
                for (o, d) in col.iter_mut().zip(&db[k]) {
                    *o = (*o - d) / H;
                }
            }
            let (hv, gv): (Vec<f64>, Vec<f64>) =
                (0..n).map(|i| reg.normal_at(i, c[i], pen)).unzip();
            let hj: Vec<f64> = vec![0.0; n];
            let mut hj = hj;
            for k in 0..nb {
                let jk = &jac[k * n..(k + 1) * n];
                grad[k] = dot4(jk, &gv) + rg * gains[k];
                for ((o, j), h) in hj.iter_mut().zip(jk).zip(&hv) {
                    *o = j * h;
                }
                for m in k..nb {
                    let x = dot4(&hj, &jac[m * n..(m + 1) * n]);
                    a[k * nb + m] = x;
                    a[m * nb + k] = x;
                }
                a[k * nb + k] += rg;
            }
            // The difference penalty: rd·DᵀD, a tridiagonal (1, −1; −1, 2, −1; …).
            for k in 0..nb {
                let left = if k > 0 { gains[k] - gains[k - 1] } else { 0.0 };
                let right = if k + 1 < nb {
                    gains[k] - gains[k + 1]
                } else {
                    0.0
                };
                grad[k] += rd * (left + right);
                a[k * nb + k] += rd * f64::from(u8::from(k > 0) + u8::from(k + 1 < nb));
                if k + 1 < nb {
                    a[k * nb + k + 1] -= rd;
                    a[(k + 1) * nb + k] -= rd;
                }
            }
            let neg: Vec<f64> = grad.iter().map(|x| -x).collect();
            let Some(step) = cholesky_solve(&mut a.clone(), &neg, nb) else {
                break;
            };
            let mut t = 1.0;
            let accepted = loop {
                let trial: Vec<f64> = gains.iter().zip(&step).map(|(x, d)| x + t * d).collect();
                let tdb = response(&trial);
                let tc = sum(&tdb);
                let tcost = cost(&tc, &trial, pen);
                if tcost < now {
                    break Some((trial, tdb, tc, tcost));
                }
                t *= 0.5;
                if t < 1e-4 {
                    break None;
                }
            };
            let Some((trial, tdb, tc, tcost)) = accepted else {
                break;
            };
            let moved = step.iter().map(|d| (t * d).abs()).fold(0.0, f64::max);
            let gained = now - tcost;
            (gains, db, c, now) = (trial, tdb, tc, tcost);
            if moved < 1e-6 || gained <= 1e-12 * now {
                break;
            }
        }
    }
    gains
}

/// Solve the ideal per channel (Stage A).
pub fn ideal(freqs: &[f64], channels: &[ChannelRegion]) -> Ideal {
    let g = Grid::new(freqs, IDEAL_FS);
    let (centres, q) = bank(freqs);
    let one = |ch: &ChannelRegion| {
        let reg = Region::from_channel(ch);
        let gains = solve_bank(&reg, &g, &centres, q);
        let fl: Vec<FilterSpec> = centres
            .iter()
            .zip(&gains)
            .map(|(&f0, &gain_db)| FilterSpec::Peaking { f0, q, gain_db })
            .collect();
        let mut curve = vec![0.0; freqs.len()];
        let mut db = vec![0.0; freqs.len()];
        for s in &fl {
            filt_db(*s, &g, &mut db);
            for (c, d) in curve.iter_mut().zip(&db) {
                *c += d;
            }
        }
        (fl, curve)
    };
    let (filters, curves_db) = per_thread(channels, one).into_iter().unzip();
    Ideal { filters, curves_db }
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

fn min(x: &[f64]) -> f64 {
    x.iter().copied().fold(f64::INFINITY, f64::min)
}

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

/// Realize the ideal for one output (§7.5 steps 2–4) in one channel mode (§7.5.1).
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
    let n = freqs.len();
    let nch = channels.len();
    assert_eq!(ideal.curves_db.len(), nch, "one ideal per channel");
    assert!(
        c.per_channel || mode == ChannelMode::Global,
        "{mode:?} needs an output with per-channel filters"
    );
    let g = Grid::new(freqs, c.sample_rate);
    let cut = channels
        .iter()
        .map(|ch| min(&ch.min_db))
        .fold(0.0, f64::min);
    let boost = channels
        .iter()
        .map(|ch| max(&ch.max_db))
        .fold(0.0, f64::max);
    let base = Plan {
        owner: Owner::Shared,
        budget: c.max_filters,
        lo: [c.freq_min_hz, c.gain_min_db.max(cut), c.q_min],
        hi: [
            c.freq_max_hz.min(0.49 * c.sample_rate),
            c.gain_max_db.min(boost),
            c.q_max,
        ],
        shelves: c.shelves,
    };

    // Shared limits and weights: every channel's limits hold, channels weigh equally.
    let lo_all: Vec<f64> = (0..n)
        .map(|i| {
            channels
                .iter()
                .map(|ch| ch.min_db[i])
                .fold(f64::MIN, f64::max)
        })
        .collect();
    let hi_all: Vec<f64> = (0..n)
        .map(|i| {
            channels
                .iter()
                .map(|ch| ch.max_db[i])
                .fold(f64::MAX, f64::min)
        })
        .collect();
    // Stage B matches the ideal with the weights it was solved with (weight floor
    // included), not the raw data.
    let wf: Vec<Vec<f64>> = channels
        .iter()
        .map(|ch| Region::from_channel(ch).v)
        .collect();
    let w_all: Vec<f64> = (0..n)
        .map(|i| wf.iter().map(|w| w[i]).sum::<f64>() / nch as f64)
        .collect();
    let mean_ideal: Vec<f64> = (0..n)
        .map(|i| ideal.curves_db.iter().map(|cv| cv[i]).sum::<f64>() / nch as f64)
        .collect();

    // Stage B: fit the ideal's curve with this output's filters (greedy from the
    // ideal, then refine). The fit has one region, so it solves with a shared owner; the
    // filters then go to the plan's owner.
    let fit = |curve: &[f64], w: &[f64], lo: &[f64], hi: &[f64], plan: &Plan| {
        let reg = Region::from_curve(curve, w, lo, hi);
        let single = Plan {
            owner: Owner::Shared,
            ..*plan
        };
        let mut fl = Vec::new();
        if plan.budget > 0 {
            greedy(&reg, &g, freqs, &single, &mut fl);
            refine(std::slice::from_ref(&reg), &g, &mut fl);
        }
        for f in &mut fl {
            f.owner = plan.owner;
        }
        fl
    };
    let band = |w: &[f64], keep: &(dyn Fn(f64) -> bool + Sync)| -> Vec<f64> {
        w.iter()
            .zip(freqs)
            .map(|(&w, &f)| if keep(f) { w } else { 0.0 })
            .collect()
    };
    let shared_curve = |fl: &[Filt]| -> Vec<f64> {
        let resp: Vec<Vec<f64>> = fl.iter().map(|f| f.mag2(&g)).collect();
        curves(1, fl, &resp, n).remove(0)
    };
    let per_channel =
        |shared: &[Filt], plan: Plan, keep: &(dyn Fn(f64) -> bool + Sync)| -> Vec<Filt> {
            let sc = shared_curve(shared);
            let idx: Vec<usize> = (0..channels.len()).collect();
            per_thread(&idx, |&ci| {
                let ch = &channels[ci];
                let curve: Vec<f64> = ideal.curves_db[ci]
                    .iter()
                    .zip(&sc)
                    .map(|(a, b)| a - b)
                    .collect();
                let p = Plan {
                    owner: Owner::Channel(ci),
                    ..plan
                };
                let w = band(&wf[ci], keep);
                // Outside their band, a channel's own filters correct nothing.
                let zero_out = |lim: &[f64]| -> Vec<f64> {
                    lim.iter()
                        .zip(freqs)
                        .map(|(&l, &f)| if keep(f) { l } else { 0.0 })
                        .collect()
                };
                fit(&curve, &w, &zero_out(&ch.min_db), &zero_out(&ch.max_db), &p)
            })
            .concat()
        };
    let max_f = c.max_filters;
    let mut fl: Vec<Filt> = match mode {
        ChannelMode::PerChannel => per_channel(&[], base, &|_| true),
        ChannelMode::Global => fit(&mean_ideal, &w_all, &lo_all, &hi_all, &base),
        ChannelMode::LinkedHf { link_hz } => {
            // The budget splits in proportion to the weighted area of correction on each
            // side of the link: the shared one above, the larger channel's below.
            let area = |cv: &[f64], w: &[f64], above: bool| -> f64 {
                (0..n)
                    .filter(|&i| (freqs[i] >= link_hz) == above)
                    .map(|i| w[i] * cv[i].abs())
                    .sum()
            };
            let up = area(&mean_ideal, &w_all, true);
            let down = (0..nch)
                .map(|ci| area(&ideal.curves_db[ci], &wf[ci], false))
                .fold(0.0, f64::max);
            let shared_n = if max_f < 2 {
                max_f
            } else {
                ((max_f as f64 * up / (up + down).max(1e-12)).round() as usize).clamp(1, max_f - 1)
            };
            let sp = Plan {
                budget: shared_n,
                lo: [link_hz.max(base.lo[0]), base.lo[1], base.lo[2]],
                ..base
            };
            let mut shared = fit(
                &mean_ideal,
                &band(&w_all, &|f| f >= link_hz),
                &lo_all,
                &hi_all,
                &sp,
            );
            let cp = Plan {
                budget: max_f - shared_n,
                hi: [link_hz.min(base.hi[0]), base.hi[1], base.hi[2]],
                ..base
            };
            let own = per_channel(&shared, cp, &|f| f < link_hz);
            shared.extend(own);
            shared
        }
        ChannelMode::GlobalResidual => {
            let r = if max_f < 2 { 0 } else { (max_f / 4).max(1) };
            let sp = Plan {
                budget: max_f - r,
                ..base
            };
            let mut shared = fit(&mean_ideal, &w_all, &lo_all, &hi_all, &sp);
            let cp = Plan {
                budget: r,
                lo: [base.lo[0], base.lo[1].max(-RESIDUAL_GAIN_DB), base.lo[2]],
                hi: [base.hi[0], base.hi[1].min(RESIDUAL_GAIN_DB), base.hi[2]],
                ..base
            };
            let own = per_channel(&shared, cp, &|_| true);
            shared.extend(own);
            shared
        }
    };
    // Then refine every filter jointly against every channel's ideal, the limits held
    // between grid points too (and, in Linked-HF, the channels tied above the link).
    let tie_hz = match mode {
        ChannelMode::LinkedHf { link_hz } => Some(link_hz),
        _ => None,
    };
    let base: Vec<Region> = channels
        .iter()
        .enumerate()
        .map(|(ci, ch)| Region::from_curve(&ideal.curves_db[ci], &wf[ci], &ch.min_db, &ch.max_db))
        .collect();
    let on = |split: &[bool]| {
        let (pts, f) = dense_points(freqs, split);
        let tied: Option<Vec<bool>> = tie_hz.map(|t| f.iter().map(|&x| x > t).collect());
        let regions: Vec<Region> = base
            .iter()
            .map(|r| r.densify(&pts, tied.as_deref()))
            .collect();
        (regions, Grid::new(&f, c.sample_rate))
    };
    let (regions, gc) = on(&[]);
    refine(&regions, &gc, &mut fl);
    // Split the intervals where the curve comes near a limit, and finish there.
    let resp: Vec<Vec<f64>> = fl.iter().map(|f| f.mag2(&gc)).collect();
    let cs = curves(regions.len(), &fl, &resp, n);
    let near = |i: usize| {
        regions
            .iter()
            .zip(&cs)
            .any(|(r, cv)| cv[i] > r.hi[i] - NEAR_LIMIT_DB || cv[i] < r.lo[i] + NEAR_LIMIT_DB)
    };
    let split: Vec<bool> = (0..n - 1).map(|i| near(i) || near(i + 1)).collect();
    let (regions, gd) = on(&split);
    let all = vec![true; fl.len()];
    lm(&regions, &gd, &mut fl, &all, LM_ITERS / 2, STIFF);

    // Quantize, then a coordinate search over neighbouring quantized values.
    for f in &mut fl {
        f.set_spec(c.quantize(f.spec()));
    }
    polish(&regions, &gd, &mut fl, c);

    // Step 4: emit, and report from the emitted values.
    build(freqs, channels, ideal, c, mode, &fl)
}

/// Coordinate search over neighbouring quantized values, against the joint cost.
fn polish(regions: &[Region], g: &Grid, fl: &mut [Filt], c: &Constraints) {
    let steps = [c.freq_decimals, c.gain_decimals, c.q_decimals]
        .map(|d| d.map(|d| 10f64.powi(-(d as i32))));
    let mut resp: Vec<Vec<f64>> = fl.iter().map(|f| f.mag2(g)).collect();
    // Per-region costs: a trial re-evaluates only the regions its filter reaches.
    let mut rc: Vec<f64> = (0..regions.len())
        .map(|ri| region_cost(ri, &regions[ri], fl, &resp, STIFF))
        .collect();
    for _ in 0..20 {
        let mut improved = false;
        for k in 0..fl.len() {
            for (j, step) in steps.iter().enumerate() {
                let Some(s) = *step else { continue };
                for dir in [-1.0, 1.0] {
                    let mut t = fl[k];
                    t.v[j] += dir * s;
                    t.set_spec(c.quantize(t.spec()));
                    let inside = (0..3).all(|j| {
                        let tol = 1e-9 * (1.0 + t.v[j].abs());
                        let (lo, hi) = t.bounds(j);
                        t.v[j] >= lo - tol && t.v[j] <= hi + tol
                    });
                    if t.v == fl[k].v || !inside {
                        continue;
                    }
                    let old = std::mem::replace(&mut resp[k], t.mag2(g));
                    let saved = std::mem::replace(&mut fl[k], t);
                    let trial: Vec<(usize, f64)> = (0..regions.len())
                        .filter(|&ri| t.applies(ri))
                        .map(|ri| (ri, region_cost(ri, &regions[ri], fl, &resp, STIFF)))
                        .collect();
                    let gain: f64 = trial.iter().map(|&(ri, x)| rc[ri] - x).sum();
                    if gain > 0.0 {
                        for (ri, x) in trial {
                            rc[ri] = x;
                        }
                        improved = true;
                    } else {
                        fl[k] = saved;
                        resp[k] = old;
                    }
                }
            }
        }
        if !improved {
            break;
        }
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
