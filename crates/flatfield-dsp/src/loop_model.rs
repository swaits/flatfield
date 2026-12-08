//! The Measure loop's model of one speaker under its correction (owner 2026-12-07: "it's
//! the alternation between PREDICTED and CORRECTED+MEASURED that over some set of sweeps
//! (ideally the minimal number of sweeps) gets us to PERFECTION").
//!
//! Per band the speaker played through a correction of gain `c` dB is predicted as
//! `raw + r + e·c`: `raw` the plain sweep's reading, `r` a residual (whatever the plain
//! sweep and the filter model missed) and `e` how much of a gain change the speaker
//! delivers (1: all of it; a speaker that compresses delivers less). After every round
//! through a correction, [`Model::observe`] compares the measurement with the
//! prediction and corrects both: `e` is the least-squares slope of measured level over
//! gain across every round so far, the plain sweep included, pulled toward 1 as by one
//! more observation ([`slope`]); `r` puts the line through the rounds that agree with
//! the latest one (their mean, so sweep-to-sweep noise averages out). The slope is
//! deliberately the smooth, slow estimate: one from the last rounds alone follows a
//! kink in the speaker faster but differs band to band with the noise, and filters
//! cannot follow gains that jump between neighbouring bands (tried: the loop stalled
//! at 0.5 dB).
//!
//! [`Model::plan`] then gives the gain each band should play next: the one the model
//! says lands on the target, safeguarded so the loop cannot bounce. A step is never
//! more than twice the measured error nor against it; and once a band has been measured
//! both under and over the target, its next gain stays between those two gains (regula
//! falsi between the two measurements when the model would leave the bracket).
//!
//! A band whose prediction does not get better (its gap did not halve from one round
//! to the next, or changed sign twice) leaves the model ([`Model::fallback`]): it keeps
//! no memory, and its next gain is stepped straight from the last measurement
//! ([`step_db`]: `c − error / e`), under the same safeguards.
//!
//! [`Model::judge`] is the stop rule, band by band: a band is done within tolerance of
//! the target, and blocked at its proven limit, where the speaker does not deliver the
//! gain played (the latest raise came through at less than half: its gain is held at
//! what came through), or when two rounds brought it no
//! closer. A band even the ideal per-band solve leaves off the target, and that
//! measured just that, is outside what the correction aims for (under the speaker's
//! low end, a narrow dip the target lets be, a boost cap): it is not judged. A
//! speaker is finished when every band is done, blocked or not judged, so one band
//! nothing can fix costs no sweeps.
//!
//! Everything works on flat `f64` slices, one value per band, in the caller's order;
//! nothing here allocates after [`Model::new`].

/// The least and most of a gain change a band is taken to deliver. The least keeps a
/// step from being more than twice the error.
pub const E_RANGE: (f64, f64) = (0.5, 1.2);
/// How strongly full delivery is assumed: as one more round whose gain differed by this
/// much and was delivered in full, dB.
pub const PRIOR_STEP_DB: f64 = 1.5;
/// A gap between measured and predicted under this is as good as the model gets, dB;
/// also the closest to the target a band has to come.
pub const FLOOR_DB: f64 = 0.5;
/// A band's gap must shrink to this share of the round before, or it leaves the model.
pub const SHRINK: f64 = 0.5;
/// An error that came less than this closer to the target in a round has stopped
/// improving, dB.
pub const IMPROVE_DB: f64 = 0.1;
/// A gain this close to its limit is at it, dB.
pub const AT_LIMIT_DB: f64 = 0.25;
/// The share of a raise in gain that must come through, or the band does not follow it.
pub const FOLLOWS: f64 = 0.5;
/// Rounds a model remembers (the oldest goes first).
pub const MEMORY: usize = 8;

/// What one band is doing ([`Model::judge`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Not judged: nothing aims at this band, or the band measured just what even the
    /// ideal per-band solve leaves it (the target's own rules keep it off: under the
    /// speaker's low end, a narrow dip, a boost cap), so no round can do better.
    Out,
    /// Off the target, and another round can bring it closer.
    Open,
    /// Done: within tolerance of the target.
    Within,
    /// Blocked: short of the target with its gain at the lift limit.
    AtLimit,
    /// Blocked: the band does not follow the gain played: the latest raise of its gain
    /// came through at less than half ([`FOLLOWS`]). Another round would play more for
    /// nothing, so its gain is held at what it delivered ([`Model::hold`]).
    Unfollowable,
    /// Blocked: off the target and no closer than two rounds ago.
    Stalled,
}

impl State {
    /// Off the target for good: nothing another round does brings the band closer.
    #[must_use]
    pub fn blocked(self) -> bool {
        matches!(self, State::AtLimit | State::Unfollowable | State::Stalled)
    }
}

/// Predicted response through a correction: `out = raw + r + e·c`.
pub fn predict(raw: &[f64], r: &[f64], e: &[f64], c: &[f64], out: &mut [f64]) {
    for i in 0..out.len() {
        out[i] = raw[i] + r[i] + e[i] * c[i];
    }
}

