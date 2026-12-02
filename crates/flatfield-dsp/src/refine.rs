//! Refine (SPEC §4 step 6b, decision 14): check a correction with real sound and
//! fine-tune it before anything is exported.
//!
//! Each spot is measured again with every sweep played through the exact correction
//! the export would write. For position `p` of a channel, with `U_p` the plain
//! measurement, `C` the correction's filter curve and `M_p` the measurement through the
//! correction (all dB on [`crate::target::grid`]):
//!
//! * predicted `P_p = U_p + C̃` (`C̃`: `C` smoothed as a measured curve is); the mismatch `M_p − P_p` (less its mid-band mean, which
//!   is only how far the mic moved) is what the maths did not foresee;
//! * the speaker as it really behaves under this correction is `E_p = M_p − C`. Linear
//!   speakers give `E_p = U_p`; a speaker that compresses where it is boosted gives a
//!   deeper `E_p` there.
//!
//! [`refine_pass`] re-solves the correction on `E` with the plain solve's target,
//! limits and weights (ideal, then this output's
//! realization), and keeps whichever of the current and re-solved corrections has the
//! lower position-weighted error on `E`. It recommends another pass only while one
//! improves that error by at least [`STOP_IMPROVEMENT_DB`], and never past
//! [`MAX_PASSES`].

use crate::biquad::Cascade;
use crate::correction::{ChannelMode, Constraints, Correction};
use crate::optimize::{ideal, realize};
use crate::target::{
    ChannelMeasurements, ChannelRegion, MID_BAND_HZ, Rules, Target, prepare, smoothed_db,
};

/// A pass that improves the region-wide error by less than this ends refining, dB.
pub const STOP_IMPROVEMENT_DB: f64 = 0.1;
/// Most passes refining may take.
pub const MAX_PASSES: usize = 3;
/// A channel whose measurement differs from the prediction by at most this (weighted
/// RMS) matched it, dB.
pub const MATCH_DB: f64 = 0.3;

/// What refining needs: the plain measurements and the settings Review solved with.
#[derive(Clone, Debug)]
pub struct RefineInput {
    pub freqs: Vec<f64>,
    /// Each channel's plain (uncorrected) measurements, calibrated, one per spot.
    pub measured: Vec<ChannelMeasurements>,
    pub target: Target,
    pub rules: Rules,
    /// The output the correction is realized for (its exact limits and rounding).
    pub constraints: Constraints,
    pub mode: ChannelMode,
}

impl RefineInput {
    /// Solve the correction Review would: ideal, then realized for this output.
    pub fn solve(&self) -> Correction {
        let regions = prepare(&self.freqs, &self.measured, &self.target, &self.rules);
        let id = ideal(&self.freqs, &regions);
        realize(&self.freqs, &regions, &id, &self.constraints, self.mode).correction
    }

    fn smoothed_filter_curve(&self, corr: &Correction, ch: usize) -> Vec<f64> {
        let cascade = Cascade::from_specs(&corr.filters_for(ch), self.constraints.sample_rate);
        let resp: Vec<_> = self.freqs.iter().map(|&f| cascade.response(f)).collect();
        smoothed_db(&self.freqs, &resp)
    }

    fn filter_curve(&self, corr: &Correction, ch: usize) -> Vec<f64> {
        let off = corr.preamp_db + corr.channels[ch].gain_db;
        corr.response_db(ch, self.constraints.sample_rate, &self.freqs)
            .into_iter()
            .map(|x| x - off)
            .collect()
    }
}

/// One channel's check: prediction against measurement.
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelCheck {
    pub name: String,
    /// Position-weighted error vs the target the maths predicted, dB (±).
    pub predicted_error_db: f64,
    /// The same error as measured through the correction, dB (±).
    pub measured_error_db: f64,
    /// Weighted RMS of measured − predicted, dB.
    pub mismatch_db: f64,
    /// Where the measurement differs most from the prediction (1/3-octave), Hz and dB.
    pub worst_hz: f64,
    pub worst_db: f64,
    /// Spot-averaged curves for the overlay, dB on the grid: plain, predicted, measured
    /// through the correction (measured is level-matched to predicted in the mid band).
    pub before_db: Vec<f64>,
    pub predicted_db: Vec<f64>,
    pub measured_db: Vec<f64>,
}

impl ChannelCheck {
    /// The measurement matched the prediction.
    pub fn matched(&self) -> bool {
        self.mismatch_db <= MATCH_DB
    }
}

