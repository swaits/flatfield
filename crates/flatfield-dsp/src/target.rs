//! What a correction aims at, and with what weight (SPEC §6 item 2, §7.1, §7.2).
//!
//! [`prepare`] turns each channel's measured responses (one smoothed dB curve per
//! position, on the shared 48 points/octave grid) into a [`ChannelRegion`]: the target
//! curve, every position's deviation from it, a per-frequency weight, and the per-frequency
//! limits on the correction. The rules of §7.2 live here as plain data; the optimizer
//! ([`crate::optimize`]) only minimizes the weighted error inside those limits.
//! Rationale and references: `docs/dsp-rationale.md`, "Correction optimizer".

use crate::deconv::Ir;
use crate::fdw::{FdwParams, fdw_response_with_params};
use crate::response::log_grid;
use crate::smoothing;
use num_complex::Complex64;

/// Band whose level anchors the target and matches channels (SPEC §6 item 4).
pub const MID_BAND_HZ: (f64, f64) = (500.0, 2_000.0);

/// The analysis grid every curve here lives on: 20 Hz–20 kHz, 48 points/octave.
pub fn grid() -> Vec<f64> {
    log_grid(20.0, 20_000.0, 48)
}

/// Power-domain variable smoothing (§6 item 3) of a complex response on `freqs`, in dB.
pub fn smoothed_db(freqs: &[f64], response: &[Complex64]) -> Vec<f64> {
    let power: Vec<f64> = response.iter().map(|c| c.norm_sqr()).collect();
    smoothing::variable(freqs, &power)
        .iter()
        .map(|&p| 10.0 * p.max(1e-24).log10())
        .collect()
}

/// One position's optimizer input from its combined IR (the `ir` of
/// [`crate::repeats::Combined`]): FDW response on [`grid`], variable-smoothed, in dB.
/// Microphone calibration (`flatfield-cal`) is added by the caller, in dB, afterwards.
pub fn position_db(ir: &Ir, fdw: &FdwParams) -> Vec<f64> {
    let freqs = grid();
    let r = fdw_response_with_params(&ir.samples, ir.fs, ir.t0, &freqs, fdw);
    smoothed_db(&freqs, &r)
}

/// Target curve settings (§7.1). The person adjusts bass level and tilt only.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Target {
    /// Shelf below ~[`BASS_SHELF_HZ`], dB (positive = more bass).
    pub bass_db: f64,
    /// Slope above 1 kHz, dB per octave (negative = darker).
    pub tilt_db_per_octave: f64,
}

/// Corner of the bass-level shelf.
pub const BASS_SHELF_HZ: f64 = 120.0;

impl Target {
    /// Flat.
    pub fn flat() -> Self {
        Target {
            bass_db: 0.0,
            tilt_db_per_octave: 0.0,
        }
    }

    /// Nearfield (laptop/desktop): flat with a gentle −0.5 dB/octave tilt above 1 kHz.
    pub fn nearfield() -> Self {
        Target {
            bass_db: 0.0,
            tilt_db_per_octave: -0.5,
        }
    }

    /// Shape in dB at `f` before anchoring.
    pub fn shape_db(&self, f: f64) -> f64 {
        let shelf = self.bass_db / (1.0 + (f / BASS_SHELF_HZ).powi(2));
        let tilt = self.tilt_db_per_octave * (f / 1_000.0).log2().max(0.0);
        shelf + tilt
    }
}