/// Fast O(n) median of `s` where every element is already known to be finite.
#[inline]
fn median_finite(s: &mut [f64]) -> f64 {
    let n = s.len();
    match n {
        0 => 0.0,
        1 => s[0],
        2 => 0.5 * (s[0] + s[1]),
        _ => {
            let cmp = |a: &f64, b: &f64| {
                if a < b {
                    std::cmp::Ordering::Less
                } else if a > b {
                    std::cmp::Ordering::Greater
                } else {
                    std::cmp::Ordering::Equal
                }
            };
            let mid = n / 2;
            let (left, &mut hi, _) = s.select_nth_unstable_by(mid, cmp);
            if n % 2 == 1 {
                hi
            } else {
                let mut lo = f64::NEG_INFINITY;
                for &x in left.iter() {
                    if x > lo {
                        lo = x;
                    }
                }
                0.5 * (lo + hi)
            }
        }
    }
}

/// The median of the values of `v` that `on` marks and are finite (0 with none);
/// `scratch` (as long as `v`) holds the working copy.
pub fn median_of(v: &[f64], on: &[bool], scratch: &mut [f64]) -> f64 {
    let n = v.len();
    let on = &on[..n];
    let scratch = &mut scratch[..n];
    let mut k = 0;
    for i in 0..n {
        let vi = v[i];
        if on[i] && vi.is_finite() {
            scratch[k] = vi;
            k += 1;
        }
    }
    median_finite(&mut scratch[..k])
}

/// How much of a gain change a band delivers: the least-squares slope of measured
/// level over gain, from the sums of squares `sxx` (gain about its mean) and `sxy`
/// (gain with level), pulled toward 1 as by one more observation a
/// [`PRIOR_STEP_DB`] step apart. Held within [`E_RANGE`].
#[must_use]
pub fn slope(sxx: f64, sxy: f64) -> f64 {
    let p = PRIOR_STEP_DB * PRIOR_STEP_DB;
    let e = (sxy + p) / (sxx + p);
    if e.is_finite() {
        e.clamp(E_RANGE.0, E_RANGE.1)
    } else {
        1.0
    }
}

/// The measured-only step: the gain after `c` that takes the measured error `err`
/// (measured minus target) out when the band delivers `e` of it, held within
/// `lo..=hi`, dB.
#[must_use]
pub fn step_db(c: f64, err: f64, e: f64, lo: f64, hi: f64) -> f64 {
    (c - err / e.clamp(E_RANGE.0, E_RANGE.1)).clamp(lo, hi)
}

/// Keep the gain `want` after `c` (which measured `err` off the target) from bouncing:
/// the step goes against the error, by no more than twice it, and by at least half of
/// it when the error is over `tol`; and with the band measured `under` the target at
/// one gain and `over` it at another (each `(gain, error)`, `NaN` when not yet), the
/// gain stays strictly between them, at the point a straight line between the two
/// measurements crosses the target when `want` is not.
#[must_use]
pub fn safeguard(
    want: f64,
    c: f64,
    err: f64,
    tol: f64,
    under: (f64, f64),
    over: (f64, f64),
) -> f64 {
    let least = if err.abs() > tol {
        0.5 * err.abs()
    } else {
        0.0
    };
    let step = (want - c) * -err.signum();
    let mut w = c - err.signum() * step.clamp(least, 2.0 * err.abs());
    if under.0.is_finite() && over.0.is_finite() && under.0 != over.0 {
        let (lo, hi) = (under.0.min(over.0), under.0.max(over.0));
        if w <= lo || w >= hi {
            let t = -under.1 / (over.1 - under.1);
            w = under.0 + (over.0 - under.0) * t.clamp(0.1, 0.9);
        }
    }
    w
}

/// Root mean square of `err` over the bands `on` marks, dB (0 with none).
#[must_use]
pub fn rmse(err: &[f64], on: &[bool]) -> f64 {
    let (mut s, mut n) = (0.0, 0usize);
    for i in 0..err.len() {
        if on[i] && err[i].is_finite() {
            s += err[i] * err[i];
            n += 1;
        }
    }
    if n == 0 { 0.0 } else { (s / n as f64).sqrt() }
}

