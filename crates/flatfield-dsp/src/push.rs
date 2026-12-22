//! How far each band may be boosted, found by measuring (SPEC decision 14, owner
//! 2026-12-04: "'Perfect' means matching the house curve as closely as these speakers
//! physically can, and the app should prove how close that is from measurements, not
//! from limits we picked").
//!
//! Per speaker and 1/3-octave band, [`Limits`] keeps two numbers: the largest boost
//! measured clean (`clean_db`) and the smallest boost measured to fail (`bad_db`). A
//! boost is the band raised over the rest of the sweep: a shape, not a loudness. How
//! loud a sweep through it may play is a separate question, answered by the session's
//! safe ceiling; a sweep the ceiling holds down tests the same boost with everything
//! quieter, as the exact preset (whose preamp keeps every band at or under the level it
//! had) plays it. Each round the solve may boost a band up to its next try
//! ([`Limits::try_db`]): [`CEILING_DB`] while nothing has failed in the band, so the first
//! round through a correction can already play the lift the band needs (a lift is
//! played under the safe ceiling whatever its size; stepping up to it 3 dB a round cost
//! a round of sweeps for every 3 dB); once a try fails, halfway between clean and failed,
//! until the two are within [`RESOLUTION_DB`]. A try is judged from the round played through it
//! ([`Limits::learn_at`]): it fails when the response did not rise by most of the boost
//! played (the speaker compresses or cannot move that much air), or when its distortion
//! went over [`thd_limit`] and the harder drive made it so.
//! Rationale and sources: docs/dsp-rationale.md, "Measure loop: pushing toward the curve".
//!
//! Only a measured failure holds a band under [`CEILING_DB`] (owner 2026-12-07: "We can
//! lift up to +12 dB when we know it won't clip and the audio science works out for
//! it"): a band nothing failed in may be lifted that far, measured through or not
//! ([`Limits::grid`]). Everything here is plain data.

use crate::deconv::{FullIr, Ir, harmonic_irs, linear_arrival, thd_vs_freq};
use crate::noise;
use crate::response;
use crate::stopping::band_centres;
use crate::sweep::Sweep;
use crate::target::BoostLimits;

/// A boost the unit tests play first, dB (once the first try of every band).
pub const FIRST_TRY_DB: f64 = 6.0;
/// The safe-level probe's step, dB.
pub const STEP_DB: f64 = 3.0;
/// No band is ever boosted more than this, dB.
pub const CEILING_DB: f64 = 12.0;
/// Clean and failed boosts this close together end the search in that band, dB.
pub const RESOLUTION_DB: f64 = 1.0;
/// A band still short of the target by more than this can come meaningfully closer, dB.
pub const CLOSER_DB: f64 = 0.5;
/// A boost played counts as tried only when it is this much over the last clean one, dB.
const NEW_DB: f64 = 0.25;
/// The solve played more than this under the boost a band was offered: it does not want
/// more there, and offering more shows nothing, dB. (Not 0: a solve rarely plays exactly
/// the cap; and not creeping up a fraction of a dB per round on a band it barely uses.)
pub const UNUSED_DB: f64 = 1.0;
/// The response fell short of the boost played by more than this (or a third of the
/// boost, if larger): the boost did not show up, dB. Same as the loop's "not as
/// predicted" threshold.
pub const NO_RISE_DB: f64 = 1.5;
/// A band driven this much harder than the plain sweep distorts at least √2 times as
/// much (distortion grows at least dB for dB with drive), dB: `20·log10(√2)`.
pub const SURE_RISE_DB: f64 = 3.010_299_956_639_812;
/// Most rounds per spot while bands are still being pushed.
pub const MAX_ROUNDS: usize = 8;

/// Distortion (THD, ratio) above which a boost counts as distorting: 10 % at and below
/// 100 Hz, 3 % at and above 400 Hz, log-interpolated between. Low notes tolerate much
/// more harmonic distortion, since their harmonics land where the ear is less sensitive
/// to them than to the fundamental's level (Fielder & Benjamin 1988); woofers' maximum
/// output is conventionally rated at 10 % THD.
#[must_use]
pub fn thd_limit(f: f64) -> f64 {
    let (lo, hi) = (0.10f64, 0.03f64);
    let t = ((f / 100.0).log2() / 2.0).clamp(0.0, 1.0);
    (lo.ln() + t * (hi.ln() - lo.ln())).exp()
}

