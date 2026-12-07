//! Realized RMSE over the playable range (the 20 dB evidence point to the top of what
//! the speaker plays) on every synthetic fake, for before/after comparisons. The range
//! is computed here from the region's data alone, so the same report runs on any
//! version of [`crate::target::prepare`].

use super::*;
use crate::target::{OUT_OF_BOUNDS_DB, low_end_hz};

/// The 20 dB evidence point of `reg`, from its level-normalized spots.
fn minus_20(freqs: &[f64], reg: &ChannelRegion) -> f64 {
    let power: Vec<f64> = (0..freqs.len())
        .map(|i| {
            reg.deviation_db
                .iter()
                .zip(&reg.position_weights)
                .map(|(d, w)| w * 10f64.powf((d[i] + reg.target_db[i]) / 10.0))
                .sum()
        })
        .collect();
    let third: Vec<f64> = crate::smoothing::fractional_octave(freqs, &power, 3.0)
        .iter()
        .map(|p| 10.0 * p.log10())
        .collect();
    low_end_hz(freqs, &third, reg.anchor_db, OUT_OF_BOUNDS_DB)
}

/// RMSE of 1/6-octave band means of the spots' mean distance from the curve, over
/// `lo`..`hi`: measured, realized, ideal.
fn rmse(
    freqs: &[f64],
    reg: &ChannelRegion,
    got: &[f64],
    ideal: &[f64],
    lo: f64,
    hi: f64,
) -> [f64; 3] {
    let half = 2f64.powf(1.0 / 12.0);
    let mut sum = [0.0; 3];
    let mut n = 0usize;
    for k in -48..=30 {
        let hz = 1000.0 * 2f64.powf(f64::from(k) / 6.0);
        if hz / half <= lo || hz * half > hi {
            continue;
        }
        let idx: Vec<usize> = (0..freqs.len())
            .filter(|&i| !reg.quiet[i] && freqs[i] >= hz / half && freqs[i] < hz * half)
            .collect();
        if idx.is_empty() {
            continue;
        }
        let mean =
            |f: &dyn Fn(usize) -> f64| idx.iter().map(|&i| f(i)).sum::<f64>() / idx.len() as f64;
        let off = |i: usize| -> f64 {
            reg.deviation_db
                .iter()
                .zip(&reg.position_weights)
                .map(|(d, w)| w * d[i])
                .sum()
        };
        let v = [
            mean(&off),
            mean(&|i| off(i) + got[i]),
            mean(&|i| off(i) + ideal[i]),
        ];
        for (s, x) in sum.iter_mut().zip(v) {
            *s += x * x;
        }
        n += 1;
    }
    sum.map(|s| (s / n.max(1) as f64).sqrt())
}

#[test]
#[ignore = "report: cargo test -p flatfield-dsp low_end_report -- --ignored --nocapture"]
fn low_end_report() {
    let freqs = grid();
    let c = easyeffects();
    let mut cases: Vec<(String, Vec<ChannelMeasurements>, Rules, Target)> = fake_speakers()
        .into_iter()
        .map(|(n, ch, r)| (n.to_string(), ch, r, Target::flat()))
        .collect();
    cases.push((
        "laptop".into(),
        laptop_chans(),
        Rules::nearfield(),
        Target::nearfield(),
    ));
    let hp = FilterSpec::Highpass { f0: 150.0, q: 0.7 };
    let base = curve(&[hp, pk(400.0, 4.0, 3.0)], &freqs);
    cases.push((
        "high-pass 150 Hz".into(),
        one_channel(positions(&freqs, &base, 4)),
        plain_rules(),
        Target::flat(),
    ));
    for (name, chans, rules, target) in cases {
        let regs = prepare(&freqs, &chans, &target, &rules);
        let id = ideal(&freqs, &regs);
        let r = realize_for(
            &freqs,
            &regs,
            &id,
            &c,
            ChannelMode::PerChannel,
            Engine::EasyEffects,
            &never,
        )
        .unwrap();
        for (ci, reg) in regs.iter().enumerate() {
            let got = session_analysis::corr_curve(&r, ci, c.sample_rate, &freqs);
            let lo = minus_20(&freqs, reg);
            let [was, now, best] = rmse(&freqs, reg, &got, &id.curves_db[ci], lo, reg.hf_cutoff_hz);
            eprintln!(
                "REPORT {name} / {}: playable {lo:.0}-{:.0} Hz (LF cutoff {:.0} Hz): \
                 measured {was:.3} dB, realized {now:.3} dB, ideal {best:.3} dB",
                reg.name, reg.hf_cutoff_hz, reg.lf_cutoff_hz
            );
        }
    }
}
