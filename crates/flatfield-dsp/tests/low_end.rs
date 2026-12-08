//! The playable low edge on a fake speaker with a known roll-off (a 12 dB/octave
//! high-pass at 150 Hz, level -30 dB): its 20 dB evidence point is the playable edge;
//! between that edge and the LF cutoff a lift is allowed only as far as it was measured
//! clean; the excursion guard stays anchored at the LF cutoff, and never takes back a lift
//! measured clean.

use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::correction::{ChannelMode, Constraints};
use flatfield_dsp::optimize::{Engine, Realized, ideal, never, realize_for};
use flatfield_dsp::push::Limits;
use flatfield_dsp::response::db;
use flatfield_dsp::target::{
    BoostLimits, ChannelMeasurements, ChannelRegion, EXCURSION_DB_PER_OCT, Rules, Target, grid,
    prepare, toward_limits,
};

const FS: f64 = 48_000.0;

fn curve(specs: &[FilterSpec], freqs: &[f64]) -> Vec<f64> {
    let c = Cascade::from_specs(specs, FS);
    freqs.iter().map(|&f| db(c.response(f))).collect()
}

/// The fake's response (dB): a Butterworth high-pass at 150 Hz and two gentle bumps.
fn speaker(freqs: &[f64]) -> Vec<f64> {
    let specs = [
        FilterSpec::Highpass {
            f0: 150.0,
            q: std::f64::consts::FRAC_1_SQRT_2,
        },
        FilterSpec::Peaking {
            f0: 900.0,
            q: 1.0,
            gain_db: 3.0,
        },
        FilterSpec::Peaking {
            f0: 3_000.0,
            q: 1.5,
            gain_db: -3.0,
        },
    ];
    curve(&specs, freqs).iter().map(|x| x - 30.0).collect()
}

fn chans(freqs: &[f64]) -> Vec<ChannelMeasurements> {
    let base = speaker(freqs);
    vec![ChannelMeasurements {
        name: "Left".into(),
        positions: vec![base.clone(), base.iter().map(|x| x - 1.0).collect()],
        weights: vec![1.0, 1.0],
    }]
}

/// The true 20 dB evidence point (see [`true_minus`]).
fn true_minus_20(freqs: &[f64]) -> f64 {
    true_minus(freqs, 20.0)
}

/// Scanning down from 500 Hz, where the response first falls `drop` dB under its
/// 500 Hz–2 kHz mean (log-interpolated between grid points).
fn true_minus(freqs: &[f64], drop: f64) -> f64 {
    let r = speaker(freqs);
    let mid: Vec<f64> = (0..freqs.len())
        .filter(|&i| (500.0..=2_000.0).contains(&freqs[i]))
        .map(|i| r[i])
        .collect();
    let mid = mid.iter().sum::<f64>() / mid.len() as f64;
    let mut i = freqs.partition_point(|&f| f < 500.0);
    while r[i - 1] - mid >= -drop {
        i -= 1;
    }
    let (a, b) = (r[i - 1] - mid + drop, r[i] - mid + drop);
    let t = a / (a - b);
    freqs[i - 1] * (freqs[i] / freqs[i - 1]).powf(t)
}

fn rules(reach_db: f64) -> Rules {
    let freqs = grid();
    // A boost measured clean over 50-250 Hz only (push rounds that played it).
    let clean: Vec<f64> = freqs
        .iter()
        .map(|&f| {
            if (50.0..=250.0).contains(&f) {
                reach_db
            } else {
                0.0
            }
        })
        .collect();
    with_limits(BoostLimits {
        cap_db: vec![12.0; freqs.len()],
        reach_db: clean.clone(),
        clean_db: clean,
    })
}

fn with_limits(limits: BoostLimits) -> Rules {
    Rules {
        boost_cap_db: 12.0,
        upper_limit_hz: Some(10_000.0),
        boost_db: Some(vec![limits]),
        ..Rules::nearfield()
    }
}