/// Why a band's boost stops where it does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// Not stopped by anything measured (yet).
    Open,
    /// Reached [`CEILING_DB`] clean.
    Ceiling,
    /// Distorted past `bad_db`.
    Distorts,
    /// Did not get louder past `bad_db`.
    NoRise,
}

/// One band of one speaker.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Band {
    /// Centre, Hz.
    pub hz: f64,
    /// Largest boost measured clean, dB (0: the plain sweep).
    pub clean_db: f64,
    /// Smallest boost measured to fail, dB.
    pub bad_db: Option<f64>,
    pub why: Why,
    /// The last round offered a larger boost and the solve did not use it (the target
    /// needs no more, or the filters cannot follow): it played no more than the clean
    /// boost already known, or [`UNUSED_DB`] under the boost offered. Pushing further
    /// shows nothing.
    pub stalled: bool,
    /// The most any try may be, dB: [`CEILING_DB`], or less where
    /// [`Limits::set_ceiling`] holds it (the safe-level probe, whose tries are levels
    /// over the plain sweep).
    pub max_db: f64,
    /// A `NoRise` failure seen once, waiting for one retest before `bad_db` is kept
    /// (`None` when none is pending). Distortion stops at once without waiting.
    pub suspect_db: Option<f64>,
}

/// One speaker's measured boost limits, one [`Band`] per 1/3-octave band 20 Hz–20 kHz.
#[derive(Clone, Debug, PartialEq)]
pub struct Limits {
    pub bands: Vec<Band>,
}

impl Default for Limits {
    fn default() -> Self {
        Self::new()
    }
}

impl Limits {
    /// Nothing measured yet.
    #[must_use]
    pub fn new() -> Self {
        Limits {
            bands: centres()
                .into_iter()
                .map(|hz| Band {
                    hz,
                    clean_db: 0.0,
                    bad_db: None,
                    why: Why::Open,
                    stalled: false,
                    max_db: CEILING_DB,
                    suspect_db: None,
                })
                .collect(),
        }
    }

    /// The band centres every [`Limits`] uses.
    #[must_use]
    pub fn centres(&self) -> Vec<f64> {
        self.bands.iter().map(|b| b.hz).collect()
    }

    /// The boost the next round may play in band `b`.
    #[must_use]
    pub fn try_db(&self, b: usize) -> f64 {
        let x = &self.bands[b];
        let t = match (x.suspect_db, x.bad_db) {
            (Some(s), _) => s,
            (None, None) => CEILING_DB,
            (None, Some(bad)) if bad - x.clean_db > RESOLUTION_DB => 0.5 * (x.clean_db + bad),
            (None, Some(_)) => x.clean_db,
        };
        t.min(x.max_db)
    }

    /// Hold every try at or under the safe ceiling `db` (one value per band, dB over
    /// the plain sweep's level): no round may play a band louder than that.
    pub fn set_ceiling(&mut self, db: &[f64]) {
        for (x, &c) in self.bands.iter_mut().zip(db) {
            x.max_db = c.clamp(0.0, CEILING_DB);
        }
    }

    /// Whether band `b` has a larger boost still to try.
    #[must_use]
    pub fn open(&self, b: usize) -> bool {
        self.try_db(b) > self.bands[b].clean_db + NEW_DB
    }

    /// [`Self::learn_at`] for a round played at the volume-back level, where each band
    /// is driven harder than the plain sweep by exactly its boost.
    pub fn learn(&mut self, played_db: &[f64], short_db: &[f64], thd: &[f64], thd_plain: &[f64]) {
        self.learn_at(played_db, played_db, short_db, thd, thd_plain);
    }