/// The non-negotiable defaults of §7.2, as data.
#[derive(Clone, Debug, PartialEq)]
pub struct Rules {
    /// Largest boost of the combined correction, dB (6 nearfield, 3 rooms).
    pub boost_cap_db: f64,
    /// Deepest cut of the combined correction, dB (negative).
    pub cut_floor_db: f64,
    /// No data below this (the sweep's lower edge): no weight, no boost.
    pub low_limit_hz: f64,
    /// Full correction below this; above it see `broad_above_limit`. `None` = 20 kHz.
    pub upper_limit_hz: Option<f64>,
    /// Above the upper limit: `true` corrects only broad (octave-smoothed) tonal balance,
    /// `false` corrects nothing.
    pub broad_above_limit: bool,
    /// Distortion guard: `true` at a grid point forbids boost there (from THD vs
    /// frequency once it is measured). Must match the grid length.
    pub no_boost: Option<Vec<bool>>,
    /// No null-filling: give narrow dips and position-dependent regions near-zero weight.
    pub null_weighting: bool,
    /// Where an output's fixed filter bank places its filters: see [`BankDensity`].
    pub bank_density: BankDensity,
}

/// Relative filter density of an output's fixed bank by band, `(from_hz, to_hz, density)`:
/// 1 is the even log spacing; outside every band the density is 1. Set per scenario,
/// never from the measured data, so the bank (and so the solve) stays the same from one
/// measurement to the next.
pub type BankDensity = &'static [(f64, f64, f64)];

/// Nearfield (laptop) bank: half as dense below 80 Hz, where the speaker plays little and
/// the boost cap is low; 2.5 times as dense over 80–250 Hz, where small enclosures put
/// their sharpest resonances and the deepest cuts are needed; twice as dense above 5 kHz,
/// where the correction runs along the boost cap and a denser bank follows the cap more
/// closely. Chosen on the 8-spot laptop session of 2026-12-02 (docs/dsp-rationale.md).
pub const NEARFIELD_BANK_DENSITY: BankDensity = &[
    (0.0, 80.0, 0.5),
    (80.0, 250.0, 2.5),
    (5_000.0, f64::INFINITY, 2.0),
];

impl Rules {
    /// Laptop/desktop defaults: 6 dB boost cap, cuts to −15 dB, broad-only above 10 kHz.
    pub fn nearfield() -> Self {
        Rules {
            boost_cap_db: 6.0,
            cut_floor_db: -15.0,
            low_limit_hz: 20.0,
            upper_limit_hz: Some(10_000.0),
            broad_above_limit: true,
            no_boost: None,
            null_weighting: true,
            bank_density: NEARFIELD_BANK_DENSITY,
        }
    }

    /// Room defaults: as nearfield with a 3 dB boost cap and an evenly spaced bank.
    pub fn room() -> Self {
        Rules {
            boost_cap_db: 3.0,
            bank_density: &[],
            ..Rules::nearfield()
        }
    }
}

/// Spread across positions (dB, weighted standard deviation) at which a frequency keeps
/// half its weight, at least; weight falls as `1 / (1 + (σ/σ₀)⁴)`.
pub const SPREAD_DB: f64 = 1.5;
/// `σ₀` is also at least this many times the channel's typical spread (the median `σ`
/// over the correction range): "high spread" means high for this measurement. Nearfield
/// spots around both ears differ by 4–6 dB at every frequency; an absolute 1.5 dB scale
/// gave every frequency of such a session ~1% weight, so nothing got corrected
/// (docs/findings/2026-12-02-laptop.md).
pub const SPREAD_REL: f64 = 2.0;
/// Depth below the one-octave running median at which a dip keeps half its weight.
pub const DIP_DB: f64 = 2.0;
/// Weight floor: no frequency inside the correction range counts for less than this in
/// the solve (the missing weight holds the correction at 0 dB there,
/// [`crate::optimize`]), and the boost limit `cap × weight` of "no null-filling" never
/// falls below `cap × WEIGHT_FLOOR` (0.3 dB at a 6 dB cap).
pub const WEIGHT_FLOOR: f64 = 0.05;

/// The boost limit rises by at most the whole boost cap over this many octaves (see
/// [`prepare`]): the ideal's edges stay within what one filter of the realization can
/// follow, so the fit has one clear answer rather than several near-equal compromises.
pub const BOOST_RAMP_OCT: f64 = 1.0 / 3.0;

