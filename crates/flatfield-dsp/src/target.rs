//! What a correction aims at, and with what weight (SPEC §6 item 2, §7.1, §7.2).
//!
//! [`prepare`] turns each channel's measured responses (one smoothed dB curve per
//! position, on the shared 48 points/octave grid) into a [`ChannelRegion`]: the target
//! curve, every position's deviation from it, a per-frequency weight, and the per-frequency
//! limits on the correction. The rules of §7.2 live here as plain data; the optimizer
//! ([`crate::optimize`]) only minimizes the weighted error inside those limits.
//! Rationale and references: `docs/dsp-rationale.md`, "Correction optimizer".

use crate::curves::HouseCurve;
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

/// Target curve settings (§7.1): a house curve, and the person's bass level and tilt
/// knobs on top of it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Target {
    /// The house curve this target starts from ([`HouseCurve`]).
    pub curve: HouseCurve,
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
            curve: HouseCurve::Flat,
            bass_db: 0.0,
            tilt_db_per_octave: 0.0,
        }
    }

    /// Nearfield (laptop/desktop): flat with a gentle −0.5 dB/octave tilt above 1 kHz.
    pub fn nearfield() -> Self {
        Target {
            curve: HouseCurve::Flat,
            bass_db: 0.0,
            tilt_db_per_octave: -0.5,
        }
    }

    /// A house curve as it is, with both knobs at zero.
    pub fn curve(curve: HouseCurve) -> Self {
        Target {
            curve,
            bass_db: 0.0,
            tilt_db_per_octave: 0.0,
        }
    }

    /// Shape in dB at `f` before anchoring: the curve plus the knobs.
    pub fn shape_db(&self, f: f64) -> f64 {
        let shelf = self.bass_db / (1.0 + (f / BASS_SHELF_HZ).powi(2));
        let tilt = self.tilt_db_per_octave * (f / 1_000.0).log2().max(0.0);
        self.curve.shape_db(f) + shelf + tilt
    }

    /// How far below the mid-band level the speaker's response must fall to mark its
    /// usable low end, below which the correction neither boosts nor chases the target (§7.2): the natural
    /// −6 dB point, and for the Laptop curve the boost cap, never exceeding the natural
    /// −6 dB cutoff (SPEC "Laptop curve").
    pub fn low_end_drop_db(&self, rules: &Rules) -> f64 {
        match self.curve {
            HouseCurve::Laptop => rules
                .boost_cap_db
                .clamp(LOW_END_MIN_DROP_DB, NATURAL_CUTOFF_DROP_DB),
            _ => NATURAL_CUTOFF_DROP_DB,
        }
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
    /// The measurements are room-free from this frequency up (a laptop, owner
    /// 2026-12-05; each reading's [`crate::gate`] limit, blended over the 1/3 octave
    /// above it as the reading is). There a dip has no room in it: it is the speaker's
    /// own, so its depth alone never takes weight or boost away (a position-dependent
    /// one still loses both through the spread between spots). `None`: in-room.
    pub room_free_from_hz: Option<f64>,
    /// Where an output's fixed filter bank places its filters: see [`BankDensity`].
    pub bank_density: BankDensity,
    /// Boost limits from measurement, per channel (in `prepare`'s order). When set, they
    /// replace the fixed cap (each at most `boost_cap_db`), and the low end is where the
    /// response with the boost the speaker reaches falls under the drop: the
    /// measurements decide how low the speaker plays.
    pub boost_db: Option<Vec<BoostLimits>>,
}