fn easyeffects() -> Constraints {
    Constraints {
        max_filters: 32,
        shelves: true,
        q_min: 0.1,
        q_max: 20.0,
        gain_min_db: -24.0,
        gain_max_db: 24.0,
        freq_min_hz: 10.0,
        freq_max_hz: 22_000.0,
        freq_decimals: Some(2),
        gain_decimals: Some(2),
        q_decimals: Some(3),
        sample_rate: FS,
        per_channel: true,
        delay: true,
    }
}

fn solve(reach_db: f64) -> (Vec<f64>, ChannelRegion, Realized, Vec<f64>) {
    let freqs = grid();
    let reg = prepare(&freqs, &chans(&freqs), &Target::flat(), &rules(reach_db)).remove(0);
    let id = ideal(&freqs, std::slice::from_ref(&reg));
    let r = realize_for(
        &freqs,
        std::slice::from_ref(&reg),
        &id,
        &easyeffects(),
        ChannelMode::PerChannel,
        Engine::EasyEffects,
        &never,
    )
    .unwrap();
    let got = corr(&r, &freqs);
    (freqs, reg, r, got)
}

/// The realized correction (dB) at `freqs`, without preamp and channel trim.
fn corr(r: &Realized, freqs: &[f64]) -> Vec<f64> {
    let off = r.correction.preamp_db + r.correction.channels[0].gain_db;
    r.correction
        .response_db(0, FS, freqs)
        .iter()
        .map(|x| x - off)
        .collect()
}

/// Unweighted RMS distance of the spots' mean from the curve over `lo`..10 kHz.
fn rmse(freqs: &[f64], reg: &ChannelRegion, got: &[f64], lo: f64) -> f64 {
    let d: Vec<f64> = (0..freqs.len())
        .filter(|&i| freqs[i] >= lo && freqs[i] <= 10_000.0)
        .map(|i| {
            let off: f64 = reg
                .deviation_db
                .iter()
                .zip(&reg.position_weights)
                .map(|(d, w)| w * d[i])
                .sum();
            off + got[i]
        })
        .collect();
    (d.iter().map(|v| v * v).sum::<f64>() / d.len() as f64).sqrt()
}

fn between(freqs: &[f64], reg: &ChannelRegion, f20: f64) -> Vec<usize> {
    (0..freqs.len())
        .filter(|&i| freqs[i] >= f20 && freqs[i] < reg.lf_cutoff_hz)
        .collect()
}

/// (a) The playable edge sits at the 20 dB evidence point, within one grid step; below
/// it nothing is in range (not chased, not reported).
#[test]
fn a_playable_edge_at_the_20_db_point() {
    let freqs = grid();
    let f20 = true_minus_20(&freqs);
    for reach in [0.0, 4.0] {
        let reg = prepare(&freqs, &chans(&freqs), &Target::flat(), &rules(reach)).remove(0);
        let first = (0..freqs.len()).find(|&i| reg.in_range[i]).unwrap();
        let step = 1.0 / 48.0;
        eprintln!(
            "reach {reach}: -20 dB at {f20:.1} Hz, range from {:.1} Hz, LF cutoff {:.1} Hz",
            freqs[first], reg.lf_cutoff_hz
        );
        assert!(
            (freqs[first] / f20).log2().abs() <= step + 1e-9,
            "range starts at {:.1} Hz, the -20 dB point is {f20:.1} Hz",
            freqs[first]
        );
        assert!(
            reg.lf_cutoff_hz > 1.5 * f20,
            "LF cutoff {:.1}",
            reg.lf_cutoff_hz
        );
    }
}