/// One speaker's model at one spot, a value per band.
#[derive(Clone, Debug, PartialEq)]
pub struct Model {
    /// The plain sweep's reading, dB.
    pub raw: Vec<f64>,
    /// Residual: the speaker under a correction is `raw + r` before the correction's
    /// own gain, dB.
    pub r: Vec<f64>,
    /// Share of a gain change the band delivers.
    pub e: Vec<f64>,
    /// The band left the model: its gain steps from the last measurement alone.
    pub fallback: Vec<bool>,
    /// A band whose latest raise did not come through: the gain it is held at (the
    /// gain before the raise plus what of the raise came through), dB; `NaN` for a
    /// band that follows.
    pub hold: Vec<f64>,
    /// The last round's measured minus predicted, level taken out, dB.
    pub gap: Vec<f64>,
    /// The last round's gain, over the median gain of the level bands, dB.
    pub c: Vec<f64>,
    /// The last round's measured level, in the plain sweep's level, dB.
    pub m: Vec<f64>,
    /// What each band is doing, as last judged.
    pub state: Vec<State>,
    /// The last judged round's measured minus target per band, dB (`NaN` before a
    /// band is judged, or where it was not finite).
    pub err: Vec<f64>,
    /// How closely two sweeps of the same thing agree, dB: the least robust spread
    /// (1.4826 · median |gap|) any round's gaps showed. Infinite before a round.
    pub repeat_db: f64,
    /// Rounds observed.
    pub rounds: usize,
    /// Each remembered round's gain and level minus `raw`, stored band-major (one cache
    /// line per band) so per-band regression scans contiguous memory, plus running O(1)
    /// regression sums `[sc, sdm, scc, scm]` per band.
    hist_c: Vec<[f64; MEMORY]>,
    hist_dm: Vec<[f64; MEMORY]>,
    sums: Vec<[f64; 4]>,
    held: usize,
    /// Ring-buffer write cursor (slot of the oldest entry once `held == MEMORY`).
    ring_pos: usize,
    flips: Vec<u8>,
    prev_gap: Vec<f64>,
    prev_err: Vec<f64>,
    prev2_err: Vec<f64>,
    /// The latest gain measured under the target and its error, and over it.
    under: Vec<(f64, f64)>,
    over: Vec<(f64, f64)>,
    scratch: Vec<f64>,
}

impl Model {
    /// The model after the plain sweep read `raw`: no residual, full delivery.
    #[must_use]
    pub fn new(raw: &[f64]) -> Self {
        let n = raw.len();
        Model {
            raw: raw.to_vec(),
            r: vec![0.0; n],
            e: vec![1.0; n],
            fallback: vec![false; n],
            hold: vec![f64::NAN; n],
            gap: vec![0.0; n],
            c: vec![0.0; n],
            m: raw.to_vec(),
            state: vec![State::Out; n],
            err: vec![f64::NAN; n],
            repeat_db: f64::INFINITY,
            rounds: 0,
            hist_c: vec![[0.0; MEMORY]; n],
            hist_dm: vec![[0.0; MEMORY]; n],
            sums: vec![[0.0; 4]; n],
            held: 0,
            ring_pos: 0,
            flips: vec![0; n],
            prev_gap: vec![f64::NAN; n],
            prev_err: vec![f64::NAN; n],
            prev2_err: vec![f64::NAN; n],
            under: vec![(f64::NAN, f64::NAN); n],
            over: vec![(f64::NAN, f64::NAN); n],
            scratch: vec![0.0; n],
        }
    }

    /// The closest a band has to come to the target, and the smallest gap worth
    /// acting on: [`FLOOR_DB`], or the measured repeatability when that is larger, dB.
    #[must_use]
    pub fn tolerance_db(&self) -> f64 {
        if self.repeat_db.is_finite() {
            FLOOR_DB.max(self.repeat_db)
        } else {
            FLOOR_DB
        }
    }