/// One channel's boost limits on the grid ([`crate::push::Limits::grid`]).
#[derive(Clone, Debug, PartialEq)]
pub struct BoostLimits {
    /// Largest boost allowed at each grid point, dB.
    pub cap_db: Vec<f64>,
    /// Boost counted toward the low end at each grid point, dB: only what is measured
    /// (or being measured), never an unmeasured default.
    pub reach_db: Vec<f64>,
    /// Boost measured clean at each grid point, dB (0: nothing measured). Evidence the
    /// speaker handled it there, so the excursion guard never holds a lift under it
    /// (still at most `cap_db`). A try not yet measured is not in it.
    pub clean_db: Vec<f64>,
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
            room_free_from_hz: None,
            bank_density: NEARFIELD_BANK_DENSITY,
            boost_db: None,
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
/// Range of the spots' levels (dB, highest minus lowest) up to which a dip counts as one
/// every spot shows, and from which it counts as position-dependent; smooth between.
pub const DIP_AGREE_DB: (f64, f64) = (2.0, 4.0);

/// How far the spots' levels `at` one frequency agree, in `[0, 1]`: 1 where their range is
/// within [`DIP_AGREE_DB`]`.0`, 0 from `.1` on, a cubic smoothstep between (continuous in
/// the data). Fewer than two spots show nothing about position, so they never agree.
pub fn dip_agreement(at: impl Iterator<Item = f64>) -> f64 {
    let (mut lo, mut hi, mut n) = (f64::INFINITY, f64::NEG_INFINITY, 0);
    for x in at {
        lo = lo.min(x);
        hi = hi.max(x);
        n += 1;
    }
    if n < 2 {
        return 0.0;
    }
    let (a, b) = DIP_AGREE_DB;
    let t = ((hi - lo - a) / (b - a)).clamp(0.0, 1.0);
    1.0 - t * t * (3.0 - 2.0 * t)
}

/// Width (octaves) of the running mean that separates a broad difference between spots
/// from a narrow one: only what is left of a spot's difference from the others after
/// its mean over this width is taken out counts as spread ([`prepare`]). A spot that is
/// quieter than the others over an octave of treble (off the speaker's axis) is a level
/// difference, which is real and corrected to the spots' weighted average (owner
/// 2026-12-07; rule of 2026-12-02); a dip or peak narrower than about a third of an
/// octave that one spot shows and another does not moves with the head, and is left.
/// A slope across the window passes through the mean unchanged, so a steady roll-off
/// that differs between spots adds nothing either.
pub const NARROW_OCT: f64 = 0.5;

/// A filter's skirt may reach this far (octaves) into a stretch it is not aimed at
/// ([`prepare`]'s "never further from the curve" limits).
pub const SKIRT_OCT: f64 = 1.0 / 6.0;
/// ...and no further past those limits than this, dB.
pub const AWAY_SLACK_DB: f64 = 0.25;

/// Excursion guard, dB per octave above the speaker's low end: the lift limit rises from
/// 0 at the low end by this much per octave. At a fixed drive a cone's excursion falls
/// as 1/f² above its resonance (12 dB per octave), so a lift of 12 dB one octave above
/// the low end moves the cone no further than the plain sweep already moved it at the
/// low end, which every stored sweep played. A larger lift nearer the low end would ask
/// for more excursion than anything measured shows the speaker has.
pub const EXCURSION_DB_PER_OCT: f64 = 12.0;

/// The mean of `x` over `width` octaves around each grid point, skipping `skip` points
/// (0 where every point in reach is skipped).
fn running_mean(freqs: &[f64], x: &[f64], skip: &[bool], width: f64) -> Vec<f64> {
    let half = 2f64.powf(0.5 * width);
    let (mut sum, mut cnt) = (vec![0.0; x.len() + 1], vec![0usize; x.len() + 1]);
    for i in 0..x.len() {
        sum[i + 1] = sum[i] + if skip[i] { 0.0 } else { x[i] };
        cnt[i + 1] = cnt[i] + usize::from(!skip[i]);
    }
    freqs
        .iter()
        .map(|&f| {
            let a = freqs.partition_point(|&g| g < f / half);
            let b = freqs.partition_point(|&g| g <= f * half);
            if cnt[b] > cnt[a] {
                (sum[b] - sum[a]) / (cnt[b] - cnt[a]) as f64
            } else {
                0.0
            }
        })
        .collect()
}

/// Weight floor: no frequency inside the correction range counts for less than this in
/// the solve (the missing weight holds the correction at 0 dB there,
/// [`crate::optimize`]), and the boost limit `cap × weight` of "no null-filling" never
/// falls below `cap × WEIGHT_FLOOR` (0.3 dB at a 6 dB cap).
pub const WEIGHT_FLOOR: f64 = 0.05;

/// The boost limit rises by at most the whole boost cap over this many octaves (see
/// [`prepare`]): the ideal's edges stay within what one filter of the realization can
/// follow, so the fit has one clear answer rather than several near-equal compromises.
pub const BOOST_RAMP_OCT: f64 = 1.0 / 3.0;

/// How room-free the measurements are at `f`, in `[0, 1]`: 0 below
/// [`Rules::room_free_from_hz`], 1 from a third of an octave above it, a cubic smoothstep
/// between (as the room-free reading blends in).
#[must_use]
pub fn room_free_share(rules: &Rules, f: f64) -> f64 {
    rules.room_free_from_hz.map_or(0.0, |lo| {
        let t = ((f / lo).log2() * 3.0).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    })
}

/// One channel as measured: a smoothed dB curve per position on the grid, and weights.
#[derive(Clone, Debug, PartialEq)]
pub struct ChannelMeasurements {
    pub name: String,
    /// `positions[p][i]`: dB at grid point `i` for position `p`; `NaN` where that point
    /// is too quiet to measure ([`crate::noise`]): [`prepare`] neither aims at nor
    /// corrects a point too quiet at any position.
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
    /// Natural LF −6 dB point (Hz, with [`BoostLimits::reach_db`] counted toward it): the
    /// excursion guard's anchor. The guard allows no lift below it and rises from 0 above
    /// it at [`EXCURSION_DB_PER_OCT`]; at any frequency a boost measured clean there
    /// ([`BoostLimits::clean_db`]) is allowed whatever the guard says.
    pub lf_cutoff_hz: f64,
    /// The playable low edge (Hz, at most `lf_cutoff_hz`): the 20 dB evidence point, where
    /// the measured response falls [`OUT_OF_BOUNDS_DB`] under the mid-band level. Below it
    /// nothing is aimed at, lifted or reported; from it up the speaker's output counts.
    pub playable_low_hz: f64,
    /// The top of the range the speaker plays ([`high_end_hz`]), Hz.
    pub hf_cutoff_hz: f64,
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
    /// Inside the correction range (the playable low edge to the upper limit): aimed at
    /// and counted in error reports.
    pub in_range: Vec<bool>,
    /// The rules' correction range (low limit to upper limit, measured points): where the
    /// solve holds the correction at 0 dB unless something pulls it, and the span of an
    /// output's bank. Below the playable low edge it is held, not aimed at.
    pub held: Vec<bool>,
    /// Too quiet to measure at some position ([`crate::noise`]): not aimed at, not
    /// corrected, and not evidence for anything built on the response (a high-pass).
    pub quiet: Vec<bool>,
    /// The scenario's bank layout ([`Rules::bank_density`]).
    pub bank_density: BankDensity,
    /// Per grid point, in `[0, 1]`: how much of a dip the in-room rule would have
    /// de-weighted here is instead the speaker's own and boosted, since the reading is
    /// room-free ([`Rules::room_free_from_hz`]). An output's bank follows such a dip as
    /// closely as a protected one ([`crate::optimize`]).
    pub filled_dip: Vec<f64>,
    /// Offset (≤ 0 dB) added to `target_db` when optimizing a symmetric speaker pair to its
    /// common weakest-link achievable envelope (`0.0` before pair balancing or for solo
    /// channels). Keeps `target_db` and `deviation_db` anchored to the unaltered house curve.
    pub pair_offset_db: Vec<f64>,
}

/// Find opposing symmetric speaker pairs `(left_idx, right_idx)` by matching word-bounded
/// `"Left"` ↔ `"Right"` (case-insensitive) with identical prefix and suffix. Solo channels
/// (`Center`, `Subwoofer`, `LFE`, mono) and ambiguous duplicates are left unpaired.
#[must_use]
pub fn symmetric_pairs(names: &[&str]) -> Vec<(usize, usize)> {
    use std::collections::BTreeMap;

    fn pair_key(name: &str) -> Option<(bool, String)> {
        let lower = name
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        let bytes = lower.as_bytes();
        let find_word = |word: &[u8]| -> Vec<usize> {
            let mut hits = Vec::new();
            let wlen = word.len();
            if bytes.len() < wlen {
                return hits;
            }
            for i in 0..=bytes.len() - wlen {
                if &bytes[i..i + wlen] == word {
                    let left_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
                    let right_ok =
                        i + wlen == bytes.len() || !bytes[i + wlen].is_ascii_alphanumeric();
                    if left_ok && right_ok {
                        hits.push(i);
                    }
                }
            }
            hits
        };
        let lefts = find_word(b"left");
        let rights = find_word(b"right");
        match (lefts.as_slice(), rights.as_slice()) {
            (&[pos], &[]) => {
                let mut key = String::with_capacity(lower.len() + 1);
                key.push_str(&lower[..pos]);
                key.push_str("right");
                key.push_str(&lower[pos + 4..]);
                Some((true, key))
            }
            (&[], &[_]) => Some((false, lower)),
            _ => None,
        }
    }

    let mut groups: BTreeMap<String, (Vec<usize>, Vec<usize>)> = BTreeMap::new();
    for (i, &name) in names.iter().enumerate() {
        if let Some((is_left, key)) = pair_key(name) {
            let entry = groups.entry(key).or_default();
            if is_left {
                entry.0.push(i);
            } else {
                entry.1.push(i);
            }
        }
    }
    let mut pairs: Vec<(usize, usize)> = groups
        .into_values()
        .filter_map(|(ls, rs)| {
            if ls.len() == 1 && rs.len() == 1 {
                Some((ls[0], rs[0]))
            } else {
                None
            }
        })
        .collect();
    pairs.sort_unstable();
    pairs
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
        if *f >= MID_BAND_HZ.0 && *f <= MID_BAND_HZ.1 && !v.is_nan() {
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

/// Drop below the mid-band level that marks the natural LF cutoff (§7.2), dB.
pub const NATURAL_CUTOFF_DROP_DB: f64 = 6.0;
/// The Laptop curve's low-end drop never goes under this, even with a tiny boost cap.
pub const LOW_END_MIN_DROP_DB: f64 = 1.0;
/// Octaves above `lf_cutoff_hz` over which the solver's pull toward the target blends in
/// from none (at and below the low end) to full.
pub const LOW_END_BLEND_OCT: f64 = 0.5;

/// Natural LF −6 dB point: scanning down from the mid band, the first frequency where the
/// 1/3-octave smoothed power average drops 6 dB below the mid-band level. `freqs[0]` when
/// it never does.
pub fn lf_cutoff_hz(freqs: &[f64], avg_third_db: &[f64], anchor_db: f64) -> f64 {
    low_end_hz(freqs, avg_third_db, anchor_db, NATURAL_CUTOFF_DROP_DB)
}

/// Out of bounds (owner 2026-12-07): the speaker does not play where its output is this
/// far below its mid-band level, dB.
pub const OUT_OF_BOUNDS_DB: f64 = 20.0;

/// The top of the range the speaker plays: scanning up from the mid band, the last
/// frequency before the first stretch where the 1/3-octave smoothed average is
/// [`OUT_OF_BOUNDS_DB`] or more below the mid-band level and stays there to the top of
/// the grid or for at least [`LOW_END_MIN_RUN_OCT`] (a narrower stretch is a dip inside
/// the range). The top of the grid when there is none.
pub fn high_end_hz(freqs: &[f64], avg_third_db: &[f64], anchor_db: f64) -> f64 {
    let n = freqs.len();
    let out = |i: usize| avg_third_db[i] <= anchor_db - OUT_OF_BOUNDS_DB;
    let mut i = freqs.partition_point(|&f| f <= MID_BAND_HZ.1);
    while i < n {
        if !out(i) {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < n && out(j) {
            j += 1;
        }
        if j == n || (freqs[j] / freqs[i]).log2() >= LOW_END_MIN_RUN_OCT {
            return freqs[i.saturating_sub(1)];
        }
        i = j;
    }
    freqs[n - 1]
}

/// Narrowest stretch (octaves) that counts, scanning down from the mid band: a stretch
/// below the drop narrower than this is a dip inside the range the speaker plays (left to
/// the dip weighting), not its limit, and a stretch back above the drop narrower than this
/// (a room mode poking up through the roll-off) is not the speaker playing again.
/// Fixture `old_session_2spot` has a narrow dip near 400 Hz and a separate bass roll-off.
pub const LOW_END_MIN_RUN_OCT: f64 = 0.5;

/// As [`lf_cutoff_hz`] with a chosen drop: scanning down from the mid band, the top of the
/// first stretch where the 1/3-octave smoothed average is more than `drop_db` below the
/// mid-band level, unless that stretch is narrower than [`LOW_END_MIN_RUN_OCT`] and the
/// level comes back above the drop for at least [`LOW_END_MIN_RUN_OCT`] (or to the bottom
/// of the grid) below it; then the scan goes on below. `freqs[0]` when there is none. A
/// steady roll-off never comes back, so its edge is the first crossing.
pub fn low_end_hz(freqs: &[f64], avg_third_db: &[f64], anchor_db: f64, drop_db: f64) -> f64 {
    let below = |i: usize| avg_third_db[i] < anchor_db - drop_db;
    // Lowest index of the stretch that `top` is in (all below, or all above, the drop).
    let bottom_of = |top: usize| {
        let mut b = top;
        while b > 0 && below(b - 1) == below(top) {
            b -= 1;
        }
        b
    };
    let wide = |top: usize, bottom: usize| {
        bottom == 0 || (freqs[top] / freqs[bottom]).log2() >= LOW_END_MIN_RUN_OCT
    };
    let mut i = freqs.partition_point(|&f| f < MID_BAND_HZ.0);
    while i > 0 && !below(i - 1) {
        i -= 1;
    }
    while i > 0 {
        let dip = i - 1;
        let dip_bottom = bottom_of(dip);
        if wide(dip, dip_bottom) {
            return freqs[dip];
        }
        let plays = dip_bottom - 1;
        let plays_bottom = bottom_of(plays);
        if !wide(plays, plays_bottom) {
            return freqs[dip];
        }
        i = plays_bottom;
    }
    freqs[0]
}

/// Never further from the curve: the lowest and highest correction at each grid point
/// that leaves `ch` no further from its target than it measured. Where the spots' mean
/// is short of the target the correction may lift it up to as far over as it was under
/// and may not cut; where it is over, the reverse. A filter's skirt may reach
/// [`SKIRT_OCT`] into the stretch beside the one it is aimed at (each point takes the
/// loosest limit within that reach), by [`AWAY_SLACK_DB`] at most. So a lift whose skirt
/// crosses a neighbour's limit is eased, never held down by a cut where the speaker is
/// already short (owner's session 2026-12-07: −14 dB at 9.9 kHz, 8.9 dB short there).
/// These bound the solve and the emitted filters beside [`ChannelRegion::min_db`] and
/// [`ChannelRegion::max_db`]; they are no "protected dip" and move no filter of a bank.
#[must_use]
pub fn toward_limits(freqs: &[f64], ch: &ChannelRegion) -> (Vec<f64>, Vec<f64>) {
    let n = freqs.len();
    let off: Vec<f64> = (0..n)
        .map(|i| {
            let shift = ch.pair_offset_db.get(i).copied().unwrap_or(0.0);
            ch.deviation_db
                .iter()
                .zip(&ch.position_weights)
                .map(|(d, w)| w * (d[i] - shift))
                .sum()
        })
        .collect();
    let reach = 2f64.powf(SKIRT_OCT);
    (0..n)
        .map(|i| {
            let a = freqs.partition_point(|&g| g < freqs[i] / reach);
            let b = freqs.partition_point(|&g| g <= freqs[i] * reach);
            let short = off[a..b].iter().fold(0.0f64, |m, d| m.max(-d));
            let over = off[a..b].iter().fold(0.0f64, |m, d| m.max(*d));
            (
                ch.min_db[i].max(-AWAY_SLACK_DB - 2.0 * over).min(0.0),
                ch.max_db[i].min(AWAY_SLACK_DB + 2.0 * short).max(0.0),
            )
        })
        .unzip()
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
    if let Some(caps) = &rules.boost_db {
        assert!(
            caps.iter().all(|c| [&c.cap_db, &c.reach_db, &c.clean_db]
                .iter()
                .all(|v| v.len() == freqs.len())),
            "boost limits must match the grid"
        );
    }
    channels
        .iter()
        .enumerate()
        .map(|(ci, ch)| {
            let top = rules.boost_cap_db.max(0.0);
            let lim = rules
                .boost_db
                .as_ref()
                .and_then(|c| c.get(ci))
                .map(|c| BoostLimits {
                    cap_db: c.cap_db.iter().map(|v| v.clamp(0.0, top)).collect(),
                    reach_db: c.reach_db.iter().map(|v| v.clamp(0.0, top)).collect(),
                    clean_db: c.clean_db.iter().map(|v| v.clamp(0.0, top)).collect(),
                });
            prepare_channel(freqs, ch, target, rules, lim.as_ref())
        })
        .collect()
}

/// Normalize each position to the channel's weighted mid-band anchor ([`MID_BAND_HZ`])
/// and return `(anchor_db, norm_positions, avg_db)` where `avg_db` is the weighted power
/// average across positions (`NaN` at any grid point where any position is `NaN`).
///
/// Shared by [`prepare`], Review's before plot, and `spots::average_curve` so every
/// screen and calculation uses the exact same seat average.
#[must_use]
pub fn seat_average(
    freqs: &[f64],
    positions: &[Vec<f64>],
    weights: &[f64],
) -> (f64, Vec<Vec<f64>>, Vec<f64>) {
    let n = freqs.len();
    if positions.is_empty() {
        return (0.0, Vec::new(), vec![f64::NAN; n]);
    }
    let wsum: f64 = weights.iter().take(positions.len()).sum();
    let v: Vec<f64> = if wsum > 0.0 {
        (0..positions.len())
            .map(|i| weights.get(i).copied().unwrap_or(0.0) / wsum)
            .collect()
    } else {
        vec![1.0 / positions.len() as f64; positions.len()]
    };
    let quiet: Vec<bool> = (0..n)
        .map(|i| {
            positions
                .iter()
                .any(|p| p.get(i).is_none_or(|x| x.is_nan()))
        })
        .collect();
    let mid_clean =
        (0..n).any(|i| !quiet[i] && freqs[i] >= MID_BAND_HZ.0 && freqs[i] <= MID_BAND_HZ.1);
    let mids: Vec<f64> = positions
        .iter()
        .map(|p| {
            let clean: Vec<f64> = (0..n)
                .map(|i| {
                    if quiet[i] && mid_clean {
                        f64::NAN
                    } else {
                        p[i]
                    }
                })
                .collect();
            mid_band_mean(freqs, &clean)
        })
        .collect();
    let anchor: f64 = mids.iter().zip(&v).map(|(m, w)| m * w).sum();
    let norm: Vec<Vec<f64>> = positions
        .iter()
        .zip(&mids)
        .map(|(p, &m)| p.iter().map(|&d| d - m + anchor).collect())
        .collect();
    let avg_db: Vec<f64> = (0..n)
        .map(|i| {
            if quiet[i] {
                return f64::NAN;
            }
            let pwr: f64 = norm
                .iter()
                .zip(&v)
                .map(|(p, &w)| w * 10f64.powf(p[i] / 10.0))
                .sum();
            10.0 * pwr.max(1e-24).log10()
        })
        .collect();
    (anchor, norm, avg_db)
}

fn prepare_channel(
    freqs: &[f64],
    ch: &ChannelMeasurements,
    target: &Target,
    rules: &Rules,
    proven: Option<&BoostLimits>,
) -> ChannelRegion {
    let n = freqs.len();
    let cap_at = |i: usize| proven.map_or(rules.boost_cap_db, |c| c.cap_db[i]);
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
            curve.iter().all(|x| x.is_finite() || x.is_nan()),
            "{}: position {p} has a non-finite value",
            ch.name
        );
    }
    // Too quiet to measure at any position: no aim, no weight, no boost and no cut there.
    let quiet: Vec<bool> = (0..n)
        .map(|i| ch.positions.iter().any(|p| p[i].is_nan()))
        .collect();
    let mid_clean =
        (0..n).any(|i| !quiet[i] && freqs[i] >= MID_BAND_HZ.0 && freqs[i] <= MID_BAND_HZ.1);
    // Stand-in levels for the quiet points (never aimed at): far under anything measured,
    // so the low-end scan reads the speaker as not playing there.
    let positions: Vec<Vec<f64>> = ch
        .positions
        .iter()
        .map(|p| {
            let floor = p
                .iter()
                .copied()
                .filter(|v| !v.is_nan())
                .fold(f64::INFINITY, f64::min);
            p.iter()
                .map(|&v| if v.is_nan() { floor - 40.0 } else { v })
                .collect()
        })
        .collect();
    assert!(
        ch.weights.iter().all(|w| w.is_finite() && *w >= 0.0),
        "{}: position weights must be finite and not negative",
        ch.name
    );
    let wsum: f64 = ch.weights.iter().sum();
    assert!(wsum > 0.0, "position weights must sum above zero");
    let v: Vec<f64> = ch.weights.iter().map(|w| w / wsum).collect();
    let upper = rules.upper_limit_hz.unwrap_or(f64::INFINITY);

    // Level-normalize every position to the channel's mid-band level (§6 item 2),
    // matching `seat_average` (mid-band alignment already removes any broadband level
    // offset between seats without distorting bass-only differences).
    let src = if mid_clean { &ch.positions } else { &positions };
    let (anchor, norm_src, _) = seat_average(freqs, src, &v);
    let mut x: Vec<Vec<f64>> = norm_src
        .into_iter()
        .zip(&positions)
        .map(|(norm_p, filled_p)| {
            let off = norm_p
                .iter()
                .zip(filled_p)
                .find(|(a, _)| a.is_finite())
                .map_or(0.0, |(a, b)| a - b);
            norm_p
                .into_iter()
                .zip(filled_p)
                .map(|(a, &b)| if a.is_finite() { a } else { b + off })
                .collect()
        })
        .collect();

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
    // With proven limits, the speaker plays as low as its response with the boost it
    // proved clean reaches.
    let reach_db: Vec<f64> = (0..n)
        .map(|i| third_db[i] + proven.map_or(0.0, |c| c.reach_db[i]))
        .collect();
    let lf_cutoff = low_end_hz(freqs, &reach_db, anchor, target.low_end_drop_db(rules));
    // The playable low edge: where the measured response itself is OUT_OF_BOUNDS_DB down.
    let playable_low = low_end_hz(freqs, &third_db, anchor, OUT_OF_BOUNDS_DB).min(lf_cutoff);
    // The lift measured clean at a point itself; never extrapolated from elsewhere.
    let clean_at = |i: usize| proven.map_or(0.0, |c| c.clean_db[i].min(c.cap_db[i]));
    // The top of what the speaker plays: nothing above it is aimed at, lifted or cut.
    let hf_cutoff = high_end_hz(freqs, &third_db, anchor);

    // Weights: narrow spread across positions and depth below the one-octave running
    // median. Each position's difference from the positions' mean, less its own running
    // mean over [`NARROW_OCT`]: what is left moves with the head.
    let mean_db: Vec<f64> = (0..n)
        .map(|i| x.iter().zip(&v).map(|(p, w)| w * p[i]).sum())
        .collect();
    let narrow: Vec<Vec<f64>> = x
        .iter()
        .map(|p| {
            let e: Vec<f64> = p.iter().zip(&mean_db).map(|(a, m)| a - m).collect();
            let broad = running_mean(freqs, &e, &quiet, NARROW_OCT);
            e.iter().zip(&broad).map(|(a, b)| a - b).collect()
        })
        .collect();
    let spread: Vec<f64> = (0..n)
        .map(|i| {
            narrow
                .iter()
                .zip(&v)
                .map(|(p, w)| w * p[i].powi(2))
                .sum::<f64>()
                .sqrt()
        })
        .collect();
    let in_range: Vec<f64> = (0..n)
        .filter(|&i| freqs[i] >= rules.low_limit_hz && freqs[i] <= upper && !quiet[i])
        .map(|i| spread[i])
        .collect();
    let typical = if in_range.is_empty() {
        0.0
    } else {
        median(in_range)
    };
    let spread_scale = SPREAD_DB.max(SPREAD_REL * typical);
    let mut filled_dip = vec![0.0; n];
    let mut weight: Vec<f64> = (0..n)
        .map(|i| {
            let f = freqs[i];
            if f < rules.low_limit_hz
                || (f > upper && !rules.broad_above_limit)
                || f > hf_cutoff
                || quiet[i]
            {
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
            // Room-free: a dip is the speaker's, as one every spot shows.
            filled_dip[i] = room_free_share(rules, f) * (1.0 - dip_w);
            let dip_w = dip_w + filled_dip[i];
            // A dip every spot shows is the speaker's, not the position's.
            let agree = dip_agreement(
                narrow
                    .iter()
                    .zip(&v)
                    .filter(|(_, w)| **w > 0.0)
                    .map(|(p, _)| p[i]),
            );
            spread_w * (dip_w + agree * (1.0 - dip_w))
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

    // Target: the curve exactly as defined, anchored to the mid band, at every frequency
    // (Flat is horizontal). Below the playable low edge the solver does not chase it: no
    // weight and no boost there (below), so the correction leaves what the speaker cannot
    // play alone; its pull blends in over [`LOW_END_BLEND_OCT`] octaves above that edge.
    let shape: Vec<f64> = freqs.iter().map(|&f| target.shape_db(f)).collect();
    let shape_mid = mid_band_mean(freqs, &shape);
    let target_db: Vec<f64> = shape.iter().map(|s| anchor + s - shape_mid).collect();
    if playable_low > freqs[0] {
        for i in 0..n {
            let t = ((freqs[i] / playable_low).log2() / LOW_END_BLEND_OCT).clamp(0.0, 1.0);
            weight[i] *= if freqs[i] <= playable_low {
                0.0
            } else {
                t * t * (3.0 - 2.0 * t)
            };
        }
    }

    let mut min_db = vec![rules.cut_floor_db; n];
    let mut max_db: Vec<f64> = (0..n).map(cap_at).collect();
    for i in 0..n {
        let f = freqs[i];
        let masked = rules.no_boost.as_ref().is_some_and(|m| m[i]);
        if f < playable_low || masked {
            max_db[i] = 0.0;
        }
        // Below the sweep's low edge nothing was measured, and a point too quiet to
        // measure is not known: no boost and no cut.
        if f < rules.low_limit_hz
            || (f > upper && !rules.broad_above_limit)
            || f > hf_cutoff
            || quiet[i]
        {
            max_db[i] = 0.0;
            min_db[i] = 0.0;
        }
        // No null-filling: weight alone only stops the pull, so a de-weighted frequency
        // may also only be boosted in proportion to its weight.
        if rules.null_weighting {
            max_db[i] = max_db[i].min(cap_at(i) * weight[i].max(WEIGHT_FLOOR));
        }
    }
    // Excursion guard: no lift below the LF cutoff (never the playable edge below it),
    // rising from it at EXCURSION_DB_PER_OCT. It stands in for evidence, so it never
    // holds a lift under the boost measured clean at that point: no gap at the cutoff.
    if lf_cutoff > freqs[0] {
        for i in 0..n {
            let guard = EXCURSION_DB_PER_OCT * (freqs[i] / lf_cutoff).log2().max(0.0);
            max_db[i] = max_db[i].min(guard.max(clean_at(i)));
        }
    }
    // A limit a filter can follow: the boost limit may rise no faster than the whole cap
    // over [`BOOST_RAMP_OCT`] (its largest lower envelope with that slope). It only ever
    // tightens: the boost ramps in above the LF cutoff and the cap × weight limit's
    // narrow notches widen into slopes a peaking filter of Q ≤ 6 can follow.
    let top = (0..n).map(cap_at).fold(0.0f64, f64::max);
    let slope = top / BOOST_RAMP_OCT;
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
        playable_low_hz: playable_low,
        hf_cutoff_hz: hf_cutoff,
        // A quiet point's stand-in level is not a deviation anyone measured.
        deviation_db: x
            .iter()
            .map(|p| {
                p.iter()
                    .zip(&target_db)
                    .zip(&quiet)
                    .map(|((a, t), &q)| if q { 0.0 } else { a - t })
                    .collect()
            })
            .collect(),
        target_db,
        position_weights: v,
        weight,
        min_db,
        max_db,
        in_range: freqs
            .iter()
            .zip(&quiet)
            .map(|(&f, &q)| {
                f >= rules.low_limit_hz.max(playable_low) && f <= upper.min(hf_cutoff) && !q
            })
            .collect(),
        held: freqs
            .iter()
            .zip(&quiet)
            .map(|(&f, &q)| f >= rules.low_limit_hz && f <= upper.min(hf_cutoff) && !q)
            .collect(),
        quiet,
        bank_density: rules.bank_density,
        filled_dip,
        pair_offset_db: vec![0.0; n],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The synthetic two-spot laptop fixture (crates/flatfield-app/tests/fixtures).
    fn old_session_2spot() -> Vec<ChannelMeasurements> {
        let text = include_str!(
            "../../flatfield-app/tests/fixtures/export_qc/old_session_2spot.channels.txt"
        );
        let mut out: Vec<ChannelMeasurements> = Vec::new();
        for line in text
            .lines()
            .filter(|l| !l.starts_with('#') && !l.is_empty())
        {
            let mut parts = line.split('\t');
            let name = parts.next().unwrap().to_string();
            let weight: f64 = parts.next().unwrap().parse().unwrap();
            let curve: Vec<f64> = parts
                .next()
                .unwrap()
                .split(' ')
                .map(|v| v.parse().unwrap())
                .collect();
            match out.iter_mut().find(|c| c.name == name) {
                Some(c) => {
                    c.positions.push(curve);
                    c.weights.push(weight);
                }
                None => out.push(ChannelMeasurements {
                    name,
                    positions: vec![curve],
                    weights: vec![weight],
                }),
            }
        }
        out
    }

    /// The fixture has a narrow dip near 400 Hz. The low end should follow its
    /// separate bass roll-off, below 100 Hz.
    #[test]
    fn a_narrow_dip_is_not_the_low_end() {
        let freqs = grid();
        for ch in old_session_2spot() {
            for curve in [HouseCurve::Laptop, HouseCurve::Flat] {
                let r = &prepare(
                    &freqs,
                    std::slice::from_ref(&ch),
                    &Target::curve(curve),
                    &Rules::nearfield(),
                )[0];
                println!("{} {curve:?}: low end {:.0} Hz", ch.name, r.lf_cutoff_hz);
                assert!(
                    (80.0..100.0).contains(&r.lf_cutoff_hz),
                    "{} {curve:?}: low end {:.0} Hz",
                    ch.name,
                    r.lf_cutoff_hz
                );
            }
        }
    }

    /// The stretch rule on plain data: a 0.3-octave dip is skipped, a 0.6-octave one ends the
    /// range, a short stretch that reaches the bottom of the grid counts, and a narrow peak
    /// under a narrow dip does not reopen the range.
    #[test]
    fn low_end_stretch_rule() {
        let freqs = grid();
        let curve = |dips: &[(f64, f64)]| -> Vec<f64> {
            freqs
                .iter()
                .map(|&f| {
                    if dips.iter().any(|&(lo, hi)| f >= lo && f <= hi) {
                        -10.0
                    } else {
                        0.0
                    }
                })
                .collect()
        };
        let at = |dips: &[(f64, f64)]| low_end_hz(&freqs, &curve(dips), 0.0, 6.0);
        assert_eq!(at(&[]), freqs[0]);
        let skip = at(&[(400.0, 400.0 * 2f64.powf(0.3))]);
        assert_eq!(skip, freqs[0], "a 0.3-octave dip is skipped");
        let wide = at(&[(200.0, 200.0 * 2f64.powf(0.6))]);
        assert!(
            (wide / (200.0 * 2f64.powf(0.6)) - 1.0).abs() < 0.02,
            "{wide}"
        );
        let bottom = at(&[(0.0, 22.0)]);
        assert!(bottom < 22.0 && bottom > 21.0, "{bottom}");
        // A room mode poking back up for a fifth of an octave under a narrow first dip is
        // not the speaker playing again: the edge stays at the first crossing.
        let poke = at(&[(20.0, 300.0), (300.0 * 2f64.powf(0.2), 400.0)]);
        assert!((poke / 400.0 - 1.0).abs() < 0.02, "{poke}");
    }

    /// A steady roll-off like the owner's laptop (7 dB down at 444 Hz, 13 at 353, 18 at
    /// 276, steadily lower below) keeps its edge at the first crossing, within 1/6 octave
    /// of the 457 Hz the earlier rule found.
    #[test]
    fn a_steady_roll_off_keeps_its_edge() {
        let freqs = grid();
        let pts = [
            (276.0f64, -18.0f64),
            (353.0, -13.0),
            (444.0, -7.0),
            (520.0, 0.0),
        ];
        let curve: Vec<f64> = freqs
            .iter()
            .map(|&f| {
                if f >= pts[3].0 {
                    return 0.0;
                }
                if f <= pts[0].0 {
                    // Keeps falling at the 276-353 Hz slope.
                    let s = (pts[1].1 - pts[0].1) / (pts[1].0 / pts[0].0).log2();
                    return pts[0].1 + s * (f / pts[0].0).log2();
                }
                let k = pts.windows(2).position(|w| f <= w[1].0).unwrap();
                let (a, b) = (pts[k], pts[k + 1]);
                a.1 + (b.1 - a.1) * (f / a.0).log2() / (b.0 / a.0).log2()
            })
            .collect();
        let edge = low_end_hz(&freqs, &curve, 0.0, NATURAL_CUTOFF_DROP_DB);
        let first = (0..freqs.partition_point(|&f| f < MID_BAND_HZ.0))
            .rev()
            .find(|&i| curve[i] < -NATURAL_CUTOFF_DROP_DB)
            .map(|i| freqs[i])
            .unwrap();
        assert_eq!(edge, first, "the first crossing");
        assert!((edge / 457.0).log2().abs() <= 1.0 / 6.0, "{edge:.0} Hz");
    }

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
            curve: HouseCurve::Flat,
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
        ch.positions[1][100] = f64::INFINITY;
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

    /// A synthetic laptop that rolls off at 12 dB/octave below 250 Hz (−12 dB at 125 Hz),
    /// two spots. Laptop curve, 6 dB cap: the low end is where the 1/3-octave average
    /// first falls more than 6 dB under the mid band, about half an octave below 250 Hz
    /// (≈ 177 Hz, less a little smoothing). Below it the target is the speaker's own
    /// response, the boost limit is 0, and the ideal correction never boosts.
    #[test]
    fn laptop_curve_never_boosts_below_the_low_end() {
        let freqs = grid();
        let speaker = |f: f64| {
            if f < 250.0 {
                -12.0 * (250.0 / f).log2()
            } else {
                0.0
            }
        };
        let ch = ChannelMeasurements {
            name: "L".into(),
            positions: vec![
                freqs.iter().map(|&f| speaker(f) - 7.0).collect(),
                freqs.iter().map(|&f| speaker(f) - 9.0).collect(),
            ],
            weights: vec![1.0, 1.0],
        };
        let rules = Rules::nearfield();
        let r = &prepare(&freqs, &[ch], &Target::curve(HouseCurve::Laptop), &rules)[0];
        println!(
            "synthetic laptop: low end found at {:.0} Hz",
            r.lf_cutoff_hz
        );
        assert!(
            (150.0..=200.0).contains(&r.lf_cutoff_hz),
            "low end {} Hz",
            r.lf_cutoff_hz
        );
        let id = crate::optimize::ideal(&freqs, std::slice::from_ref(r));
        let mut worst: f64 = f64::NEG_INFINITY;
        for (i, &f) in freqs.iter().enumerate() {
            if f < r.lf_cutoff_hz {
                assert_eq!(r.max_db[i], 0.0, "{f} Hz");
                worst = worst.max(id.curves_db[0][i]);
            }
        }
        println!("largest correction below the low end: {worst:+.3} dB");
        assert!(worst <= 0.05, "boost {worst} dB below the low end");
        // Above the low end the Laptop curve still asks for its shape (Harman room's
        // treble): 10 kHz sits 3.5 dB under 1 kHz.
        let at = |f: f64| r.target_db[freqs.partition_point(|&g| g < f)];
        let drop = at(1_000.0) - at(10_000.0);
        assert!((drop - 3.5).abs() < 0.1, "{drop}");
    }

    /// The low-end drop follows the boost cap for the Laptop curve only.
    #[test]
    fn low_end_drop_follows_the_cap_for_laptop_only() {
        let rules = Rules {
            boost_cap_db: 3.0,
            ..Rules::nearfield()
        };
        assert_eq!(
            Target::curve(HouseCurve::Laptop).low_end_drop_db(&rules),
            3.0
        );
        assert_eq!(
            Target::curve(HouseCurve::HarmanRoom).low_end_drop_db(&rules),
            6.0
        );
    }

    /// B5: Raising Maximum boost above 6 dB (up to 12 dB) must never let the Laptop
    /// curve lower its cutoff below the speaker's natural −6 dB roll-off.
    #[test]
    fn laptop_low_end_drop_caps_at_natural_cutoff_with_12db_boost() {
        let freqs = grid();
        let speaker = |f: f64| {
            if f < 250.0 {
                -12.0 * (250.0 / f).log2()
            } else {
                0.0
            }
        };
        let ch = ChannelMeasurements {
            name: "L".into(),
            positions: vec![
                freqs.iter().map(|&f| speaker(f) - 7.0).collect(),
                freqs.iter().map(|&f| speaker(f) - 9.0).collect(),
            ],
            weights: vec![1.0, 1.0],
        };
        let rules = Rules {
            boost_cap_db: 12.0,
            ..Rules::nearfield()
        };
        assert_eq!(
            Target::curve(HouseCurve::Laptop).low_end_drop_db(&rules),
            NATURAL_CUTOFF_DROP_DB,
            "Laptop low_end_drop_db must clamp at NATURAL_CUTOFF_DROP_DB even at 12 dB boost cap"
        );
        let flat = &prepare(&freqs, std::slice::from_ref(&ch), &Target::flat(), &rules)[0];
        let laptop = &prepare(
            &freqs,
            std::slice::from_ref(&ch),
            &Target::curve(HouseCurve::Laptop),
            &rules,
        )[0];
        assert_eq!(
            laptop.lf_cutoff_hz, flat.lf_cutoff_hz,
            "Laptop cutoff ({:.1} Hz) must not drop below natural −6 dB cutoff ({:.1} Hz)",
            laptop.lf_cutoff_hz, flat.lf_cutoff_hz
        );
        let id = crate::optimize::ideal(&freqs, std::slice::from_ref(laptop));
        let mut worst = f64::NEG_INFINITY;
        for (i, &f) in freqs.iter().enumerate() {
            if f < flat.lf_cutoff_hz {
                assert_eq!(laptop.max_db[i], 0.0, "{f} Hz");
                worst = worst.max(id.curves_db[0][i]);
            }
        }
        assert!(
            worst <= 0.05,
            "Laptop boosted {worst:+.3} dB below natural −6 dB cutoff at 12 dB cap"
        );
    }

    /// Every curve's target is the curve exactly as defined, at every frequency, whatever
    /// the speaker does (owner 2026-12-04: "Flat means flat"): Flat is horizontal at the
    /// mid-band level, under both rule sets. Below the low end the solver neither boosts nor
    /// pulls (weight 0), and its pull blends in smoothly above it.
    #[test]
    fn target_is_the_curve_and_flat_is_horizontal() {
        let freqs = grid();
        let speaker = |f: f64| {
            if f < 250.0 {
                -12.0 * (250.0 / f).log2()
            } else {
                0.0
            }
        };
        let ch = ChannelMeasurements {
            name: "L".into(),
            positions: vec![
                freqs.iter().map(|&f| speaker(f) - 7.0).collect(),
                freqs.iter().map(|&f| speaker(f) - 9.0).collect(),
            ],
            weights: vec![1.0, 1.0],
        };
        for rules in [Rules::nearfield(), Rules::room()] {
            for curve in HouseCurve::ALL {
                let t = Target::curve(curve);
                let r = &prepare(&freqs, std::slice::from_ref(&ch), &t, &rules)[0];
                assert!(
                    r.lf_cutoff_hz > 100.0,
                    "{curve:?}: low end {}",
                    r.lf_cutoff_hz
                );
                let shape_mid = mid_band_mean(
                    &freqs,
                    &freqs.iter().map(|&f| t.shape_db(f)).collect::<Vec<_>>(),
                );
                for (i, &f) in freqs.iter().enumerate() {
                    let want = r.anchor_db + t.shape_db(f) - shape_mid;
                    assert!((r.target_db[i] - want).abs() < 1e-9, "{curve:?} {f} Hz");
                    if curve == HouseCurve::Flat {
                        assert!(
                            (r.target_db[i] - r.anchor_db).abs() < 1e-9,
                            "Flat at {f} Hz"
                        );
                    }
                    if f <= r.playable_low_hz {
                        assert_eq!(r.weight[i], 0.0, "{curve:?} {f} Hz");
                    }
                    if f < r.lf_cutoff_hz {
                        // Nothing was measured clean here: no lift.
                        assert_eq!(r.max_db[i], 0.0, "{curve:?} {f} Hz");
                    }
                }
                let max_step = r
                    .weight
                    .windows(2)
                    .map(|w| (w[1] - w[0]).abs())
                    .fold(0.0f64, f64::max);
                assert!(max_step <= 0.25, "{curve:?}: weight step {max_step:.3}");
            }
        }
    }

    #[test]
    fn symmetric_pairs_matches_opposing_channels_and_skips_solo() {
        assert_eq!(symmetric_pairs(&["Left", "Right"]), vec![(0, 1)]);
        assert_eq!(
            symmetric_pairs(&[
                "Front Left",
                "Front Right",
                "Center",
                "LFE",
                "Surround left",
                "Surround right",
                "Rear Left",
                "Rear Right",
                "Side-Left",
                "Side-Right",
                "Subwoofer",
            ]),
            vec![(0, 1), (4, 5), (6, 7), (8, 9)]
        );
        assert_eq!(symmetric_pairs(&["Speaker"]), Vec::<(usize, usize)>::new());
        assert_eq!(
            symmetric_pairs(&["Left", "Center", "Subwoofer"]),
            Vec::<(usize, usize)>::new()
        );
        assert_eq!(
            symmetric_pairs(&["Left", "Left", "Right"]),
            Vec::<(usize, usize)>::new()
        );
    }

    /// DSP-18: two equally weighted seats with identical midrange and a -12 dB bass
    /// difference on seat 0 must produce the same mid-band-normalized positions and power
    /// average (-2.745 dB at 100 Hz, 0.0 dB at 1 kHz), and a pure broadband offset must
    /// still align cleanly to zero spread.
    #[test]
    fn seat_average_matches_prepared_positions_for_bass_and_broadband_offsets() {
        let freqs = grid();
        let n = freqs.len();
        let bass_diff = ChannelMeasurements {
            name: "Left".into(),
            positions: vec![
                freqs
                    .iter()
                    .map(|&f| if f < 500.0 { -12.0 } else { 0.0 })
                    .collect(),
                vec![0.0; n],
            ],
            weights: vec![1.0, 1.0],
        };
        let r = &prepare(
            &freqs,
            std::slice::from_ref(&bass_diff),
            &Target::flat(),
            &Rules::room(),
        )[0];
        let at = |f: f64| freqs.partition_point(|&g| g < f).min(n - 1);
        for (f, want_power) in [
            (100.0, 10.0 * ((10f64.powf(-1.2) + 1.0) / 2.0).log10()),
            (1_000.0, 0.0),
        ] {
            let i = at(f);
            let p0 = r.target_db[i] + r.deviation_db[0][i];
            let p1 = r.target_db[i] + r.deviation_db[1][i];
            let pwr = 10.0 * ((10f64.powf(p0 / 10.0) + 10f64.powf(p1 / 10.0)) / 2.0).log10();
            assert!(
                (pwr - want_power).abs() < 1e-6,
                "at {f} Hz: prepared power {pwr:.4} dB vs expected {want_power:.4} dB (p0={p0:.4}, p1={p1:.4})"
            );
        }

        // Pure broadband offset between seats: mid-band normalization removes it completely.
        let broadband = ChannelMeasurements {
            name: "Left".into(),
            positions: vec![vec![0.0; n], vec![-6.0; n]],
            weights: vec![1.0, 1.0],
        };
        let rb = &prepare(&freqs, &[broadband], &Target::flat(), &Rules::room())[0];
        for i in 0..n {
            assert!(
                (rb.deviation_db[0][i] - rb.deviation_db[1][i]).abs() < 1e-9,
                "broadband offset left spread at {} Hz: {} vs {}",
                freqs[i],
                rb.deviation_db[0][i],
                rb.deviation_db[1][i]
            );
        }
    }

    #[test]
    fn high_end_ignores_narrow_dip_shorter_than_min_run_oct() {
        let freqs = grid();
        let mut avg: Vec<f64> = freqs
            .iter()
            .map(|&f| {
                if (4_500.0..=5_200.0).contains(&f) {
                    -25.0
                } else {
                    0.0
                }
            })
            .collect();
        assert_eq!(high_end_hz(&freqs, &avg, 0.0), freqs[freqs.len() - 1]);
        for (i, &f) in freqs.iter().enumerate() {
            if f >= 12_000.0 {
                avg[i] = -25.0;
            }
        }
        assert!(high_end_hz(&freqs, &avg, 0.0) < 12_500.0);
    }
}