    /// Learn from one round played through a correction. Per band: `played_db`, the
    /// boost played over the rest of the sweep; `drive_db`, how much harder than the
    /// plain sweep the band was driven (the boost, less however far the whole sweep was
    /// turned down to stay under the safe ceiling); `short_db`, how much less the
    /// response rose than the boost; `thd` and `thd_plain`, distortion (ratio) measured
    /// through the correction and with the plain sweep (`NaN`: not measurable, shows
    /// nothing). A response that rose more than [`NO_RISE_DB`] over the boost did not
    /// follow what was played (room noise rather than the speaker): it proves nothing
    /// either way.
    ///
    /// Distortion is held against a boost only when the harder drive made it (owner
    /// 2026-12-05: "You can't decide something is one or the other unless you have
    /// extreme confidence"): over [`thd_limit`], the band driven harder than the plain
    /// sweep, and risen by √2 over the plain sweep's. Where the plain sweep's was not
    /// measurable, that rise is shown only by a drive at least 3 dB harder: distortion
    /// grows at least dB for dB with drive (2nd harmonic), so only from there is it
    /// surely √2 over whatever the plain sweep's was. A band driven no harder than the
    /// plain sweep keeps whatever distortion it has there: the boost did not make it.
    pub fn learn_at(
        &mut self,
        played_db: &[f64],
        drive_db: &[f64],
        short_db: &[f64],
        thd: &[f64],
        thd_plain: &[f64],
    ) {
        let offered: Vec<f64> = (0..self.bands.len()).map(|b| self.try_db(b)).collect();
        for (b, x) in self.bands.iter_mut().enumerate() {
            let d = played_db[b];
            x.stalled = d <= x.clean_db + NEW_DB || short_db[b] < -NO_RISE_DB;
            if x.stalled {
                continue;
            }
            // Played well under the offer: what it did play is learned below, but there
            // is nothing more to offer in this band.
            x.stalled = d < offered[b] - UNUSED_DB;
            // Too quiet to read the level, and no distortion measured with confidence:
            // nothing was learned; the band stays as it was (owner 2026-12-05: unknown,
            // never assumed).
            if short_db[b].is_nan() && !thd[b].is_finite() {
                continue;
            }
            let no_rise = short_db[b] > NO_RISE_DB.max(d / 3.0);
            let rose = if thd_plain[b].is_finite() {
                drive_db[b] > NEW_DB && thd[b] > thd_plain[b] * std::f64::consts::SQRT_2
            } else {
                drive_db[b] >= SURE_RISE_DB
            };
            let distorts = thd[b] > thd_limit(x.hz) && rose;
            if distorts {
                if x.bad_db.is_none_or(|bad| d < bad) {
                    x.bad_db = Some(d);
                }
                x.suspect_db = None;
                x.why = Why::Distorts;
            } else if no_rise {
                if let Some(prev) = x.suspect_db {
                    let bad = d.min(prev);
                    if x.bad_db.is_none_or(|b| bad < b) {
                        x.bad_db = Some(bad);
                    }
                    x.suspect_db = None;
                    x.why = Why::NoRise;
                } else {
                    // Retest once before locking a NoRise limit so one noisy round does
                    // not permanently cap the band.
                    x.suspect_db = Some(d);
                    x.stalled = false;
                }
            } else {
                if x.suspect_db.is_some_and(|s| d >= s - NEW_DB) {
                    x.suspect_db = None;
                }
                x.clean_db = x.clean_db.max(d).min(CEILING_DB);
                if x.clean_db >= CEILING_DB - NEW_DB {
                    x.why = Why::Ceiling;
                }
            }
        }
    }

    /// Whether some band short of the target by more than [`CLOSER_DB`] (`shortfall_db`,
    /// per band, positive below the target) still has a larger boost to try.
    #[must_use]
    pub fn pending(&self, shortfall_db: &[f64]) -> bool {
        (0..self.bands.len())
            .any(|b| shortfall_db[b] > CLOSER_DB && self.open(b) && !self.bands[b].stalled)
    }