    /// Learn from one round: `measured` through a correction of gain `c` per band.
    /// `level` marks the bands whose median sets the round's level against the model
    /// (and the gain's: a correction's overall level is not a lift); a band whose
    /// `measured` is not finite (too quiet to read) is left as it was.
    pub fn observe(&mut self, c: &[f64], measured: &[f64], level: &[bool]) {
        let n = self.raw.len();
        let c = &c[..n];
        let measured = &measured[..n];
        let level = &level[..n];
        let c0 = median_of(c, level, &mut self.scratch);

        let raw = &self.raw[..n];
        let r_arr = &mut self.r[..n];
        let e_arr = &mut self.e[..n];
        let c_arr = &mut self.c[..n];
        let gap_arr = &mut self.gap[..n];
        let m_arr = &mut self.m[..n];
        let scratch = &mut self.scratch[..n];

        let mut lvl_cnt = 0;
        let mut any_level = false;
        for i in 0..n {
            let ci = c[i] - c0;
            c_arr[i] = ci;
            let gi = measured[i] - (raw[i] + r_arr[i] + e_arr[i] * ci);
            gap_arr[i] = gi;
            if level[i] {
                any_level = true;
                if gi.is_finite() {
                    scratch[lvl_cnt] = gi;
                    lvl_cnt += 1;
                }
            }
        }
        let lvl = median_finite(&mut scratch[..lvl_cnt]);
        let mut abs_cnt = 0;
        for i in 0..n {
            let gi = gap_arr[i] - lvl;
            gap_arr[i] = gi;
            m_arr[i] = measured[i] - lvl;
            if level[i] && gi.is_finite() {
                scratch[abs_cnt] = gi.abs();
                abs_cnt += 1;
            }
        }
        let spread = 1.4826 * median_finite(&mut scratch[..abs_cnt]);
        if any_level {
            self.repeat_db = self.repeat_db.min(spread);
        }
        let full = self.held == MEMORY;
        let slot = self.ring_pos;
        let prev_slot = if slot == 0 { MEMORY - 1 } else { slot - 1 };
        let held = if full { MEMORY } else { self.held + 1 };
        self.held = held;
        self.ring_pos = if slot + 1 == MEMORY { 0 } else { slot + 1 };
        // A gap under the tolerance is noise; one must be twice that before it can
        // send a band out of the model.
        let tol = self.tolerance_db();
        let floor = 2.0 * tol;
        let inv_k = 1.0 / (held + 1) as f64;
        let has_prev = held >= 2;

        let hist_c = &mut self.hist_c[..n];
        let hist_dm = &mut self.hist_dm[..n];
        let sums = &mut self.sums[..n];
        let prev_gap = &mut self.prev_gap[..n];
        let fallback = &mut self.fallback[..n];
        let flips = &mut self.flips[..n];
        let hold = &mut self.hold[..n];
        let raw = &self.raw[..n];
        let c_arr = &self.c[..n];
        let m_arr = &self.m[..n];
        let gap_arr = &self.gap[..n];
        let e_arr = &mut self.e[..n];
        let r_arr = &mut self.r[..n];

        for i in 0..n {
            let ci = c_arr[i];
            let dmi = m_arr[i] - raw[i];
            let hc = &mut hist_c[i];
            let hdm = &mut hist_dm[i];
            let sum_i = &mut sums[i];
            let mut needs_recompute = !dmi.is_finite() || !sum_i[1].is_finite();
            if full {
                let oc = hc[slot];
                let odm = hdm[slot];
                if !oc.is_finite() || !odm.is_finite() {
                    needs_recompute = true;
                } else if !needs_recompute {
                    sum_i[0] -= oc;
                    sum_i[1] -= odm;
                    sum_i[2] -= oc * oc;
                    sum_i[3] -= oc * odm;
                }
            }
            hc[slot] = ci;
            hdm[slot] = dmi;
            if needs_recompute {
                let (mut sc, mut sdm, mut scc, mut scm) = (0.0, 0.0, 0.0, 0.0);
                for h in 0..held {
                    let x = hc[h];
                    let y = hdm[h];
                    sc += x;
                    sdm += y;
                    scc += x * x;
                    scm += x * y;
                }
                *sum_i = [sc, sdm, scc, scm];
            } else {
                sum_i[0] += ci;
                sum_i[1] += dmi;
                sum_i[2] += ci * ci;
                sum_i[3] += ci * dmi;
            }

            let g = gap_arr[i];
            if !g.is_finite() {
                continue;
            }
            let p = prev_gap[i];
            let g_abs = g.abs();
            if p.is_finite() && g_abs > floor {
                let p_abs = p.abs();
                if g_abs > SHRINK * p_abs {
                    fallback[i] = true;
                }
                if p_abs > floor && (g > 0.0) != (p > 0.0) {
                    flips[i] += 1;
                    if flips[i] >= 2 {
                        fallback[i] = true;
                    }
                }
            }
            prev_gap[i] = g;
            // Whether the latest raise came through: against the round before (the
            // plain sweep, at gain 0 and dm 0, before the second round).
            let (pc, pdm) = if has_prev {
                (hc[prev_slot], hdm[prev_slot])
            } else {
                (0.0, 0.0)
            };
            let dc = ci - pc;
            let dm = dmi - pdm;
            if dc > tol && dc - dm > tol && dm < FOLLOWS * dc {
                hold[i] = pc + dm.max(0.0);
            }
            // O(1) slope over every remembered round and the plain sweep (gain 0, dm 0).
            let (sc, sdm, scc, scm) = (sum_i[0], sum_i[1], sum_i[2], sum_i[3]);
            let sxx = (scc - sc * (sc * inv_k)).max(0.0);
            let sxy = scm - sc * (sdm * inv_k);
            // With one round through a correction, whatever the plain sweep missed
            // looks like gain delivered: nothing is taken to deliver more than asked
            // until a second round can tell the two apart.
            let mut e = slope(sxx, sxy);
            if !has_prev {
                e = e.min(1.0);
            }
            e_arr[i] = e;
            // The line goes through the latest round, and through the mean of the
            // rounds that agree with it while the model holds.
            let latest = dmi - e * ci;
            let (mut sum, mut cnt) = (0.0, 0.0);
            if !fallback[i] {
                for h in 0..held {
                    let v = hdm[h] - e * hc[h];
                    if (v - latest).abs() <= tol {
                        sum += v;
                        cnt += 1.0;
                    }
                }
            }
            r_arr[i] = if cnt > 0.0 { sum / cnt } else { latest };
        }
        self.rounds += 1;
    }