/// One channel as measured: a smoothed dB curve per position on the grid, and weights.
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelMeasurements {
    pub name: String,
    /// `positions[p][i]`: dB at grid point `i` for position `p`.
    pub positions: Vec<Vec<f64>>,
    /// Weight of each position (any positive scale).
    pub weights: Vec<f64>,
}

/// One channel, ready to optimize: everything the error depends on.
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelRegion {
    pub name: String,
    /// Measured mid-band level, dB (position-weighted mean over [`MID_BAND_HZ`]).
    pub anchor_db: f64,
    /// Natural LF −6 dB point (Hz); no boost below it.
    pub lf_cutoff_hz: f64,
    /// Target in dB at each grid point.
    pub target_db: Vec<f64>,
    /// Each position's level-normalized response minus the target, dB.
    pub deviation_db: Vec<Vec<f64>>,
    /// Position weights, summing to 1.
    pub position_weights: Vec<f64>,
    /// Frequency weight in [0, 1].
    pub weight: Vec<f64>,
    /// Lowest and highest allowed correction at each grid point, dB.
    pub min_db: Vec<f64>,
    pub max_db: Vec<f64>,
    /// Inside the correction range (low limit to upper limit): counts in error reports.
    pub in_range: Vec<bool>,
    /// The scenario's bank layout ([`Rules::bank_density`]).
    pub bank_density: BankDensity,
}

impl ChannelRegion {
    /// Error of a correction curve `corr_db` (dB at each grid point), position-weighted
    /// RMS over the correction range, frequency-weighted by [`Self::weight`].
    pub fn rms_error_db(&self, corr_db: &[f64]) -> f64 {
        let (mut num, mut den) = (0.0, 0.0);
        for (i, &c) in corr_db.iter().enumerate() {
            if !self.in_range[i] {
                continue;
            }
            for (d, &v) in self.deviation_db.iter().zip(&self.position_weights) {
                let e = d[i] + c;
                num += self.weight[i] * v * e * e;
            }
            den += self.weight[i];
        }
        if den > 0.0 { (num / den).sqrt() } else { 0.0 }
    }
}

fn mid_band_mean(freqs: &[f64], x: &[f64]) -> f64 {
    let (mut s, mut n) = (0.0, 0usize);
    for (f, v) in freqs.iter().zip(x) {
        if *f >= MID_BAND_HZ.0 && *f <= MID_BAND_HZ.1 {
            s += v;
            n += 1;
        }
    }
    assert!(n > 0, "grid has no points in the mid band");
    s / n as f64
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        0.5 * (v[n / 2 - 1] + v[n / 2])
    }
}

/// Natural LF −6 dB point: scanning down from the mid band, the first frequency where the
/// 1/3-octave smoothed power average drops 6 dB below the mid-band level. `freqs[0]` when
/// it never does.
pub fn lf_cutoff_hz(freqs: &[f64], avg_third_db: &[f64], anchor_db: f64) -> f64 {
    let start = freqs.partition_point(|&f| f < MID_BAND_HZ.0);
    (0..start)
        .rev()
        .find(|&i| avg_third_db[i] < anchor_db - 6.0)
        .map_or(freqs[0], |i| freqs[i])
}

/// Apply targets and rules to every channel (positions are kept separate throughout).
///
/// # Panics
///
/// Panics, with a plain message, if a channel has no positions, a curve's or the
/// `no_boost` mask's length does not match `freqs`, or any value is not finite.
pub fn prepare(
    freqs: &[f64],
    channels: &[ChannelMeasurements],
    target: &Target,
    rules: &Rules,
) -> Vec<ChannelRegion> {
    if let Some(m) = &rules.no_boost {
        assert_eq!(
            m.len(),
            freqs.len(),
            "no_boost mask has {} points; the grid has {}",
            m.len(),
            freqs.len()
        );
    }
    assert!(
        freqs.iter().all(|f| f.is_finite() && *f > 0.0),
        "grid frequencies must be finite and positive"
    );
    channels
        .iter()
        .map(|ch| prepare_channel(freqs, ch, target, rules))
        .collect()
}

