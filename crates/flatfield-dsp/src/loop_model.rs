//! The Measure loop's model of one speaker under its correction (owner 2026-12-07: "it's
//! the alternation between PREDICTED and CORRECTED+MEASURED that over some set of sweeps
//! (ideally the minimal number of sweeps) gets us to PERFECTION").
//!
//! Per band the speaker played through a correction of gain `c` dB is predicted as
//! `raw + r + e·c`: `raw` the plain sweep's reading, `r` a residual (whatever the plain
//! sweep and the filter model missed) and `e` how much of a gain change the speaker
//! delivers (1: all of it; a speaker that compresses delivers less). After every round
//! through a correction, [`Model::observe`] compares the measurement with the
//! prediction and corrects both: `e` by secant between the last two rounds
//! ([`secant`]: change measured over change asked), `r` so the prediction meets the
//! measurement (a running mean while the model holds, so sweep-to-sweep noise averages
//! out).
//!
//! A band whose prediction does not get better (its gap did not halve from one round
//! to the next, or changed sign twice) leaves the model ([`Model::fallback`]): it keeps
//! no memory, and its next gain is stepped straight from the last measurement
//! ([`step_db`]: `c − error / e`, held to the band's lift limit).
//!
//! The fit that turns a model into filters assumes a gain is delivered in full, so it
//! is handed [`unit_model`]: the curve whose full-delivery correction is the correction
//! this model needs. [`Model::judge`] is the stop rule: a spot is done when every band
//! is within tolerance of the target, at its limit, or no longer improving.
//!
//! Everything works on flat `f64` slices, one value per band, in the caller's order;
//! nothing here allocates after [`Model::new`].

/// A gain change smaller than this between two rounds says nothing about how much of it
/// was delivered (sweep-to-sweep noise would decide the ratio), dB.
pub const MIN_STEP_DB: f64 = 1.5;
/// The least and most of a gain change a band is taken to deliver.
pub const E_RANGE: (f64, f64) = (0.5, 1.2);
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
/// Most rounds a band's residual is averaged over.
const MEMORY: u32 = 4;

/// What one band is doing ([`Model::judge`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Not judged: nothing aims at this band.
    Out,
    /// Off the target and still coming closer.
    Open,
    /// Within tolerance of the target.
    Within,
    /// Short of the target with its gain at the lift limit.
    AtLimit,
    /// Off the target just as the model predicted: the correction it played is the
    /// best the fit has for this band, and another round would play the same.
    Predicted,
    /// Off the target, not as predicted, and no longer improving.
    Stalled,
}

/// Predicted response through a correction: `out = raw + r + e·c`.
pub fn predict(raw: &[f64], r: &[f64], e: &[f64], c: &[f64], out: &mut [f64]) {
    for i in 0..out.len() {
        out[i] = raw[i] + r[i] + e[i] * c[i];
    }
}

/// `out = measured − predicted`, with the level both differ by taken out: the median of
/// the difference over the bands `level` marks (a person who moved, a louder sweep).
/// Returns that level. `scratch` holds the median's working copy (as long as `out`).
pub fn gap(
    measured: &[f64],
    predicted: &[f64],
    level: &[bool],
    scratch: &mut [f64],
    out: &mut [f64],
) -> f64 {
    let mut n = 0;
    for i in 0..out.len() {
        out[i] = measured[i] - predicted[i];
        if level[i] && out[i].is_finite() {
            scratch[n] = out[i];
            n += 1;
        }
    }
    let s = &mut scratch[..n];
    s.sort_unstable_by(f64::total_cmp);
    let m = match n {
        0 => 0.0,
        n if n % 2 == 1 => s[n / 2],
        n => 0.5 * (s[n / 2 - 1] + s[n / 2]),
    };
    for v in out.iter_mut() {
        *v -= m;
    }
    m
}

/// How much of a gain change the band delivers, by secant: the measured change `dm`
/// over the gain change `dc` between two rounds; `e` (what was known) when the gain
/// moved less than [`MIN_STEP_DB`]. Held within [`E_RANGE`].
#[must_use]
pub fn secant(e: f64, dm: f64, dc: f64) -> f64 {
    if dc.abs() < MIN_STEP_DB || !dm.is_finite() {
        e
    } else {
        (dm / dc).clamp(E_RANGE.0, E_RANGE.1)
    }
}