    /// The limits on the grid `freqs`. `trying` (the Measure loop): each band's next try,
    /// counted toward the low end too, since the next round measures it. Otherwise only
    /// a measured failure holds a band down: a band with a boost measured to fail keeps
    /// its largest clean boost; any other may be lifted to the most a try may be
    /// ([`CEILING_DB`]). Only a boost measured clean counts toward the low end. Either
    /// way `clean_db` reports only what was measured clean, never a try.
    #[must_use]
    pub fn grid(&self, freqs: &[f64], trying: bool) -> BoostLimits {
        let (mut cap_db, mut reach_db, mut clean_db) = (Vec::new(), Vec::new(), Vec::new());
        for &f in freqs {
            let b = self.band_of(f);
            let x = &self.bands[b];
            let (cap, reach) = if trying {
                (self.try_db(b), self.try_db(b))
            } else if x.bad_db.is_some() {
                (x.clean_db, x.clean_db)
            } else {
                (x.max_db, x.clean_db)
            };
            cap_db.push(cap);
            reach_db.push(reach);
            clean_db.push(x.clean_db.min(cap));
        }
        BoostLimits {
            cap_db,
            reach_db,
            clean_db,
        }
    }

    /// Index of the band `f` falls in (nearest centre, in octaves).
    #[must_use]
    pub fn band_of(&self, f: f64) -> usize {
        let mut best = 0;
        for (b, x) in self.bands.iter().enumerate() {
            if (x.hz / f).log2().abs() < (self.bands[best].hz / f).log2().abs() {
                best = b;
            }
        }
        best
    }
}

/// 1/3-octave band centres 20 Hz–20 kHz.
#[must_use]
pub fn centres() -> Vec<f64> {
    band_centres(19.0, 20_000.0)
}

/// Lead-in of the harmonic windows, samples.
const HARMONIC_PRE: usize = 256;

/// Distortion (THD ratio) per band around `centres`: the median of five points across
/// each band, from the linear IR `linear` and the full deconvolution `full` of a capture
/// of `sweep` (`NaN` where no harmonic is measurable: unknown, never "clean" or
/// "distorts").
///
/// Only a reading with "extreme confidence" counts (owner 2026-12-05: "You can't decide
/// something is one or the other unless you have extreme confidence"): the fundamental
/// and each harmonic must stand [`noise::MIN_SNR_DB`] over the noise its own window reads
/// at its own frequency ([`noise::NoisePsd`], from the same deconvolution after the IR
/// has decayed). A harmonic that clears it sits in the time slot only a product of the
/// sweep can reach, so it tracks the sweep; one under it is noise as far as anyone can
/// tell and is left out. On the owner's laptop the "distortion" read below 200 Hz equals
/// what pure noise reads (`docs/findings/2026-12-05-laptop-bass.md`): all of it is left
/// out now.
#[must_use]
pub fn band_thd(linear: &Ir, full: &FullIr, sweep: &Sweep, centres: &[f64]) -> Vec<f64> {
    let harms = harmonic_irs(full, sweep, 5, HARMONIC_PRE);
    let psd = noise::NoisePsd::of_full(full, linear_arrival(full, sweep));
    let k = noise::min_snr_power();
    let p = &sweep.params;
    let edge = 2f64.powf(1.0 / 6.0);
    centres
        .iter()
        .map(|&c| {
            let pts: Vec<f64> = (0..5)
                .map(|k| c / edge * edge.powf(f64::from(k) / 2.0))
                .collect();
            let mut v: Vec<f64> = thd_vs_freq(linear, &harms, sweep, &pts)
                .into_iter()
                .filter_map(|pt| {
                    let Some(psd) = &psd else {
                        return Some(pt.thd);
                    };
                    let f = pt.f;
                    let h1 = response::dtft(&linear.samples, linear.fs, linear.t0, f).norm();
                    if h1 * h1 < k * psd.at(f) * linear.samples.len() as f64 {
                        return None;
                    }
                    let (mut sum, mut any) = (0.0, false);
                    for (i, r) in pt.harmonics.iter().enumerate() {
                        let fk = (i + 2) as f64 * f;
                        if !r.is_finite() || fk >= p.fs / 2.0 {
                            continue;
                        }
                        let hk = r * h1;
                        let len = harms[i].samples.len() as f64;
                        if hk * hk >= k * psd.at(fk) * len {
                            sum += r * r;
                            any = true;
                        }
                    }
                    any.then(|| sum.sqrt())
                })
                .filter(|t| t.is_finite())
                .collect();
            if v.is_empty() {
                return f64::NAN;
            }
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        })
        .collect()
}