/// (b) A band between the edges with a boost measured clean to +4 dB is lifted, by no
/// more than 4 dB, and the realized RMSE over the playable range improves on the same
/// speaker with nothing measured clean there (today's correction there: no lift).
#[test]
fn b_measured_clean_lift_below_the_cutoff() {
    let (freqs, reg, _, got) = solve(4.0);
    let f20 = true_minus_20(&freqs);
    let idx = between(&freqs, &reg, f20);
    assert!(idx.len() > 10, "{} points between the edges", idx.len());
    let most = idx.iter().map(|&i| got[i]).fold(f64::MIN, f64::max);
    let limit = idx.iter().map(|&i| reg.max_db[i]).fold(f64::MIN, f64::max);
    let (freqs0, reg0, _, got0) = solve(0.0);
    let (now, was) = (
        rmse(&freqs, &reg, &got, f20),
        rmse(&freqs0, &reg0, &got0, f20),
    );
    eprintln!(
        "lift up to {most:.2} dB (limit {limit:.2}); RMSE from {f20:.0} Hz: {was:.3} dB \
         with nothing measured clean, {now:.3} dB with +4 dB measured clean"
    );
    assert!(
        limit <= 4.0 + 1e-9,
        "limit {limit:.2} dB over the +4 dB measured"
    );
    assert!(
        most <= 4.0 + 0.05,
        "lifted {most:.2} dB over the +4 dB measured"
    );
    assert!(
        most > 1.0,
        "lifted only {most:.2} dB where +4 dB was measured clean"
    );
    assert!(
        now < was - 0.05,
        "RMSE {now:.3} dB, {was:.3} dB without the lift"
    );
}

/// (c) The same band with nothing measured clean there: chased (cuts allowed) but never
/// lifted.
#[test]
fn c_no_clean_measurement_no_lift() {
    let (freqs, reg, _, got) = solve(0.0);
    let f20 = true_minus_20(&freqs);
    let idx = between(&freqs, &reg, f20);
    assert!(idx.len() > 10, "{} points between the edges", idx.len());
    for &i in &idx {
        assert!(
            reg.max_db[i] <= 0.0,
            "{:.0} Hz: limit {}",
            freqs[i],
            reg.max_db[i]
        );
        assert!(
            got[i] <= 0.05,
            "{:.0} Hz: lifted {:.2} dB",
            freqs[i],
            got[i]
        );
        assert!(reg.in_range[i], "{:.0} Hz out of range", freqs[i]);
    }
    let chased = idx.iter().filter(|&&i| reg.weight[i] > 0.0).count();
    assert!(
        chased * 2 > idx.len(),
        "only {chased} of {} points chased",
        idx.len()
    );
}

/// (d) Between two grid points the realized correction stays under the tighter of
/// their lift limits (8 points per grid step), over the whole range.
#[test]
fn d_limit_between_grid_points_never_exceeds_either() {
    let (freqs, reg, r, _) = solve(4.0);
    let (_, hi) = toward_limits(&freqs, &reg);
    let dense: Vec<f64> = (0..(freqs.len() - 1) * 8)
        .map(|k| freqs[k / 8] * (freqs[k / 8 + 1] / freqs[k / 8]).powf((k % 8) as f64 / 8.0))
        .collect();
    let got = corr(&r, &dense);
    for (k, &f) in dense.iter().enumerate() {
        let i = k / 8;
        let lim = hi[i].min(hi[i + 1]);
        assert!(
            got[k] <= lim + 0.05,
            "{f:.1} Hz: {:+.2} dB over the {lim:+.2} dB of its neighbours",
            got[k]
        );
    }
}