/// The curve a fit that assumes full delivery must be given so that its correction is
/// the one this model needs: `out = target + (model − target) / e`. Its correction
/// `target − out` is `(target − model) / e`, which the speaker delivers as
/// `target − model`.
pub fn unit_model(model: &[f64], target: &[f64], e: &[f64], out: &mut [f64]) {
    for i in 0..out.len() {
        out[i] = target[i] + (model[i] - target[i]) / e[i];
    }
}

/// The measured-only step: the gain after `c` that takes the measured error `err`
/// (measured minus target) out when the band delivers `e` of it, held within
/// `lo..=hi`, dB.
#[must_use]
pub fn step_db(c: f64, err: f64, e: f64, lo: f64, hi: f64) -> f64 {
    (c - err / e.clamp(E_RANGE.0, E_RANGE.1)).clamp(lo, hi)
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
    /// The last round's measured minus predicted, level taken out, dB.
    pub gap: Vec<f64>,
    /// What each band is doing, as last judged.
    pub state: Vec<State>,
    /// How closely two sweeps of the same thing agree, dB: the least robust spread
    /// (1.4826 · median |gap|) any round's gaps showed. Infinite before a round.
    pub repeat_db: f64,
    /// Rounds observed.
    pub rounds: usize,
    seen: Vec<u32>,
    flips: Vec<u8>,
    prev_gap: Vec<f64>,
    prev_c: Vec<f64>,
    prev_m: Vec<f64>,
    prev_err: Vec<f64>,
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
            gap: vec![0.0; n],
            state: vec![State::Out; n],
            repeat_db: f64::INFINITY,
            rounds: 0,
            seen: vec![0; n],
            flips: vec![0; n],
            prev_gap: vec![f64::NAN; n],
            prev_c: vec![0.0; n],
            prev_m: raw.to_vec(),
            prev_err: vec![f64::NAN; n],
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
    /// `level` marks the bands whose median sets the round's level against the model;
    /// a band whose `measured` is not finite (too quiet to read) is left as it was.
    pub fn observe(&mut self, c: &[f64], measured: &[f64], level: &[bool]) {
        let n = self.raw.len();
        // Measured minus predicted, into `gap`.
        for i in 0..n {
            self.gap[i] = self.raw[i] + self.r[i] + self.e[i] * c[i];
        }
        let lvl = {
            let (g, s) = (&mut self.gap, &mut self.scratch);
            let mut k = 0;
            for i in 0..n {
                g[i] = measured[i] - g[i];
                if level[i] && g[i].is_finite() {
                    s[k] = g[i];
                    k += 1;
                }
            }
            let s = &mut s[..k];
            s.sort_unstable_by(f64::total_cmp);
            match k {
                0 => 0.0,
                k if k % 2 == 1 => s[k / 2],
                k => 0.5 * (s[k / 2 - 1] + s[k / 2]),
            }
        };
        let mut k = 0;
        for i in 0..n {
            self.gap[i] -= lvl;
            if level[i] && self.gap[i].is_finite() {
                self.scratch[k] = self.gap[i].abs();
                k += 1;
            }
        }
        if k > 0 {
            let s = &mut self.scratch[..k];
            s.sort_unstable_by(f64::total_cmp);
            self.repeat_db = self.repeat_db.min(1.4826 * s[k / 2]);
        }
        // A gap under the tolerance is noise; one must be twice that before it can
        // send a band out of the model.
        let tol = self.tolerance_db();
        let floor = 2.0 * tol;
        for i in 0..n {
            let g = self.gap[i];
            if !g.is_finite() {
                continue;
            }
            let m = measured[i] - lvl;
            let p = self.prev_gap[i];
            if p.is_finite() && g.abs() > floor {
                if g.abs() > SHRINK * p.abs() {
                    self.fallback[i] = true;
                }
                if p.abs() > floor && (g > 0.0) != (p > 0.0) {
                    self.flips[i] += 1;
                    if self.flips[i] >= 2 {
                        self.fallback[i] = true;
                    }
                }
            }
            let e = secant(self.e[i], m - self.prev_m[i], c[i] - self.prev_c[i]);
            let moved = (e - self.e[i]).abs() > 0.05;
            self.e[i] = e;
            let obs = m - self.raw[i] - e * c[i];
            if self.fallback[i] || moved || self.seen[i] == 0 || g.abs() > tol {
                // No memory: the model meets this measurement exactly.
                self.r[i] = obs;
                self.seen[i] = 1;
            } else {
                self.seen[i] = (self.seen[i] + 1).min(MEMORY);
                self.r[i] += (obs - self.r[i]) / f64::from(self.seen[i]);
            }
            self.prev_gap[i] = g;
            self.prev_c[i] = c[i];
            self.prev_m[i] = m;
        }
        self.rounds += 1;
    }

    /// The model before any correction's gain: `out = raw + r`.
    pub fn model(&self, out: &mut [f64]) {
        for i in 0..out.len() {
            out[i] = self.raw[i] + self.r[i];
        }
    }

    /// The stop rule. Per band: `err`, the last round's measured minus target (level
    /// matched); `c`, the gain it played; `hi`, the band's lift limit; `chased`, whether
    /// the correction aims at the band. Sets [`Self::state`] and returns whether the
    /// speaker is done: no chased band is still [`State::Open`]. A band is
    /// [`State::Within`] at [`Self::tolerance_db`] of the target; [`State::AtLimit`]
    /// when short with its gain at the limit; [`State::Predicted`] when the round's
    /// gap ([`Self::gap`]) is within tolerance, so the model has nothing new to act on;
    /// [`State::Stalled`] once a round brought it less than [`IMPROVE_DB`] closer (and
    /// it stays so while it is off the target and not as predicted).
    pub fn judge(&mut self, err: &[f64], c: &[f64], hi: &[f64], chased: &[bool]) -> bool {
        let tol = self.tolerance_db();
        let mut done = true;
        for i in 0..err.len() {
            let x = err[i];
            let was = self.state[i];
            self.state[i] = if !chased[i] || !x.is_finite() {
                State::Out
            } else if x.abs() <= tol {
                State::Within
            } else if x < 0.0 && c[i] >= hi[i] - AT_LIMIT_DB {
                State::AtLimit
            } else if self.gap[i].abs() <= tol {
                State::Predicted
            } else if was == State::Stalled
                || (self.prev_err[i].is_finite() && x.abs() > self.prev_err[i].abs() - IMPROVE_DB)
            {
                State::Stalled
            } else {
                State::Open
            };
            if chased[i] && x.is_finite() {
                self.prev_err[i] = x;
            }
            done &= self.state[i] != State::Open;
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

    #[test]
    fn secant_reads_compression() {
        // +6 dB asked, +4.5 delivered.
        assert!((secant(1.0, 4.5, 6.0) - 0.75).abs() < 1e-12);
        // A step too small to read keeps what was known.
        assert_eq!(secant(0.8, 0.9, 1.0), 0.8);
        // Held in range.
        assert_eq!(secant(1.0, 9.0, 3.0), E_RANGE.1);
        assert_eq!(secant(1.0, -1.0, 3.0), E_RANGE.0);
        assert_eq!(E_RANGE.0, 0.5, "a step is never more than twice the error");
        assert_eq!(secant(0.9, f64::NAN, 3.0), 0.9);
    }

    #[test]
    fn gap_takes_the_level_out() {
        let (m, p) = ([3.0, 3.0, 5.0, 9.0], [0.0, 0.0, 0.0, 0.0]);
        let (mut s, mut g) = ([0.0; 4], [0.0; 4]);
        let lvl = gap(&m, &p, &[true, true, true, false], &mut s, &mut g);
        assert_eq!(lvl, 3.0);
        assert_eq!(g, [0.0, 0.0, 2.0, 6.0]);
    }

    #[test]
    fn unit_model_asks_for_the_lift_that_delivers() {
        // 6 dB under the target, 75 % delivered: the fit must lift 8 dB.
        let mut out = [0.0];
        unit_model(&[-6.0], &[0.0], &[0.75], &mut out);
        assert!((out[0] + 8.0).abs() < 1e-12);
        assert_eq!(step_db(6.0, -1.5, 0.75, 0.0, 12.0), 8.0);
        assert_eq!(step_db(6.0, -9.0, 0.75, 0.0, 12.0), 12.0);
    }

    /// Bands: 0 and 1 linear and on target, 2 six dB short and compressing, 3 with
    /// 2 dB the plain sweep missed. The model's own steps reach the target in three
    /// rounds through a correction, with no band left to the fallback.
    #[test]
    fn model_converges_on_compression_and_a_missed_error() {
        let raw = [0.0, 0.0, -6.0, 0.0];
        let truth = |c: &[f64]| [c[0], c[1], -6.0 + compress(c[2]), 2.0 + c[3]];
        let level = [true, true, false, false];
        let mut m = Model::new(&raw);
        let (mut a, mut u) = ([0.0; 4], [0.0; 4]);
        let mut errs = Vec::new();
        for _ in 0..3 {
            m.model(&mut a);
            unit_model(&a, &[0.0; 4], &m.e, &mut u);
            let c: Vec<f64> = u.iter().map(|v| -v).collect();
            let y = truth(&c);
            m.observe(&c, &y, &level);
            errs.push(y.iter().fold(0.0f64, |w, v| w.max(v.abs())));
        }
        println!("worst error by round: {errs:.3?}; e {:.3?}", m.e);
        assert!((m.e[2] - 0.75).abs() < 0.01, "{:?}", m.e);
        assert!(errs[0] > 1.4 && errs[2] < 1e-9, "{errs:?}");
        assert!(!m.fallback.iter().any(|f| *f), "{:?}", m.fallback);
    }

    /// A band the model cannot predict (its response jumps about by itself) leaves the
    /// model; a band that settles does not.
    #[test]
    fn a_gap_that_does_not_halve_falls_back() {
        let mut m = Model::new(&[0.0; 3]);
        let level = [true, false, false];
        let c = [0.0; 3];
        m.observe(&c, &[0.0, 2.0, 2.0], &level);
        assert_eq!(m.fallback, [false; 3], "one round shows no trend");
        // Band 1 is now predicted (gap 0); band 2 moved again by more than half.
        m.observe(&c, &[0.0, 2.0, 3.5], &level);
        assert_eq!(m.fallback, [false, false, true]);
        // In fallback the model is the last measurement.
        assert_eq!(m.r[2], 3.5);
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
        // The residual averages what was seen: nearer nothing than any one round.
        assert!(m.r.iter().all(|r| r.abs() < 0.2), "{:?}", m.r);
        assert!(m.repeat_db < 0.5);
    }

    #[test]
    fn stop_rule() {
        let mut m = Model::new(&[0.0; 6]);
        let chased = [true, true, true, true, false, true];
        let hi = [12.0; 6];
        // Round A: band 0 within, 1 short at its limit, 2 and 3 off and not as
        // predicted, 4 not chased, 5 off exactly as predicted.
        let c = [0.0, 12.0, 3.0, 3.0, 0.0, 3.0];
        m.gap = vec![0.0, 0.0, 2.0, 2.0, 0.0, 0.1];
        assert!(!m.judge(&[0.3, -3.0, 2.0, 2.0, 9.0, 2.0], &c, &hi, &chased));
        assert_eq!(
            m.state,
            [
                State::Within,
                State::AtLimit,
                State::Open,
                State::Open,
                State::Out,
                State::Predicted
            ]
        );
        // Round B: band 2 came closer, band 3 did not: stalled. Band 2 keeps it open.
        assert!(!m.judge(&[0.3, -3.0, 1.0, 1.95, 9.0, 2.0], &c, &hi, &chased));
        assert_eq!(m.state[2..4], [State::Open, State::Stalled]);
        // Round C: band 2 within; a stalled band stays stalled though it moved.
        assert!(m.judge(&[0.3, -3.0, 0.4, 1.5, 9.0, 2.0], &c, &hi, &chased));
        assert_eq!(m.state[2..4], [State::Within, State::Stalled]);
        // Only predicted errors left: done.
        m.gap = vec![0.0; 6];
        assert!(Model::new(&[0.0; 6]).judge(&[2.0; 6], &c, &hi, &chased));
        // Tolerance follows the measured repeatability once it is over the floor.
        m.repeat_db = 0.8;
        assert_eq!(m.tolerance_db(), 0.8);
        assert!((rmse(&[3.0, 4.0, 100.0], &[true, true, false]) - 12.5f64.sqrt()).abs() < 1e-12);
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
}