    /// The gain each band should play next, into `out` (over the level bands' median
    /// gain, as [`Self::c`]): where the model puts the band on the target, given the
    /// last round's `err` (measured minus target, level matched), safeguarded
    /// ([`safeguard`]). A band whose `err` is not finite keeps its gain, and so does a
    /// band [`Self::judge`] found blocked: asking for more there changes nothing in
    /// the band and bends the filters around it. A band that does not follow
    /// ([`State::Unfollowable`]) goes back to [`Self::hold`].
    pub fn plan(&mut self, err: &[f64], out: &mut [f64]) {
        let n = out.len();
        let tol = self.tolerance_db();
        let err = &err[..n];
        let c_arr = &self.c[..n];
        let m_arr = &self.m[..n];
        let raw_arr = &self.raw[..n];
        let r_arr = &self.r[..n];
        let e_arr = &self.e[..n];
        let state_arr = &self.state[..n];
        let hold_arr = &self.hold[..n];
        let fb_arr = &self.fallback[..n];
        let under = &mut self.under[..n];
        let over = &mut self.over[..n];
        for i in 0..n {
            let x = err[i];
            let c = c_arr[i];
            let st = state_arr[i];
            if st == State::Unfollowable && hold_arr[i].is_finite() {
                out[i] = hold_arr[i];
                continue;
            }
            if !x.is_finite() || !m_arr[i].is_finite() || st.blocked() {
                out[i] = c;
                continue;
            }
            if x < 0.0 {
                under[i] = (c, x);
            } else if x > 0.0 {
                over[i] = (c, x);
            }
            // The target in the model's level is `m − err`.
            let e = e_arr[i];
            let want = if fb_arr[i] {
                c - x / e
            } else {
                (m_arr[i] - x - raw_arr[i] - r_arr[i]) / e
            };
            out[i] = safeguard(want, c, x, tol, under[i], over[i]);
        }
    }