/// (e) The excursion guard stays anchored at the LF cutoff (the -6 dB point of the
/// response with the measured-clean boost counted: its -6 dB point with nothing measured
/// clean, its -10 dB point with +4 dB), within two grid steps, never at the playable edge.
/// Only a boost measured clean at a point goes over it there.
#[test]
fn e_excursion_guard_stays_at_the_cutoff() {
    let freqs = grid();
    for (reach, drop) in [(0.0, 6.0), (4.0, 10.0)] {
        let reg = prepare(&freqs, &chans(&freqs), &Target::flat(), &rules(reach)).remove(0);
        let at = true_minus(&freqs, drop);
        eprintln!(
            "reach {reach}: LF cutoff {:.1} Hz, -{drop} dB at {at:.1} Hz",
            reg.lf_cutoff_hz
        );
        assert!(
            (reg.lf_cutoff_hz / at).log2().abs() <= 2.0 / 48.0,
            "LF cutoff {:.1} Hz, the -{drop} dB point {at:.1} Hz",
            reg.lf_cutoff_hz
        );
        for i in 0..freqs.len() {
            if freqs[i] >= reg.lf_cutoff_hz {
                let guard = EXCURSION_DB_PER_OCT * (freqs[i] / reg.lf_cutoff_hz).log2();
                let clean = if (50.0..=250.0).contains(&freqs[i]) {
                    reach
                } else {
                    0.0
                };
                assert!(
                    reg.max_db[i] <= guard.max(clean) + 1e-9,
                    "{:.0} Hz",
                    freqs[i]
                );
            }
        }
    }
}

/// Measured limits with `clean_db` measured clean in the bands from 50 to 250 Hz.
fn measured(clean_db: f64) -> Limits {
    let mut l = Limits::new();
    for b in &mut l.bands {
        if (50.0..=250.0).contains(&b.hz) {
            b.clean_db = clean_db;
        }
    }
    l
}

/// (f) No lift gap at the LF cutoff: with +4 dB measured clean either side of it, every
/// point there allows that lift (the guard, which starts at 0 dB at the cutoff, does not
/// take it back) and the limit has no step across the cutoff.
#[test]
fn f_no_lift_gap_at_the_cutoff() {
    let freqs = grid();
    let rules = with_limits(measured(4.0).grid(&freqs, false));
    let reg = prepare(&freqs, &chans(&freqs), &Target::flat(), &rules).remove(0);
    let cut = reg.lf_cutoff_hz;
    // From a quarter octave over the playable edge (the limit ramps up from it) to the
    // top of what was measured clean.
    let from = reg.playable_low_hz * 2f64.powf(0.25);
    assert!(
        from < cut / 1.2 && cut * 1.2 < 250.0,
        "edges {from:.0}, {cut:.0}"
    );
    let idx: Vec<usize> = (0..freqs.len())
        .filter(|&i| freqs[i] >= from && freqs[i] <= 250.0)
        .collect();
    let least = idx.iter().map(|&i| reg.max_db[i]).fold(f64::MAX, f64::min);
    eprintln!("LF cutoff {cut:.1} Hz: least limit {least:.2} dB from {from:.0} to 250 Hz");
    for &i in &idx {
        assert!(
            reg.max_db[i] >= 3.9,
            "{:.1} Hz (cutoff {cut:.1}): limit {:.2} dB under the +4 dB measured clean",
            freqs[i],
            reg.max_db[i]
        );
    }
    for w in idx.windows(2) {
        let step = reg.max_db[w[1]] - reg.max_db[w[0]];
        // No steeper anywhere than the guard itself.
        let slope = EXCURSION_DB_PER_OCT * (freqs[w[1]] / freqs[w[0]]).log2();
        assert!(
            step.abs() <= slope + 1e-9,
            "{:.1} Hz: limit steps {step:+.2} dB",
            freqs[w[1]]
        );
    }
}

/// (g) A try not yet measured is not evidence: while the loop pushes, nothing measured
/// clean allows no lift under the cutoff and no more than the guard above it.
#[test]
fn g_a_try_does_not_pass_the_guard() {
    let freqs = grid();
    let rules = with_limits(Limits::new().grid(&freqs, true));
    let reg = prepare(&freqs, &chans(&freqs), &Target::flat(), &rules).remove(0);
    for (i, &f) in freqs.iter().enumerate() {
        let guard = EXCURSION_DB_PER_OCT * (f / reg.lf_cutoff_hz).log2().max(0.0);
        assert!(
            reg.max_db[i] <= guard + 1e-9,
            "{f:.1} Hz (cutoff {:.1}): limit {:.2} dB, guard {guard:.2}",
            reg.lf_cutoff_hz,
            reg.max_db[i]
        );
    }
}