/// The outcome of one pass.
#[derive(Clone, Debug, PartialEq)]
pub struct PassResult {
    pub channels: Vec<ChannelCheck>,
    /// The correction to use from now on (the measured one when re-solving did not help).
    pub correction: Correction,
    /// The correction was changed by this pass.
    pub changed: bool,
    /// Largest change of any channel's correction curve where it counts, dB.
    pub max_change_db: f64,
    /// Region-wide error measured through the correction that was played, dB.
    pub measured_error_db: f64,
    /// Region-wide error of [`Self::correction`] on the speaker as measured, dB.
    pub expected_error_db: f64,
    /// Another pass is worth it (`changed` and fewer than [`MAX_PASSES`] taken).
    pub another_pass: bool,
}

fn mid_mean(freqs: &[f64], x: &[f64]) -> f64 {
    let (mut s, mut n) = (0.0, 0usize);
    for (f, v) in freqs.iter().zip(x) {
        if *f >= MID_BAND_HZ.0 && *f <= MID_BAND_HZ.1 {
            s += v;
            n += 1;
        }
    }
    if n == 0 { 0.0 } else { s / n as f64 }
}

fn region_error(regions: &[ChannelRegion], curves: &[Vec<f64>]) -> f64 {
    let n = regions.len().max(1) as f64;
    (regions
        .iter()
        .zip(curves)
        .map(|(r, c)| r.rms_error_db(c).powi(2))
        .sum::<f64>()
        / n)
        .sqrt()
}

/// One refine pass. `corrected[ch][p]` is channel `ch` at spot `p` measured through
/// `current` (same spots, same order, calibrated like `input.measured`). `pass` counts
/// from 1.
///
/// # Panics
///
/// Panics if `corrected` does not have the shape of `input.measured`.
pub fn refine_pass(
    input: &RefineInput,
    current: &Correction,
    corrected: &[Vec<Vec<f64>>],
    pass: usize,
) -> PassResult {
    let freqs = &input.freqs;
    let n = freqs.len();
    assert_eq!(
        corrected.len(),
        input.measured.len(),
        "one entry per channel"
    );
    let plain = prepare(freqs, &input.measured, &input.target, &input.rules);
    let curves: Vec<Vec<f64>> = (0..input.measured.len())
        .map(|ch| input.filter_curve(current, ch))
        .collect();

    // The speaker as it behaves under this correction: measured minus the correction.
    let effective: Vec<ChannelMeasurements> = input
        .measured
        .iter()
        .zip(corrected)
        .zip(&curves)
        .map(|((m, got), c)| {
            assert_eq!(
                got.len(),
                m.positions.len(),
                "{}: one curve per spot",
                m.name
            );
            ChannelMeasurements {
                name: m.name.clone(),
                positions: got
                    .iter()
                    .map(|p| p.iter().zip(c).map(|(a, b)| a - b).collect())
                    .collect(),
                weights: m.weights.clone(),
            }
        })
        .collect();
    // Same target, limits and weights as the plain solve (the speaker's natural
    // roll-off and the rules come from the plain measurement); only each position's
    // deviation is the effective one. Re-deriving them from `E` would read a band that
    // compresses as a roll-off and forbid the boost it needs.
    let eff: Vec<ChannelRegion> = prepare(freqs, &effective, &input.target, &input.rules)
        .into_iter()
        .zip(&plain)
        .map(|(e, p)| {
            let deviation_db = e
                .deviation_db
                .iter()
                .map(|d| {
                    (0..n)
                        .map(|i| {
                            d[i] + (e.target_db[i] - e.anchor_db) - (p.target_db[i] - p.anchor_db)
                        })
                        .collect()
                })
                .collect();
            ChannelRegion {
                deviation_db,
                ..p.clone()
            }
        })
        .collect();

    let channels: Vec<ChannelCheck> = (0..input.measured.len())
        .map(|ch| {
            let (m, reg) = (&input.measured[ch], &plain[ch]);
            // Compared as the measurement sees it: the correction smoothed like a
            // measured curve, so its sharp filters are not mistaken for the speaker.
            let c = &input.smoothed_filter_curve(current, ch);
            let wsum: f64 = m.weights.iter().sum::<f64>().max(f64::MIN_POSITIVE);
            let mut before = vec![0.0; n];
            let mut predicted = vec![0.0; n];
            let mut measured = vec![0.0; n];
            let mut diff_mean = vec![0.0; n];
            let (mut num, mut den) = (0.0, 0.0);
            for ((u, got), w) in m.positions.iter().zip(&corrected[ch]).zip(&m.weights) {
                let v = w / wsum;
                let pred: Vec<f64> = u.iter().zip(c).map(|(a, b)| a + b).collect();
                let raw: Vec<f64> = got.iter().zip(&pred).map(|(a, b)| a - b).collect();
                let level = mid_mean(freqs, &raw);
                for i in 0..n {
                    let d = raw[i] - level;
                    before[i] += v * u[i];
                    predicted[i] += v * pred[i];
                    measured[i] += v * (pred[i] + d);
                    diff_mean[i] += v * d;
                    if reg.in_range[i] {
                        num += reg.weight[i] * v * d * d;
                    }
                }
            }
            for i in 0..n {
                if reg.in_range[i] {
                    den += reg.weight[i];
                }
            }
            // Where the measurement departs most: 1/3-octave mean of the mismatch.
            let (mut worst_hz, mut worst_db) = (freqs[0], 0.0f64);
            for i in 0..n {
                if !reg.in_range[i] || reg.weight[i] < 0.25 {
                    continue;
                }
                let lo = freqs.partition_point(|&g| g < freqs[i] / 2f64.powf(1.0 / 6.0));
                let hi = freqs.partition_point(|&g| g <= freqs[i] * 2f64.powf(1.0 / 6.0));
                let mean = diff_mean[lo..hi].iter().sum::<f64>() / (hi - lo).max(1) as f64;
                if mean.abs() > worst_db.abs() {
                    (worst_hz, worst_db) = (freqs[i], mean);
                }
            }
            ChannelCheck {
                name: m.name.clone(),
                predicted_error_db: reg.rms_error_db(c),
                measured_error_db: eff[ch].rms_error_db(c),
                mismatch_db: if den > 0.0 { (num / den).sqrt() } else { 0.0 },
                worst_hz,
                worst_db,
                before_db: before,
                predicted_db: predicted,
                measured_db: measured,
            }
        })
        .collect();

    let measured_error_db = region_error(&eff, &curves);
    let id = ideal(freqs, &eff);
    let re = realize(freqs, &eff, &id, &input.constraints, input.mode).correction;
    let re_curves: Vec<Vec<f64>> = (0..input.measured.len())
        .map(|ch| input.filter_curve(&re, ch))
        .collect();
    let re_error = region_error(&eff, &re_curves);
    let changed = measured_error_db - re_error >= STOP_IMPROVEMENT_DB;
    let (correction, expected_error_db) = if changed {
        (re, re_error)
    } else {
        (current.clone(), measured_error_db)
    };
    let max_change_db = if changed {
        (0..input.measured.len())
            .map(|ch| {
                let a = input.filter_curve(current, ch);
                let b = input.filter_curve(&correction, ch);
                let trim = correction.channels[ch].gain_db - current.channels[ch].gain_db;
                (0..n)
                    .filter(|&i| eff[ch].in_range[i])
                    .map(|i| (b[i] - a[i] + trim).abs())
                    .fold(0.0, f64::max)
            })
            .fold(0.0, f64::max)
    } else {
        0.0
    };
    PassResult {
        channels,
        correction,
        changed,
        max_change_db,
        measured_error_db,
        expected_error_db,
        another_pass: changed && pass < MAX_PASSES,
    }
}