    /// The stop rule, band by band. Per band: `err`, the last round's measured minus
    /// target (level matched); `predicted`, the error even the ideal per-band solve
    /// ([`crate::optimize::ideal`]) would leave for the estimate that round played
    /// from (`NaN`: not known); `c`, the gain it played;
    /// `hi`, the band's lift limit; `chased`, whether the correction aims at the band.
    /// Sets [`Self::state`] and [`Self::err`] and returns whether the speaker is
    /// finished: every chased band is done, blocked or not judged. A band is done
    /// ([`State::Within`]) at [`Self::tolerance_db`] of the target. It is blocked
    /// when short with its gain at the limit ([`State::AtLimit`]). A band even the
    /// ideal leaves off by more than tolerance, and that measured that leftover
    /// within tolerance, is where the correction's own rules put it: not judged
    /// ([`State::Out`]). It is blocked when it does not follow the gain played
    /// ([`State::Unfollowable`]: [`Self::observe`] set its [`Self::hold`], so call
    /// this after it); when it was on the curve the round before and drifted off at
    /// the same gain by no more than that band's measured `repeat` (how far its rounds
    /// differ, dB; `NaN` while not known: no such stall); or when it is no closer than
    /// two rounds ago by more than the repeatability ([`State::Stalled`], and it stays
    /// so while it is off the target).
    pub fn judge(
        &mut self,
        err: &[f64],
        predicted: &[f64],
        c: &[f64],
        hi: &[f64],
        chased: &[bool],
        repeat: &[f64],
    ) -> bool {
        let n = err.len();
        let tol = self.tolerance_db();
        let better = if self.repeat_db.is_finite() {
            IMPROVE_DB.max(self.repeat_db)
        } else {
            IMPROVE_DB
        };
        let has_prev = self.held >= 2;
        // `ring_pos` points one past the latest slot; two before `ring_pos` is the previous round.
        let prev_idx = (self.ring_pos + MEMORY - 2) % MEMORY;
        let predicted = &predicted[..n];
        let c = &c[..n];
        let hi = &hi[..n];
        let chased = &chased[..n];
        let self_c = &self.c[..n];
        let self_e = &self.e[..n];
        let hold = &self.hold[..n];
        let hist_c = &self.hist_c[..n];
        let state = &mut self.state[..n];
        let self_err = &mut self.err[..n];
        let prev_err = &mut self.prev_err[..n];
        let prev2_err = &mut self.prev2_err[..n];
        let rep_len = repeat.len();
        let mut done = true;
        for i in 0..n {
            let x = err[i];
            self_err[i] = x;
            let was = state[i];
            let st = if !chased[i] || !x.is_finite() {
                State::Out
            } else {
                let x_abs = x.abs();
                if x_abs <= tol {
                    State::Within
                } else if hold[i].is_finite() {
                    State::Unfollowable
                } else if x < 0.0 && c[i] >= hi[i] - AT_LIMIT_DB {
                    State::AtLimit
                } else if predicted[i].abs() > tol && (x - predicted[i]).abs() <= tol {
                    State::Out
                } else if was == State::Stalled
                    || (prev2_err[i].is_finite() && x_abs > prev2_err[i].abs() - better)
                {
                    State::Stalled
                } else if was == State::Within && has_prev && i < rep_len {
                    let dc = self_c[i] - hist_c[i][prev_idx];
                    let drift = x - prev_err[i] - self_e[i] * dc;
                    if dc.abs() <= tol && drift.abs() <= repeat[i] {
                        State::Stalled
                    } else {
                        State::Open
                    }
                } else {
                    State::Open
                }
            };
            state[i] = st;
            if chased[i] && x.is_finite() {
                prev2_err[i] = prev_err[i];
                prev_err[i] = x;
            }
            done &= st != State::Open;
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A band that delivers 75 % of any lift over 4 dB (3 dB between 3 and 4).
    fn compress(c: f64) -> f64 {
        if c > 4.0 { 0.75 * c } else { c.min(3.0) }
    }

    /// xorshift noise, roughly Gaussian (sum of 4 uniforms), unit variance.
    struct Noise(u64);
    impl Noise {
        fn next(&mut self) -> f64 {
            let mut s = 0.0;
            for _ in 0..4 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                s += (self.0 >> 11) as f64 / (1u64 << 53) as f64 - 0.5;
            }
            s * 3f64.sqrt()
        }
    }

    #[test]
    fn slope_reads_compression_and_leans_on_full_delivery() {
        // Plain and one round: +6 dB asked, +4.5 delivered (sxx = 18, sxy = 13.5).
        let e = slope(18.0, 13.5);
        assert!(
            (e - (13.5 + 2.25) / (18.0 + 2.25)).abs() < 1e-12 && e < 0.8,
            "{e}"
        );
        // Many rounds: the measurements decide.
        assert!((slope(1_800.0, 1_350.0) - 0.75).abs() < 0.001);
        // Gain that hardly moved says nothing: full delivery.
        assert!((slope(0.01, -0.05) - 1.0).abs() < 0.07);
        // Held in range.
        assert_eq!(slope(10.0, 100.0), E_RANGE.1);
        assert_eq!(slope(10.0, -100.0), E_RANGE.0);
        assert_eq!(slope(f64::NAN, 1.0), 1.0);
    }

    #[test]
    fn step_and_safeguards() {
        assert_eq!(step_db(6.0, -1.5, 0.75, 0.0, 12.0), 8.0);
        assert_eq!(step_db(6.0, -9.0, 0.75, 0.0, 12.0), 12.0);
        let none = (f64::NAN, f64::NAN);
        // A step is at most twice the error, and never against it.
        assert_eq!(safeguard(9.0, 2.0, -1.0, 0.5, none, none), 4.0);
        assert_eq!(safeguard(1.0, 2.0, -1.0, 0.5, none, none), 2.5);
        // Within tolerance the model may leave the gain alone (noise is not chased).
        assert_eq!(safeguard(2.0, 2.0, -0.3, 0.5, none, none), 2.0);
        // Measured under at 2 dB (-1) and over at 6 dB (+3): never outside 2..6; a
        // want outside goes where the line between the two crosses the target.
        assert_eq!(safeguard(4.0, 6.0, 3.0, 0.5, (2.0, -1.0), (6.0, 3.0)), 4.0);
        assert_eq!(safeguard(1.0, 6.0, 3.0, 0.5, (2.0, -1.0), (6.0, 3.0)), 3.0);
    }

    /// The loop on a fake as `tests/loop_converge.rs` builds it, with a fit that plays
    /// exactly what the model plans: 31 bands, 7 dB dip (bands 22-24), a +2 dB error
    /// the plain sweep misses (band 20), compression over the median gain, a 0.5 dB
    /// shelf on every played correction (bands 26 up) and 0.2 dB noise. Returns each
    /// round's rms error and the model.
    fn closed_loop(seed: u64, rounds: usize) -> (Vec<f64>, Model) {
        let n = 31;
        let mut noise = Noise(seed);
        let shape: Vec<f64> = (0..n)
            .map(|b| match b {
                22 | 24 => -4.0,
                23 => -7.0,
                10 => 3.0,
                27.. => -3.0,
                _ => 0.0,
            })
            .collect();
        let on = vec![true; n];
        let level: Vec<bool> = (0..n).map(|b| (7..=27).contains(&b)).collect();
        let raw: Vec<f64> = shape.iter().map(|s| s + 0.2 * noise.next()).collect();
        let mut m = Model::new(&raw);
        let mut c: Vec<f64> = raw.iter().map(|v| -v).collect();
        let (mut errs, mut plan, mut s) = (Vec::new(), vec![0.0; n], vec![0.0; n]);
        for _ in 0..rounds {
            let rest = median_of(&c, &level, &mut s);
            let y: Vec<f64> = (0..n)
                .map(|b| {
                    let lift = c[b] - rest;
                    let got = if lift > 0.0 { compress(lift) } else { lift };
                    shape[b]
                        + got
                        + if b == 20 { 2.0 } else { 0.0 }
                        + if b >= 26 { 0.5 } else { 0.0 }
                        + 0.2 * noise.next()
                        + 1.7
                })
                .collect();
            m.observe(&c, &y, &level);
            let mid = median_of(&y, &level, &mut s);
            let err: Vec<f64> = y.iter().map(|v| v - mid).collect();
            errs.push(rmse(&err, &on));
            m.plan(&err, &mut plan);
            c.copy_from_slice(&plan);
        }
        (errs, m)
    }

    #[test]
    fn closed_loop_reaches_the_noise_floor_without_bouncing() {
        let mut worst = [0.0f64; 5];
        for seed in 1..=40 {
            let (errs, m) = closed_loop(seed * 7_919, 5);
            for (w, e) in worst.iter_mut().zip(&errs) {
                *w = w.max(*e);
            }
            for k in 1..errs.len() {
                assert!(
                    errs[k] <= errs[k - 1] + 0.2,
                    "seed {seed}: bounced in round {}: {errs:.3?}; e {:.2?}",
                    k + 2,
                    m.e
                );
            }
            // Round 4 (the third through a correction) is at the floor: the 0.2 dB
            // noise of the round itself, and what two rounds' noise left in the model.
            assert!(errs[2] <= 0.35, "seed {seed}: {errs:.3?}; e {:.2?}", m.e);
            // The deepest band (asked the most) is seen to compress.
            assert!(m.e[23] < 0.9, "seed {seed}: {:.2?}", m.e);
        }
        println!("worst rms error by round (from 2) over 40 runs: {worst:.3?}");
    }

    /// A band that plays no lift past 2 dB leaves the model; a band that only has
    /// noise does not.
    #[test]
    fn a_gap_that_does_not_halve_falls_back() {
        let mut m = Model::new(&[0.0, 0.0, -6.0]);
        let level = [true, true, false];
        let truth = |c: &[f64]| [c[0], c[1] + 0.1, -6.0 + c[2].min(2.0)];
        let mut c = [0.0, 0.0, 6.0];
        let mut plan = [0.0; 3];
        for round in 0..3 {
            let y = truth(&c);
            m.observe(&c, &y, &level);
            m.plan(&y, &mut plan);
            c = plan;
            assert_eq!(m.fallback[..2], [false, false], "round {round}");
        }
        assert!(m.fallback[2], "gaps {:?}", m.gap);
    }

    #[test]
    fn a_gap_that_flips_sign_twice_falls_back() {
        let mut m = Model::new(&[0.0; 2]);
        let (c, level) = ([0.0; 2], [true, false]);
        // Gaps of band 1: +8, -3.9, +1.9, each under half the one before: only the
        // sign changes send it to the fallback.
        for (y, want) in [(8.0, false), (4.1, false), (6.0, true)] {
            m.observe(&c, &[0.0, y], &level);
            assert_eq!(m.fallback[1], want, "after {y}: gap {:?}", m.gap);
        }
    }

    #[test]
    fn noise_alone_never_falls_back_and_is_averaged() {
        let mut m = Model::new(&[0.0; 4]);
        let level = [true; 4];
        let noise = [
            [0.2, -0.2, 0.1, -0.1],
            [-0.3, 0.2, -0.2, 0.3],
            [0.1, 0.3, -0.3, -0.1],
        ];
        for y in &noise {
            m.observe(&[0.0; 4], y, &level);
        }
        assert!(!m.fallback.iter().any(|f| *f));
        // The residual averages the rounds: nearer nothing than any one of them.
        assert!(m.r.iter().all(|r| r.abs() < 0.2), "{:?}", m.r);
        assert!(m.repeat_db < 0.5);
    }

    #[test]
    fn stop_rule() {
        let mut m = Model::new(&[0.0; 6]);
        let chased = [true, true, true, true, false, true];
        let hi = [12.0; 6];
        // What even the ideal solve would leave: nothing, but 2 dB in band 5 (a dip
        // the target lets be). Bands 2 and 3 the ideal can reach: left off by the
        // realized fit, they stay open.
        let pred = [0.0, 0.0, 0.0, 0.0, 0.0, 2.0];
        // Round A: band 0 within, 1 short at its limit, 2 and 3 off, 4 not chased,
        // 5 off just as even the ideal would leave it: not judged, at once.
        let c = [0.0, 12.0, 3.0, 3.0, 0.0, 3.0];
        assert!(!m.judge(
            &[0.3, -3.0, 2.0, 2.0, 9.0, 2.2],
            &pred,
            &c,
            &hi,
            &chased,
            &[f64::NAN; 6]
        ));
        assert_eq!(
            m.state,
            [
                State::Within,
                State::AtLimit,
                State::Open,
                State::Open,
                State::Out,
                State::Out
            ]
        );
        assert!(!m.state[5].blocked() && m.state[1].blocked() && !m.state[0].blocked());
        assert_eq!(m.err, [0.3, -3.0, 2.0, 2.0, 9.0, 2.2]);
        // The ideal lands within tolerance (0.4) but the realized fit left 0.9: the
        // ideal can reach the band, so it stays open.
        let mut one = Model::new(&[0.0; 1]);
        assert!(!one.judge(&[0.9], &[0.4], &[0.0], &[12.0], &[true], &[f64::NAN]));
        assert_eq!(one.state, [State::Open]);
        // A blocked band keeps its gain; an open one is stepped.
        let mut plan = [0.0; 6];
        m.plan(&[0.3, -3.0, 2.0, 2.0, 9.0, 2.2], &mut plan);
        assert_eq!(plan[1], m.c[1]);
        assert!(plan[2] < m.c[2]);
        // Round B: one round back is not two: nothing stalls yet.
        assert!(!m.judge(
            &[0.3, -3.0, 1.0, 1.95, 9.0, 2.2],
            &pred,
            &c,
            &hi,
            &chased,
            &[f64::NAN; 6]
        ));
        assert_eq!(m.state[2..4], [State::Open, State::Open]);
        // Round C: band 2 within; band 3 is no closer than two rounds ago: stalled.
        assert!(m.judge(
            &[0.3, -3.0, 0.4, 1.95, 9.0, 2.2],
            &pred,
            &c,
            &hi,
            &chased,
            &[f64::NAN; 6]
        ));
        assert_eq!(m.state[2..4], [State::Within, State::Stalled]);
        // With only bands that are done or blocked, a speaker is finished at once.
        let mut m = Model::new(&[0.0; 6]);
        assert!(m.judge(
            &[0.3, -3.0, 0.2, 0.1, 9.0, 2.2],
            &pred,
            &c,
            &hi,
            &chased,
            &[f64::NAN; 6]
        ));
        // Tolerance follows the measured repeatability once it is over the floor.
        m.repeat_db = 0.8;
        assert_eq!(m.tolerance_db(), 0.8);
        assert!((rmse(&[3.0, 4.0, 100.0], &[true, true, false]) - 12.5f64.sqrt()).abs() < 1e-12);
    }

    /// A band that plays none of a 6 dB boost does not follow: blocked at once and
    /// held at what it delivered (nothing). A band that delivers 75 % of it
    /// (compression) follows, and one that delivers all of it is done.
    #[test]
    fn a_band_that_does_not_follow_the_gain_is_unfollowable() {
        let raw = [0.0, 0.0, -6.0, -6.0, -6.0];
        let level = [true, true, false, false, false];
        let mut m = Model::new(&raw);
        let c = [0.0, 0.0, 6.0, 6.0, 6.0];
        // Band 2 stays at -6; band 3 rises 4.5 dB; band 4 the full 6.
        let y = [0.0, 0.0, -6.0, -1.5, 0.0];
        m.observe(&c, &y, &level);
        let chased = [true; 5];
        assert!(!m.judge(&y, &[0.0; 5], &c, &[12.0; 5], &chased, &[f64::NAN; 5]));
        assert_eq!(
            m.state,
            [
                State::Within,
                State::Within,
                State::Unfollowable,
                State::Open,
                State::Within
            ],
            "e {:?}",
            m.e
        );
        assert!(m.state[2].blocked());
        let mut plan = [0.0; 5];
        m.plan(&y, &mut plan);
        assert_eq!((m.hold[2], plan[2]), (0.0, 0.0));
        assert!(m.hold[3].is_nan() && m.hold[4].is_nan(), "{:?}", m.hold);
    }

    /// A raise that comes through at first and then stops: the first raise follows,
    /// the next one (+3 dB asked, +0.5 delivered) does not, and the band is held at
    /// the gain before it plus what came through. A cut that moves nothing says
    /// nothing about raises.
    #[test]
    fn the_latest_raise_decides() {
        let level = [true, false, false];
        let mut m = Model::new(&[0.0, -9.0, 3.0]);
        m.observe(&[0.0, 4.0, -4.0], &[0.0, -5.0, 3.0], &level);
        assert!(m.hold.iter().all(|h| h.is_nan()), "{:?}", m.hold);
        m.observe(&[0.0, 7.0, -4.0], &[0.0, -4.5, 3.0], &level);
        assert_eq!(m.hold[1], 4.5);
        assert!(m.hold[2].is_nan());
    }

    /// A band on the curve that drifts off it at the same gain by no more than its own
    /// rounds differ is how sweeps differ: no more rounds. One that drifts further than
    /// its measured repeatability (however little), or whose gain moved, stays open.
    #[test]
    fn a_drift_within_the_bands_repeatability_at_the_same_gain_is_stalled() {
        let mut m = Model::new(&[0.0; 5]);
        let (level, on) = ([true, false, false, false, false], [true; 5]);
        let (hi, pred) = ([12.0; 5], [0.0; 5]);
        let unknown = [f64::NAN; 5];
        let c0 = [0.0, 2.0, 2.0, 2.0, 2.0];
        m.observe(&c0, &c0, &level);
        assert!(m.judge(&[0.0; 5], &pred, &c0, &hi, &on, &unknown));
        let c = [0.0, 2.0, 2.0, 1.0, 2.0];
        m.observe(&c, &[0.0, 1.4, 0.5, 0.4, 1.4], &level);
        // Band 1 drifted 0.6 dB where its rounds differ by 0.7; band 4 the same 0.6
        // where they differ by 0.3; band 2 1.5 dB; band 3's gain moved.
        let repeat = [0.7, 0.7, 0.7, 0.7, 0.3];
        assert!(!m.judge(&[0.0, -0.6, -1.5, -0.6, -0.6], &pred, &c, &hi, &on, &repeat));
        assert_eq!(
            m.state[1..],
            [State::Stalled, State::Open, State::Open, State::Open]
        );
    }

    #[test]
    fn predict_is_raw_plus_residual_plus_delivered_gain() {
        let mut out = [0.0; 2];
        predict(
            &[1.0, 2.0],
            &[0.5, 0.0],
            &[1.0, 0.75],
            &[2.0, 8.0],
            &mut out,
        );
        assert_eq!(out, [3.5, 8.0]);
    }

    #[test]
    fn memory_keeps_the_latest_rounds() {
        let mut m = Model::new(&[0.0; 2]);
        for k in 0..(MEMORY + 3) {
            m.observe(&[0.0, 0.0], &[0.0, k as f64 * 0.01], &[true, false]);
        }
        assert_eq!((m.held, m.rounds), (MEMORY, MEMORY + 3));
    }
}