fn prepare_channel(
    freqs: &[f64],
    ch: &ChannelMeasurements,
    target: &Target,
    rules: &Rules,
) -> ChannelRegion {
    let n = freqs.len();
    assert!(!ch.positions.is_empty(), "{}: no positions", ch.name);
    assert_eq!(
        ch.positions.len(),
        ch.weights.len(),
        "one weight per position"
    );
    for (p, curve) in ch.positions.iter().enumerate() {
        assert_eq!(
            curve.len(),
            n,
            "{}: position {p} has {} points; the grid has {n}",
            ch.name,
            curve.len()
        );
        assert!(
            curve.iter().all(|x| x.is_finite()),
            "{}: position {p} has a non-finite value",
            ch.name
        );
    }
    assert!(
        ch.weights.iter().all(|w| w.is_finite() && *w >= 0.0),
        "{}: position weights must be finite and not negative",
        ch.name
    );
    let wsum: f64 = ch.weights.iter().sum();
    assert!(wsum > 0.0, "position weights must sum above zero");
    let v: Vec<f64> = ch.weights.iter().map(|w| w / wsum).collect();
    let upper = rules.upper_limit_hz.unwrap_or(f64::INFINITY);

    // Level-normalize every position to the channel's mid-band level (§6 item 2).
    let mids: Vec<f64> = ch
        .positions
        .iter()
        .map(|p| mid_band_mean(freqs, p))
        .collect();
    let anchor: f64 = mids.iter().zip(&v).map(|(m, w)| m * w).sum();
    let mut x: Vec<Vec<f64>> = ch
        .positions
        .iter()
        .zip(&mids)
        .map(|(p, m)| p.iter().map(|d| d - m + anchor).collect())
        .collect();

    // Spot-to-spot level differences are legitimate (a spot 10 cm further away is just
    // quieter): after the mid-band match, also remove each spot's broadband level offset
    // from the others over the correction range, so a level difference adds no spread.
    let band: Vec<usize> = (0..n)
        .filter(|&i| freqs[i] >= rules.low_limit_hz && freqs[i] <= upper)
        .collect();
    if !band.is_empty() {
        let mean_at =
            |x: &[Vec<f64>], i: usize| -> f64 { x.iter().zip(&v).map(|(p, w)| w * p[i]).sum() };
        let means: Vec<f64> = band.iter().map(|&i| mean_at(&x, i)).collect();
        let offsets: Vec<f64> = x
            .iter()
            .map(|p| {
                band.iter().zip(&means).map(|(&i, m)| p[i] - m).sum::<f64>() / band.len() as f64
            })
            .collect();
        for (p, o) in x.iter_mut().zip(&offsets) {
            for d in p.iter_mut() {
                *d -= o;
            }
        }
    }

    // Power average across positions, and its 1/3-octave smoothing for the LF cutoff.
    let avg_power: Vec<f64> = (0..n)
        .map(|i| {
            x.iter()
                .zip(&v)
                .map(|(p, w)| w * 10f64.powf(p[i] / 10.0))
                .sum()
        })
        .collect();
    let avg_db: Vec<f64> = avg_power.iter().map(|p| 10.0 * p.log10()).collect();
    let third_db: Vec<f64> = smoothing::fractional_octave(freqs, &avg_power, 3.0)
        .iter()
        .map(|p| 10.0 * p.log10())
        .collect();
    let lf_cutoff = lf_cutoff_hz(freqs, &third_db, anchor);

    // Weights: spread across positions and depth below the one-octave running median.
    let spread: Vec<f64> = (0..n)
        .map(|i| {
            let mean: f64 = x.iter().zip(&v).map(|(p, w)| w * p[i]).sum();
            x.iter()
                .zip(&v)
                .map(|(p, w)| w * (p[i] - mean).powi(2))
                .sum::<f64>()
                .sqrt()
        })
        .collect();
    let in_range: Vec<f64> = (0..n)
        .filter(|&i| freqs[i] >= rules.low_limit_hz && freqs[i] <= upper)
        .map(|i| spread[i])
        .collect();
    let typical = if in_range.is_empty() {
        0.0
    } else {
        median(in_range)
    };
    let spread_scale = SPREAD_DB.max(SPREAD_REL * typical);
    let weight: Vec<f64> = (0..n)
        .map(|i| {
            let f = freqs[i];
            if f < rules.low_limit_hz || (f > upper && !rules.broad_above_limit) {
                return 0.0;
            }
            if !rules.null_weighting {
                return 1.0;
            }
            let lo = freqs.partition_point(|&g| g < f / 2f64.sqrt());
            let hi = freqs.partition_point(|&g| g <= f * 2f64.sqrt());
            let depth = (median(avg_db[lo..hi].to_vec()) - avg_db[i]).max(0.0);
            let spread_w = 1.0 / (1.0 + (spread[i] / spread_scale).powi(4));
            let dip_w = 1.0 / (1.0 + (depth / DIP_DB).powi(4));
            spread_w * dip_w
        })
        .collect();

    // Above the upper limit only broad tonal balance: octave-smoothed data there.
    if rules.broad_above_limit && upper < freqs[n - 1] {
        for p in &mut x {
            let power: Vec<f64> = p.iter().map(|d| 10f64.powf(d / 10.0)).collect();
            let broad = smoothing::fractional_octave(freqs, &power, 1.0);
            for i in 0..n {
                if freqs[i] > upper {
                    p[i] = 10.0 * broad[i].log10();
                }
            }
        }
    }

    // Target: anchored to the mid band; below the LF cutoff it follows the roll-off.
    let shape: Vec<f64> = freqs.iter().map(|&f| target.shape_db(f)).collect();
    let shape_mid = mid_band_mean(freqs, &shape);
    let target_db: Vec<f64> = (0..n)
        .map(|i| {
            if freqs[i] < lf_cutoff {
                third_db[i]
            } else {
                anchor + shape[i] - shape_mid
            }
        })
        .collect();

    let mut min_db = vec![rules.cut_floor_db; n];
    let mut max_db = vec![rules.boost_cap_db; n];
    for i in 0..n {
        let f = freqs[i];
        let masked = rules.no_boost.as_ref().is_some_and(|m| m[i]);
        if f < lf_cutoff || masked {
            max_db[i] = 0.0;
        }
        // Below the sweep's low edge nothing was measured: no boost and no cut.
        if f < rules.low_limit_hz || (f > upper && !rules.broad_above_limit) {
            max_db[i] = 0.0;
            min_db[i] = 0.0;
        }
        // No null-filling: weight alone only stops the pull, so a de-weighted frequency
        // may also only be boosted in proportion to its weight.
        if rules.null_weighting {
            max_db[i] = max_db[i].min(rules.boost_cap_db * weight[i].max(WEIGHT_FLOOR));
        }
    }
    // A limit a filter can follow: the boost limit may rise no faster than the whole cap
    // over [`BOOST_RAMP_OCT`] (its largest lower envelope with that slope). It only ever
    // tightens: the boost ramps in above the LF cutoff and the cap × weight limit's
    // narrow notches widen into slopes a peaking filter of Q ≤ 6 can follow.
    let slope = rules.boost_cap_db.max(0.0) / BOOST_RAMP_OCT;
    let oct: Vec<f64> = freqs.iter().map(|f| f.log2()).collect();
    for i in 1..n {
        max_db[i] = max_db[i].min(max_db[i - 1] + slope * (oct[i] - oct[i - 1]));
    }
    for i in (0..n - 1).rev() {
        max_db[i] = max_db[i].min(max_db[i + 1] + slope * (oct[i + 1] - oct[i]));
    }
    ChannelRegion {
        name: ch.name.clone(),
        anchor_db: anchor,
        lf_cutoff_hz: lf_cutoff,
        deviation_db: x
            .iter()
            .map(|p| p.iter().zip(&target_db).map(|(a, t)| a - t).collect())
            .collect(),
        target_db,
        position_weights: v,
        weight,
        min_db,
        max_db,
        in_range: freqs
            .iter()
            .map(|&f| f >= rules.low_limit_hz && f <= upper.min(freqs[n - 1]))
            .collect(),
        bank_density: rules.bank_density,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_is_anchored_to_mid_band_level() {
        let freqs = grid();
        let ch = ChannelMeasurements {
            name: "L".into(),
            positions: vec![vec![-7.0; freqs.len()], vec![-9.0; freqs.len()]],
            weights: vec![1.0, 1.0],
        };
        let r = &prepare(&freqs, &[ch], &Target::nearfield(), &Rules::nearfield())[0];
        assert!((r.anchor_db + 8.0).abs() < 1e-12);
        assert!((mid_band_mean(&freqs, &r.target_db) + 8.0).abs() < 1e-12);
        // Nearfield tilt: 10 kHz is −0.5 · log2(10) below 1 kHz.
        let at = |f: f64| r.target_db[freqs.partition_point(|&g| g < f)];
        let drop = at(1_000.0) - at(9_990.0);
        assert!(
            (drop - 0.5 * (9_990f64 / 1_000.0).log2()).abs() < 0.05,
            "{drop}"
        );
    }

    #[test]
    fn bass_knob_raises_lows_only() {
        let t = Target {
            bass_db: 4.0,
            tilt_db_per_octave: 0.0,
        };
        assert!((t.shape_db(20.0) - 4.0 / (1.0 + (20.0f64 / 120.0).powi(2))).abs() < 1e-12);
        assert!(t.shape_db(5_000.0) < 0.01);
    }

    fn flat_channel(n: usize) -> ChannelMeasurements {
        ChannelMeasurements {
            name: "L".into(),
            positions: vec![vec![-7.0; n], vec![-9.0; n]],
            weights: vec![1.0, 1.0],
        }
    }

    /// Below the sweep's low edge nothing was measured: neither boost nor cut there.
    #[test]
    fn nothing_below_low_limit() {
        let freqs = grid();
        let rules = Rules {
            low_limit_hz: 50.0,
            ..Rules::nearfield()
        };
        let r = &prepare(
            &freqs,
            &[flat_channel(freqs.len())],
            &Target::flat(),
            &rules,
        )[0];
        for (i, &f) in freqs.iter().enumerate() {
            if f < 50.0 {
                assert_eq!(
                    (r.min_db[i], r.max_db[i], r.weight[i]),
                    (0.0, 0.0, 0.0),
                    "{f} Hz"
                );
            }
        }
    }

    #[test]
    #[should_panic(expected = "L: position 1 has a non-finite value")]
    fn rejects_non_finite_input() {
        let freqs = grid();
        let mut ch = flat_channel(freqs.len());
        ch.positions[1][100] = f64::NAN;
        prepare(&freqs, &[ch], &Target::flat(), &Rules::nearfield());
    }

    #[test]
    #[should_panic(expected = "no_boost mask has 10 points; the grid has 480")]
    fn rejects_short_no_boost_mask() {
        let freqs = grid();
        let rules = Rules {
            no_boost: Some(vec![false; 10]),
            ..Rules::nearfield()
        };
        prepare(
            &freqs,
            &[flat_channel(freqs.len())],
            &Target::flat(),
            &rules,
        );
    }
}