/// "Left speaker: predicted ±1.2 dB, measured ±1.4 dB after correction."
pub fn result_line(c: &ChannelCheck) -> String {
    format!(
        "{}: predicted ±{:.1} dB, measured ±{:.1} dB after correction.",
        speaker(&c.name),
        c.predicted_error_db,
        c.measured_error_db
    )
}

/// Whether the speaker behaved as the maths expects, in plain words.
pub fn behaviour_line(c: &ChannelCheck, adjusted: bool) -> String {
    if c.matched() {
        format!(
            "Matched the prediction within {MATCH_DB:.1} dB — your speakers behave as the \
             maths expects."
        )
    } else {
        let what = if adjusted {
            "adjusted"
        } else {
            "the correction already does as well as it can there"
        };
        format!(
            "The speakers react differently when corrected around {} — {what}.",
            hz(c.worst_hz)
        )
    }
}

fn speaker(name: &str) -> String {
    match name {
        "Speaker" => "Speaker".to_string(),
        n => format!("{n} speaker"),
    }
}

/// "150 Hz", "2.5 kHz".
fn hz(f: f64) -> String {
    if f >= 1_000.0 {
        let k = f / 1_000.0;
        if k >= 10.0 {
            format!("{k:.0} kHz")
        } else {
            format!("{k:.1} kHz")
        }
    } else if f >= 100.0 {
        format!("{:.0} Hz", (f / 10.0).round() * 10.0)
    } else {
        format!("{f:.0} Hz")
    }
}

#[cfg(test)]
mod tests;