/// A prediction where no sweep can be played (a stored session): per band, the boost
/// at which distortion would reach [`thd_limit`] if it grows 1 dB per dB of drive (2nd
/// harmonic, the gentlest growth, so the prediction errs high), from the distortion
/// `thd` measured at `played_db` over the plain sweep; [`CEILING_DB`] where none was
/// measurable. Never below 0.
#[must_use]
pub fn predicted_clean_db(centres: &[f64], played_db: &[f64], thd: &[f64]) -> Vec<f64> {
    centres
        .iter()
        .zip(played_db.iter().zip(thd))
        .map(|(&hz, (&d, &t))| {
            if t.is_finite() && t > 0.0 {
                (d + 20.0 * (thd_limit(hz) / t).log10()).clamp(0.0, CEILING_DB)
            } else {
                CEILING_DB
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A band that is clean to `limit` dB: the loop's search, round by round, playing
    /// each try exactly.
    fn search(limit: f64) -> (f64, usize) {
        let mut l = Limits::new();
        let n = l.bands.len();
        let b = l.band_of(600.0);
        let mut rounds = 0;
        while l.open(b) {
            rounds += 1;
            let t = l.try_db(b);
            let mut played = vec![0.0; n];
            played[b] = t;
            let mut thd = vec![0.001; n];
            if t > limit {
                thd[b] = 0.2;
            }
            l.learn(&played, &vec![0.0; n], &thd, &vec![0.001; n]);
            assert!(rounds < 10);
        }
        (l.bands[b].clean_db, rounds)
    }

    #[test]
    fn search_finds_the_limit_within_resolution() {
        for limit in [0.5, 2.0, 4.0, 6.5, 9.0, 11.0, 15.0] {
            let (clean, rounds) = search(limit);
            println!("limit {limit}: clean {clean:.2} dB after {rounds} tries");
            assert!(clean <= limit.min(CEILING_DB) + 1e-9, "{limit}: {clean}");
            assert!(
                clean >= limit.min(CEILING_DB) - RESOLUTION_DB,
                "{limit}: {clean}"
            );
            assert!(rounds <= 6, "{limit}: {rounds}");
        }
    }

    #[test]
    fn a_boost_that_does_not_show_up_fails() {
        let mut l = Limits::new();
        let n = l.bands.len();
        let b = l.band_of(100.0);
        let mut played = vec![0.0; n];
        played[b] = 6.0;
        let mut short = vec![0.0; n];
        short[b] = 3.0;
        // First failure schedules one retest before keeping the limit.
        l.learn(&played, &short, &vec![f64::NAN; n], &vec![f64::NAN; n]);
        assert_eq!(l.bands[b].bad_db, None);
        assert_eq!(l.bands[b].suspect_db, Some(6.0));
        assert_eq!(l.try_db(b), 6.0);
        // Second failure confirms the limit and bisects.
        l.learn(&played, &short, &vec![f64::NAN; n], &vec![f64::NAN; n]);
        assert_eq!(l.bands[b].bad_db, Some(6.0));
        assert_eq!(l.bands[b].suspect_db, None);
        assert_eq!(l.bands[b].why, Why::NoRise);
        assert_eq!(l.try_db(b), 3.0);
        // 1.5 dB short of 6 is within the allowance (a third of 6 = 2 dB).
        let mut l = Limits::new();
        short[b] = 1.9;
        l.learn(&played, &short, &vec![f64::NAN; n], &vec![f64::NAN; n]);
        assert_eq!(l.bands[b].clean_db, 6.0);
    }

    /// A band where only room noise is heard does not drop with the quieter sweep, so
    /// it reads as rising more than asked: nothing is proven there.
    #[test]
    fn a_response_that_does_not_follow_the_sweep_proves_nothing() {
        let mut l = Limits::new();
        let n = l.bands.len();
        let b = l.band_of(30.0);
        let mut played = vec![0.0; n];
        played[b] = 6.0;
        let mut short = vec![0.0; n];
        short[b] = -4.0;
        l.learn(&played, &short, &vec![f64::NAN; n], &vec![f64::NAN; n]);
        assert_eq!((l.bands[b].clean_db, l.bands[b].bad_db), (0.0, None));
        assert!(l.bands[b].stalled);
    }

    /// A speaker already over the limit with the plain sweep may keep its own
    /// distortion, but not get 3 dB worse.
    #[test]
    fn own_distortion_is_not_held_against_a_boost() {
        let mut l = Limits::new();
        let n = l.bands.len();
        let b = l.band_of(200.0);
        let mut played = vec![0.0; n];
        played[b] = 6.0;
        let plain = vec![0.2; n];
        l.learn(&played, &vec![0.0; n], &vec![0.25; n], &plain);
        assert_eq!(l.bands[b].clean_db, 6.0);
        played[b] = 9.0;
        l.learn(&played, &vec![0.0; n], &vec![0.3; n], &plain);
        assert_eq!(l.bands[b].why, Why::Distorts);
    }

    /// A band whose safe ceiling is 4 dB is never tried past it, and stops there.
    #[test]
    fn tries_stay_under_the_safe_ceiling() {
        let mut l = Limits::new();
        let n = l.bands.len();
        let b = l.band_of(200.0);
        let mut ceiling = vec![CEILING_DB; n];
        ceiling[b] = 4.0;
        l.set_ceiling(&ceiling);
        assert_eq!(l.try_db(b), 4.0);
        let mut played = vec![0.0; n];
        played[b] = l.try_db(b);
        l.learn(&played, &vec![0.0; n], &vec![0.001; n], &vec![0.001; n]);
        assert_eq!(l.bands[b].clean_db, 4.0);
        assert!(!l.open(b));
        assert_eq!(l.try_db(l.band_of(1_000.0)), CEILING_DB);
    }

    /// A band the solve barely uses (offered 6 dB, played 1.4) is learned at what it
    /// played and then stalled: it does not creep up round after round, each a "new try".
    #[test]
    fn a_band_the_solve_barely_uses_is_stalled_not_crept() {
        let mut l = Limits::new();
        let n = l.bands.len();
        let b = l.band_of(1_000.0);
        let (none, mut played) = (vec![f64::NAN; n], vec![0.0; n]);
        played[b] = 1.4;
        l.learn(&played, &vec![0.0; n], &none, &none);
        assert_eq!(l.bands[b].clean_db, 1.4);
        assert!(l.bands[b].stalled);
        let mut short = vec![0.0; n];
        short[b] = 3.0;
        assert!(!l.pending(&short), "nothing to push in a stalled band");
        // Within the allowance of the offer it is still being pushed.
        let mut l = Limits::new();
        played[b] = CEILING_DB - 0.5;
        l.learn(&played, &vec![0.0; n], &none, &none);
        assert!(!l.bands[b].stalled);
        assert!(l.pending(&short));
    }

    /// A boost played with the whole sweep turned down (no room to play louder): the
    /// band is driven no harder than the plain sweep, so the boost is learned in full
    /// and the speaker's own distortion there is not held against it.
    #[test]
    fn a_boost_played_quieter_is_still_learned() {
        let mut l = Limits::new();
        let n = l.bands.len();
        let b = l.band_of(6_300.0);
        let (mut played, mut drive) = (vec![0.0; n], vec![-6.5; n]);
        played[b] = 6.0;
        drive[b] = -0.5;
        // 5 % measured in the band, none measurable with the plain sweep.
        let mut thd = vec![f64::NAN; n];
        thd[b] = 0.05;
        l.learn_at(&played, &drive, &vec![0.0; n], &thd, &vec![f64::NAN; n]);
        assert_eq!((l.bands[b].clean_db, l.bands[b].bad_db), (6.0, None));
        assert_eq!(l.try_db(b), CEILING_DB);
        // Driven 3 dB harder than the plain sweep or more, the same reading is the
        // boost's doing.
        played[b] = 9.0;
        drive[b] = 2.9;
        l.learn_at(&played, &drive, &vec![0.0; n], &thd, &vec![f64::NAN; n]);
        assert_eq!((l.bands[b].clean_db, l.bands[b].bad_db), (9.0, None));
        played[b] = 12.0;
        drive[b] = 3.1;
        l.learn_at(&played, &drive, &vec![0.0; n], &thd, &vec![f64::NAN; n]);
        assert_eq!(l.bands[b].bad_db, Some(12.0));
        assert_eq!(l.bands[b].why, Why::Distorts);
    }

    /// Only a measured failure holds a band under the ceiling.
    #[test]
    fn only_a_failure_caps_a_band() {
        let mut l = Limits::new();
        let (clean, failed) = (l.band_of(1_000.0), l.band_of(100.0));
        l.bands[clean].clean_db = 6.0;
        l.bands[failed].clean_db = 3.0;
        l.bands[failed].bad_db = Some(4.0);
        let g = l.grid(&[100.0, 1_000.0, 8_000.0], false);
        assert_eq!(g.cap_db, vec![3.0, CEILING_DB, CEILING_DB]);
        assert_eq!(g.reach_db, vec![3.0, 6.0, 0.0]);
        assert_eq!(g.clean_db, vec![3.0, 6.0, 0.0]);
    }

    #[test]
    fn thd_limit_numbers() {
        assert!((thd_limit(50.0) - 0.10).abs() < 1e-12);
        assert!((thd_limit(200.0) - (0.10f64 * 0.03).sqrt()).abs() < 1e-12);
        assert!((thd_limit(2_000.0) - 0.03).abs() < 1e-12);
    }

    #[test]
    fn prediction_from_distortion() {
        // 1 % at the plain sweep, limit 3 %: 9.5 dB more.
        let p = predicted_clean_db(&[1_000.0], &[0.0], &[0.01]);
        assert!((p[0] - 20.0 * 3f64.log10()).abs() < 1e-9);
        // Measured through a 9 dB boost at 6 %: twice the limit, so 6 dB less.
        let p = predicted_clean_db(&[1_000.0, 1_000.0], &[9.0, 0.0], &[0.06, f64::NAN]);
        assert!((p[0] - (9.0 - 20.0 * 2f64.log10())).abs() < 1e-9);
        assert_eq!(p[1], CEILING_DB);
    }

    #[test]
    fn pending_only_where_short_and_open() {
        let mut l = Limits::new();
        let n = l.bands.len();
        assert!(!l.pending(&vec![0.4; n]));
        assert!(l.pending(&vec![1.0; n]));
        for x in &mut l.bands {
            x.clean_db = 5.0;
            x.bad_db = Some(5.5);
        }
        assert!(!l.pending(&vec![3.0; n]));
    }

    #[test]
    fn one_noisy_no_rise_is_retested_before_keeping() {
        let mut l = Limits::new();
        let n = l.bands.len();
        let nan = vec![f64::NAN; n];
        let mut played = vec![0.0; n];
        let mut short = vec![0.0; n];
        played[10] = 3.0;
        short[10] = 1.6; // one noisy reading: 1.6 dB short of a 3 dB lift
        l.learn(&played, &short, &nan, &nan);
        assert_eq!(
            l.bands[10].bad_db, None,
            "one noisy no-rise must not immediately lock bad_db"
        );
        // Retest comes back clean: band is cleared and learned clean at 3.0 dB.
        short[10] = 0.0;
        l.learn(&played, &short, &nan, &nan);
        assert_eq!(l.bands[10].bad_db, None);
        assert_eq!(l.bands[10].clean_db, 3.0);
    }

    #[test]
    fn false_limits_under_half_db_noise_stay_below_two_percent() {
        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }
            fn unit(&mut self) -> f64 {
                (self.next() >> 11) as f64 / (1u64 << 53) as f64
            }
            fn normal(&mut self) -> f64 {
                let (a, b) = (self.unit().max(1e-300), self.unit());
                (-2.0 * a.ln()).sqrt() * (2.0 * std::f64::consts::PI * b).cos()
            }
        }
        let mut rng = Rng(0x5EED_1234_ABCD_0001);
        let sessions = 4000usize;
        let sigma = 0.56f64;
        let mut hit = 0usize;
        let mut extra_rounds = 0usize;
        for _ in 0..sessions {
            let mut l = Limits::new();
            let n = l.bands.len();
            let need: Vec<f64> = (0..n)
                .map(|_| {
                    if rng.unit() < 0.33 {
                        0.0
                    } else {
                        12.0 * rng.unit()
                    }
                })
                .collect();
            let mut retest_rounds = 0usize;
            for _round in 2..=MAX_ROUNDS {
                let had_suspect = l.bands.iter().any(|b| b.suspect_db.is_some());
                let played: Vec<f64> = (0..n).map(|b| need[b].min(l.try_db(b))).collect();
                let short: Vec<f64> = (0..n)
                    .map(|_| sigma * std::f64::consts::SQRT_2 * rng.normal())
                    .collect();
                let thd = vec![f64::NAN; n];
                l.learn(&played, &short, &thd, &thd);
                if had_suspect {
                    retest_rounds += 1;
                }
            }
            extra_rounds += retest_rounds;
            if l.bands.iter().any(|b| b.bad_db.is_some()) {
                hit += 1;
            }
        }
        let rate = 100.0 * hit as f64 / sessions as f64;
        let mean_extra_rounds = extra_rounds as f64 / sessions as f64;
        // A stereo laptop spot plays 3 sweeps per round (L, R, Both), ~7.5 s per sweep (~22.5 s/round).
        println!(
            "false limit rate at sigma=0.56 dB: {rate:.2}% ({hit}/{sessions}); \
             mean extra retest rounds/speaker: {mean_extra_rounds:.3} \
             ({:.2} extra sweeps, {:.1} s/spot at 3 sweeps/round, 7.5 s/sweep)",
            mean_extra_rounds * 3.0,
            mean_extra_rounds * 3.0 * 7.5
        );
        assert!(rate < 2.0, "false limit rate {rate:.2}% must be < 2%");
    }

    #[test]
    fn true_no_rise_limit_still_found_and_distortion_stops_immediately() {
        // Distortion stops on the very first reading (no retest).
        let mut l = Limits::new();
        let n = l.bands.len();
        let b = l.band_of(600.0);
        let mut played = vec![0.0; n];
        played[b] = 6.0;
        let mut thd = vec![0.001; n];
        thd[b] = 0.2;
        l.learn(&played, &vec![0.0; n], &thd, &vec![0.001; n]);
        assert_eq!(l.bands[b].bad_db, Some(6.0));
        assert_eq!(l.bands[b].why, Why::Distorts);

        // A true NoRise compression limit is still found within RESOLUTION_DB.
        for limit in [2.0, 4.0, 6.5, 9.0] {
            let mut l = Limits::new();
            let mut rounds = 0;
            while l.open(b) {
                rounds += 1;
                let t = l.try_db(b);
                let mut played = vec![0.0; n];
                played[b] = t;
                let mut short = vec![0.0; n];
                if t > limit {
                    // Hard cap at `limit`: anything above fails the no-rise threshold.
                    short[b] = (t - limit).max(NO_RISE_DB.max(t / 3.0) + 0.5);
                }
                l.learn(&played, &short, &vec![f64::NAN; n], &vec![f64::NAN; n]);
                assert!(rounds <= 12, "limit {limit}: too many rounds ({rounds})");
            }
            let clean = l.bands[b].clean_db;
            assert!(
                clean <= limit + 1e-9 && clean >= limit - RESOLUTION_DB,
                "limit {limit}: clean {clean:.2} after {rounds} rounds"
            );
        }
    }
}
