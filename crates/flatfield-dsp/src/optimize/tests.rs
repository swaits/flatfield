use super::*;
use crate::biquad::{Cascade, FilterSpec};
use crate::response::db;
use crate::target::{ChannelMeasurements, Rules, Target, grid, prepare};

/// dB response of a cascade on `freqs` at 192 kHz (stands in for an acoustic response).
fn curve(specs: &[FilterSpec], freqs: &[f64]) -> Vec<f64> {
    let c = Cascade::from_specs(specs, IDEAL_FS);
    freqs.iter().map(|&f| db(c.response(f))).collect()
}

fn pk(f0: f64, gain_db: f64, q: f64) -> FilterSpec {
    FilterSpec::Peaking { f0, q, gain_db }
}

fn add(a: &[f64], b: &[f64]) -> Vec<f64> {
    a.iter().zip(b).map(|(x, y)| x + y).collect()
}

fn at(freqs: &[f64], v: &[f64], f: f64) -> f64 {
    v[freqs.partition_point(|&g| g < f)]
}

fn max_in(freqs: &[f64], v: &[f64], lo: f64, hi: f64) -> f64 {
    freqs
        .iter()
        .zip(v)
        .filter(|(f, _)| **f >= lo && **f <= hi)
        .map(|(_, x)| *x)
        .fold(f64::NEG_INFINITY, f64::max)
}

fn mid_mean(freqs: &[f64], v: &[f64]) -> f64 {
    let s: Vec<f64> = freqs
        .iter()
        .zip(v)
        .filter(|(f, _)| **f >= 500.0 && **f <= 2_000.0)
        .map(|(_, x)| *x)
        .collect();
    s.iter().sum::<f64>() / s.len() as f64
}

fn one_channel(positions: Vec<Vec<f64>>) -> Vec<ChannelMeasurements> {
    let n = positions.len();
    vec![ChannelMeasurements {
        name: "Left".into(),
        positions,
        weights: vec![1.0; n],
    }]
}

/// Symmetric per-position ripple (zero mean across each pair of positions).
fn ripple(freqs: &[f64], p: usize) -> Vec<f64> {
    let s = if p.is_multiple_of(2) { 0.4 } else { -0.4 };
    freqs
        .iter()
        .map(|f| s * (2.0 * std::f64::consts::PI * 3.0 * f.log2() + p as f64).sin())
        .collect()
}

/// The same `base` at `n` positions with symmetric ripple.
fn positions(freqs: &[f64], base: &[f64], n: usize) -> Vec<Vec<f64>> {
    (0..n)
        .map(|p| {
            let r = ripple(freqs, p - p % 2);
            let s = if p % 2 == 0 { 1.0 } else { -1.0 };
            base.iter().zip(&r).map(|(b, r)| b + s * r).collect()
        })
        .collect()
}

fn ideal_curve_of(rules: &Rules, positions: Vec<Vec<f64>>) -> (Vec<f64>, Vec<f64>) {
    let freqs = grid();
    let regions = prepare(&freqs, &one_channel(positions), &Target::flat(), rules);
    let id = ideal(&freqs, &regions);
    (freqs, id.curves_db[0].clone())
}

fn plain_rules() -> Rules {
    Rules {
        null_weighting: false,
        upper_limit_hz: None,
        ..Rules::nearfield()
    }
}

fn constraints(max_filters: usize) -> Constraints {
    Constraints {
        max_filters,
        shelves: false,
        q_min: 0.3,
        q_max: 10.0,
        gain_min_db: -15.0,
        gain_max_db: 6.0,
        freq_min_hz: 20.0,
        freq_max_hz: 20_000.0,
        freq_decimals: None,
        gain_decimals: None,
        q_decimals: None,
        sample_rate: 48_000.0,
        per_channel: true,
        delay: true,
    }
}

/// A random system that `n` in-range peaking filters flatten exactly, with a mid-band
/// mean of zero (so the anchored flat target sits at 0 dB): returns the filters.
fn known_system(seed: u64, n: usize) -> Vec<FilterSpec> {
    let freqs = grid();
    let mut rng = Rng::new(1_000 + seed);
    loop {
        // Log-spaced centres with jitter, kept apart; the last one sits at 1 kHz and is
        // solved for to null the mid-band mean.
        let mut specs: Vec<FilterSpec> = (0..n - 1)
            .map(|k| {
                let u = (k as f64 + 0.2 + 0.6 * rng.unit()) / (n - 1) as f64;
                let f0 = 40.0 * (12_000f64 / 40.0).powf(u);
                let gain = -9.0 + 14.0 * rng.unit();
                pk(f0, gain, 0.7 + 3.3 * rng.unit())
            })
            .filter(|s| (s.f0_q().0 / 1_000.0).log2().abs() > 0.7)
            .collect();
        if specs.len() != n - 1 {
            continue;
        }
        let rest = curve(&specs, &freqs);
        let mean_with =
            |g: f64| mid_mean(&freqs, &add(&rest, &curve(&[pk(1_000.0, g, 1.0)], &freqs)));
        let (mut lo, mut hi) = (-12.0, 6.0);
        if mean_with(lo) > 0.0 || mean_with(hi) < 0.0 {
            continue;
        }
        for _ in 0..80 {
            let m = 0.5 * (lo + hi);
            if mean_with(m) > 0.0 { hi = m } else { lo = m }
        }
        let g = 0.5 * (lo + hi);
        if g.abs() < 1.0 || g > 5.0 {
            continue;
        }
        specs.push(pk(1_000.0, g, 1.0));
        let c = curve(&specs, &freqs);
        if max(&c) <= 5.5 && min(&c) >= -14.0 {
            return specs;
        }
    }
}

/// §8.5: N in-range peaking filters exactly flatten the system; the realization with N
/// filters (and the ideal) recover the known optimum within 0.05 dB RMS on every seed.
#[test]
fn recovers_known_optimum_every_seed() {
    let freqs = grid();
    let n = 6;
    let (mut worst, mut worst_ideal) = (0.0f64, 0.0f64);
    for seed in 0..10 {
        let truth = known_system(seed, n);
        let optimum = curve(&truth, &freqs);
        let base: Vec<f64> = optimum.iter().map(|x| -x).collect();
        let regions = prepare(
            &freqs,
            &one_channel(positions(&freqs, &base, 4)),
            &Target::flat(),
            &plain_rules(),
        );
        assert!(regions[0].anchor_db.abs() < 1e-9);
        let id = ideal(&freqs, &regions);
        // Same sample rate as the system, so the optimum is exactly reachable.
        let c = Constraints {
            sample_rate: IDEAL_FS,
            ..constraints(n)
        };
        let r = realize(&freqs, &regions, &id, &c, ChannelMode::PerChannel);
        let got = r.correction.response_db(0, IDEAL_FS, &freqs);
        let off = r.correction.preamp_db + r.correction.channels[0].gain_db;
        let rms = |c: &[f64], o: f64| {
            (c.iter()
                .zip(&optimum)
                .map(|(a, b)| (a - o - b).powi(2))
                .sum::<f64>()
                / freqs.len() as f64)
                .sqrt()
        };
        let (real, ideal_rms) = (rms(&got, off), rms(&id.curves_db[0], 0.0));
        eprintln!("seed {seed}: realized {real:.4} dB, ideal {ideal_rms:.4} dB from optimum");
        worst = worst.max(real);
        worst_ideal = worst_ideal.max(ideal_rms);
        assert!(r.correction.channels[0].filters.len() <= n);
    }
    assert!(
        worst < 0.05,
        "realized: worst seed {worst} dB from the optimum"
    );
    assert!(
        worst_ideal < 0.05,
        "ideal: worst seed {worst_ideal} dB from the optimum"
    );
}

/// A dip that moves between positions: the joint solve (which sees the spread across
/// positions) leaves it alone; the same solver fed one pre-averaged curve boosts it.
#[test]
fn joint_leaves_moving_dip_alone_where_pre_averaged_boosts() {
    let freqs = grid();
    let flat = vec![0.0; freqs.len()];
    let dips = [250.0, 300.0, 360.0, 430.0];
    let pos: Vec<Vec<f64>> = dips
        .iter()
        .map(|&f| curve(&[pk(f, -12.0, 4.0)], &freqs))
        .collect();
    let avg: Vec<f64> = (0..freqs.len())
        .map(|i| 10.0 * (pos.iter().map(|p| 10f64.powf(p[i] / 10.0)).sum::<f64>() / 4.0).log10())
        .collect();
    let rules = Rules {
        upper_limit_hz: None,
        ..Rules::nearfield()
    };
    let (_, joint) = ideal_curve_of(&rules, pos);
    let (_, naive) = ideal_curve_of(&rules, vec![avg, flat]);
    let (j, a) = (
        max_in(&freqs, &joint, 230.0, 470.0),
        max_in(&freqs, &naive, 230.0, 470.0),
    );
    eprintln!("boost in the moving dip: joint {j:.2} dB, pre-averaged {a:.2} dB");
    assert!(j < 1.0, "joint boosted the moving dip by {j} dB");
    assert!(
        a > 1.0,
        "pre-averaged fit did not boost ({a} dB): test lost its contrast"
    );
}

/// §7.2: never boost below the natural LF −6 dB point; the target follows the roll-off.
#[test]
fn no_boost_below_lf_cutoff() {
    let hp = FilterSpec::Highpass { f0: 150.0, q: 0.7 };
    let freqs = grid();
    let base = curve(&[hp, pk(400.0, 4.0, 3.0)], &freqs);
    let (freqs, c) = ideal_curve_of(&plain_rules(), positions(&freqs, &base, 4));
    let regions = prepare(
        &freqs,
        &one_channel(positions(&freqs, &base, 4)),
        &Target::flat(),
        &plain_rules(),
    );
    let f6 = regions[0].lf_cutoff_hz;
    assert!((100.0..170.0).contains(&f6), "LF cutoff {f6}");
    let boost = max_in(&freqs, &c, 20.0, f6 * 0.99);
    assert!(boost < 0.05, "boost {boost} dB below the {f6} Hz cutoff");
    // Above the cutoff the roll-off is still boosted, up to the cap.
    assert!(max_in(&freqs, &c, f6, 200.0) > 3.0);
}

/// §7.2: the combined correction never boosts more than the cap.
#[test]
fn boost_is_capped() {
    let freqs = grid();
    let base = curve(&[pk(4_000.0, -10.0, 1.5)], &freqs);
    let rules = Rules {
        boost_cap_db: 4.0,
        ..plain_rules()
    };
    let (_, c) = ideal_curve_of(&rules, positions(&freqs, &base, 2));
    let m = max(&c);
    assert!(m <= 4.05 && m > 3.5, "max boost {m}");
}

/// §7.2: cuts stop at the cut floor.
#[test]
fn cuts_stop_at_floor() {
    let freqs = grid();
    let base = curve(&[pk(3_000.0, 22.0, 2.0)], &freqs);
    let (_, c) = ideal_curve_of(&plain_rules(), positions(&freqs, &base, 2));
    let m = min(&c);
    assert!((-15.05..-14.0).contains(&m), "deepest cut {m}");
}

/// §7.2: a narrow dip, the same at every position, is not filled.
#[test]
fn narrow_dip_not_filled() {
    let freqs = grid();
    let base = curve(&[pk(2_500.0, -12.0, 10.0)], &freqs);
    let rules = Rules {
        upper_limit_hz: None,
        ..Rules::nearfield()
    };
    let (freqs, c) = ideal_curve_of(&rules, positions(&freqs, &base, 2));
    // Where the dip is more than 6 dB deep (2.39–2.63 kHz) nothing is filled.
    let b = max_in(&freqs, &c, 2_390.0, 2_630.0);
    assert!(b < 0.5, "filled the narrow dip by {b} dB");
}

/// §7.2: above the upper limit only broad tonal balance is corrected, or nothing.
#[test]
fn upper_limit_corrects_only_broadly_or_not_at_all() {
    let freqs = grid();
    let base = curve(&[pk(12_000.0, 8.0, 8.0)], &freqs);
    let broad = Rules {
        upper_limit_hz: Some(6_000.0),
        ..plain_rules()
    };
    let (freqs, c) = ideal_curve_of(&broad, positions(&freqs, &base, 2));
    let at12 = at(&freqs, &c, 12_000.0);
    assert!(at12 > -4.0, "narrow cut {at12} dB above the limit");
    assert!((at12 - at(&freqs, &c, 9_500.0)).abs() < 1.5, "not broad");
    let none = Rules {
        broad_above_limit: false,
        ..broad
    };
    let (freqs, c) = ideal_curve_of(&none, positions(&freqs, &base, 2));
    let worst = max_in(
        &freqs,
        &c.iter().map(|x| x.abs()).collect::<Vec<_>>(),
        9_000.0,
        20_000.0,
    );
    assert!(worst < 0.1, "corrected {worst} dB above the limit");
}

/// §7.2 distortion guard: no boost where the mask says so.
#[test]
fn distortion_mask_blocks_boost() {
    let freqs = grid();
    let base = curve(&[pk(3_000.0, -5.0, 2.0)], &freqs);
    let rules = Rules {
        no_boost: Some(
            freqs
                .iter()
                .map(|&f| (2_400.0..3_800.0).contains(&f))
                .collect(),
        ),
        ..plain_rules()
    };
    let (freqs, c) = ideal_curve_of(&rules, positions(&freqs, &base, 2));
    let b = max_in(&freqs, &c, 2_400.0, 3_790.0);
    assert!(b < 0.05, "boost {b} dB inside the no-boost mask");
}

/// Laptop-like stereo pair: 8 positions per channel, laptop roll-off, a few resonances,
/// channel differences below 500 Hz, and a dip that moves with position.
fn laptop() -> (Vec<f64>, Vec<ChannelRegion>) {
    let freqs = grid();
    let mut rng = Rng::new(7);
    let chans: Vec<ChannelMeasurements> = (0..2)
        .map(|ch| {
            let common = [
                FilterSpec::Highpass { f0: 180.0, q: 0.8 },
                pk(900.0, 5.0, 3.0),
                pk(2_500.0, -4.0, 2.0),
                pk(5_000.0, 6.0, 4.0),
                FilterSpec::HighShelf {
                    f0: 8_000.0,
                    q: 0.7,
                    gain_db: -3.0,
                },
            ];
            let own = if ch == 0 {
                pk(250.0, 4.0, 5.0)
            } else {
                pk(320.0, 5.0, 4.0)
            };
            let base = add(&curve(&common, &freqs), &curve(&[own], &freqs));
            let positions = (0..8)
                .map(|_| {
                    let f = 3_000.0 * 2f64.powf(rng.unit());
                    let tilt = rng.unit() - 0.5;
                    let level = 2.0 * rng.unit();
                    let d = curve(&[pk(f, -8.0, 6.0)], &freqs);
                    base.iter()
                        .zip(&d)
                        .zip(&freqs)
                        .map(|((b, d), f)| b + d + tilt * (f / 1_000.0).log2() + level - 30.0)
                        .collect()
                })
                .collect();
            ChannelMeasurements {
                name: ["Left", "Right"][ch].into(),
                positions,
                weights: vec![1.0; 8],
            }
        })
        .collect();
    let regions = prepare(&freqs, &chans, &Target::nearfield(), &Rules::nearfield());
    (freqs, regions)
}

fn typical() -> Constraints {
    Constraints {
        max_filters: 10,
        shelves: true,
        q_min: 0.5,
        q_max: 10.0,
        gain_min_db: -15.0,
        gain_max_db: 6.0,
        freq_min_hz: 20.0,
        freq_max_hz: 20_000.0,
        freq_decimals: Some(0),
        gain_decimals: Some(1),
        q_decimals: Some(2),
        sample_rate: 44_100.0,
        per_channel: true,
        delay: true,
    }
}

/// The reported error is the error of the emitted (quantized) filters.
#[test]
fn quantized_report_matches_emitted_filters() {
    let (freqs, regions) = laptop();
    let id = ideal(&freqs, &regions);
    let c = typical();
    let r = realize(&freqs, &regions, &id, &c, ChannelMode::PerChannel);
    for (ch, rep) in r.channels.iter().enumerate() {
        for s in r.correction.filters_for(ch) {
            assert_eq!(c.quantize(s), s, "emitted filter not quantized");
        }
        let resp = r.correction.response_db(ch, c.sample_rate, &freqs);
        let off = r.correction.preamp_db + r.correction.channels[ch].gain_db;
        let reg = &regions[ch];
        let (mut num, mut den) = (0.0, 0.0);
        for i in 0..freqs.len() {
            if reg.in_range[i] {
                for (d, v) in reg.deviation_db.iter().zip(&reg.position_weights) {
                    num += reg.weight[i] * v * (d[i] + resp[i] - off).powi(2);
                }
                den += reg.weight[i];
            }
        }
        let recomputed = (num / den).sqrt();
        eprintln!(
            "{}: {:.3} dB vs target, {:.3} dB vs ideal",
            rep.name, rep.error_vs_target_db, rep.error_vs_ideal_db
        );
        assert!((recomputed - rep.error_vs_target_db).abs() < 1e-9);
        // A 10-filter output gets close to the 20-filter ideal and far below no correction.
        let uncorrected = reg.rms_error_db(&vec![0.0; freqs.len()]);
        let best = reg.rms_error_db(&id.curves_db[ch]);
        assert!(
            rep.error_vs_target_db < best + 0.3 && rep.error_vs_target_db < 0.6 * uncorrected,
            "{} dB; ideal {best} dB, uncorrected {uncorrected} dB",
            rep.error_vs_target_db
        );
    }
}

/// §7.2: preamp = −(largest positive gain of the combined correction) − 0.5 dB; trims
/// match down to the quietest channel; delay is 0.
#[test]
fn preamp_trims_and_delay() {
    let (freqs, regions) = laptop();
    let id = ideal(&freqs, &regions);
    let c = typical();
    let r = realize(&freqs, &regions, &id, &c, ChannelMode::PerChannel);
    let dense = log_grid(20.0, 20_000.0, 400);
    let peak = (0..2)
        .flat_map(|ch| r.correction.response_db(ch, c.sample_rate, &dense))
        .fold(f64::NEG_INFINITY, f64::max);
    assert!(peak <= -PREAMP_MARGIN_DB + 1e-6, "peak {peak}");
    assert!(
        peak > -PREAMP_MARGIN_DB - 0.05,
        "preamp too deep: peak {peak}"
    );
    let quiet = regions[0].anchor_db.min(regions[1].anchor_db);
    for (ch, reg) in regions.iter().enumerate() {
        let g = r.correction.channels[ch].gain_db;
        assert!((g - (quiet - reg.anchor_db)).abs() < 1e-12 && g <= 0.0);
        assert_eq!(r.correction.channels[ch].delay_ms, 0.0);
    }
    assert!(regions[0].anchor_db != regions[1].anchor_db);
}

/// §7.5.1: each mode puts filters where it should and reports per-channel error; global
/// costs accuracy relative to per-channel.
#[test]
fn channel_modes() {
    let (freqs, regions) = laptop();
    let id = ideal(&freqs, &regions);
    let c = typical();
    let run = |m| realize(&freqs, &regions, &id, &c, m);
    let per = run(ChannelMode::PerChannel);
    let glob = run(ChannelMode::Global);
    let link = run(ChannelMode::LinkedHf { link_hz: LINK_HZ });
    let resid = run(ChannelMode::GlobalResidual);
    for (name, r) in [
        ("per", &per),
        ("global", &glob),
        ("linked", &link),
        ("residual", &resid),
    ] {
        let errs: Vec<String> = r
            .channels
            .iter()
            .map(|c| {
                format!(
                    "{} {:.2}/{:.2}",
                    c.name, c.error_vs_target_db, c.error_vs_ideal_db
                )
            })
            .collect();
        eprintln!("{name}: {} (vs target / vs ideal, dB)", errs.join(", "));
        for ch in 0..2 {
            assert!(r.correction.filters_for(ch).len() <= c.max_filters);
        }
    }
    assert!(per.correction.shared.is_empty());
    assert!(
        glob.correction
            .channels
            .iter()
            .all(|c| c.filters.is_empty())
    );
    assert!(
        link.correction.shared.iter().all(|s| s.f0_q().0 >= LINK_HZ)
            && link
                .correction
                .channels
                .iter()
                .flat_map(|c| &c.filters)
                .all(|s| s.f0_q().0 <= LINK_HZ)
    );
    assert!(
        resid
            .correction
            .channels
            .iter()
            .flat_map(|c| &c.filters)
            .all(|s| s.gain_db().abs() <= RESIDUAL_GAIN_DB)
    );
    let sum = |r: &Realized| r.channels.iter().map(|c| c.error_vs_target_db).sum::<f64>();
    assert!(sum(&glob) > sum(&per), "global should cost accuracy here");
}

#[test]
fn deterministic() {
    let (freqs, regions) = laptop();
    let a = ideal(&freqs, &regions);
    let b = ideal(&freqs, &regions);
    assert_eq!(a, b);
    let c = typical();
    let m = ChannelMode::LinkedHf { link_hz: LINK_HZ };
    assert_eq!(
        realize(&freqs, &regions, &a, &c, m),
        realize(&freqs, &regions, &a, &c, m)
    );
}

/// Laptop-size speed: ideal + all four modes, run alone with
/// `cargo test --release -p flatfield-dsp laptop_speed -- --ignored --nocapture`.
/// Wall clock depends heavily on machine load, so this is not the gate: the gungraun
/// instruction counts in `docs/performance.md` are. Measured 2026-12-02 on the 8-core
/// development laptop: 3.3–4.7 s at load average 11–12, 1.8–10.5 s at load average 16–27.
/// The bound only catches a gross regression.
#[test]
#[ignore = "timing; run in release"]
fn laptop_speed() {
    let (freqs, regions) = laptop();
    let t = std::time::Instant::now();
    let id = ideal(&freqs, &regions);
    let t_ideal = t.elapsed();
    let c = typical();
    for m in [
        ChannelMode::PerChannel,
        ChannelMode::Global,
        ChannelMode::LinkedHf { link_hz: LINK_HZ },
        ChannelMode::GlobalResidual,
    ] {
        let _ = realize(&freqs, &regions, &id, &c, m);
    }
    let total = t.elapsed();
    eprintln!("ideal {t_ideal:?}, ideal + four modes {total:?}");
    assert!(total.as_secs_f64() < 20.0, "{total:?}");
}

/// §7.5.1: in Linked-HF the emitted correction is identical for both channels above the
/// link frequency (trims removed), including the tails of the per-channel filters.
#[test]
fn linked_hf_identical_above_link() {
    let (freqs, regions) = laptop();
    let id = ideal(&freqs, &regions);
    let c = typical();
    let r = realize(
        &freqs,
        &regions,
        &id,
        &c,
        ChannelMode::LinkedHf { link_hz: LINK_HZ },
    );
    let dense: Vec<f64> = log_grid(20.0, 20_000.0, 192)
        .into_iter()
        .filter(|&f| f > LINK_HZ)
        .collect();
    let without_trim = |ch: usize| -> Vec<f64> {
        let g = r.correction.channels[ch].gain_db;
        r.correction
            .response_db(ch, c.sample_rate, &dense)
            .iter()
            .map(|x| x - g)
            .collect()
    };
    let (l, rr) = (without_trim(0), without_trim(1));
    let worst = l
        .iter()
        .zip(&rr)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0, f64::max);
    eprintln!("worst |L − R| above {LINK_HZ} Hz: {worst:.4} dB");
    assert!(worst < 0.05, "L and R differ by {worst} dB above the link");
}

/// The exact peak of a correction over DC..Nyquist (both ends included), dB, preamp
/// removed.
fn true_peak(corr: &Correction, fs: f64) -> f64 {
    let mut probe = vec![0.0, 0.5 * fs];
    probe.extend(log_grid(1e-3, 0.4999 * fs, 384));
    let flat = Correction {
        preamp_db: 0.0,
        ..corr.clone()
    };
    (0..corr.channels.len())
        .flat_map(|ch| flat.response_db(ch, fs, &probe))
        .fold(f64::NEG_INFINITY, f64::max)
}

/// §7.2 clip safety: the preamp covers a shelf's whole gain, below the lowest probed
/// frequency (low shelf at DC) and near Nyquist (high shelf).
#[test]
fn preamp_covers_shelf_asymptotes() {
    let fs = 48_000.0;
    for spec in [
        FilterSpec::LowShelf {
            f0: 20.0,
            q: 0.7,
            gain_db: 6.0,
        },
        FilterSpec::HighShelf {
            f0: 20_000.0,
            q: 0.7,
            gain_db: 6.0,
        },
    ] {
        let corr = Correction {
            mode: ChannelMode::PerChannel,
            preamp_db: 0.0,
            shared: vec![],
            channels: vec![ChannelCorrection {
                name: "Left".into(),
                gain_db: 0.0,
                delay_ms: 0.0,
                filters: vec![spec],
            }],
        };
        let peak = true_peak(&corr, fs);
        let p = preamp_db(&corr, fs, 20.0);
        eprintln!("{spec:?}: true peak {peak:.3} dB, preamp {p:.3} dB");
        assert!(peak > 5.9, "test lost its point: peak {peak}");
        assert!(
            p <= -peak - PREAMP_MARGIN_DB + 1e-9,
            "preamp {p}, peak {peak}"
        );
        assert!(p > -peak - PREAMP_MARGIN_DB - 0.01, "preamp {p} too deep");
    }
}

/// §7.2 on what is emitted: in every channel mode the quantized correction (preamp and
/// trims removed) stays inside the boost cap, each frequency's limits and the cut floor
/// everywhere, not only on the 48 points/octave grid it is solved on. Between two grid
/// points the tighter of their limits holds (so "no boost below the LF cutoff" means no
/// boost at any frequency below it). Checked on a 384 points/octave grid.
#[test]
fn emitted_correction_respects_limits_all_modes() {
    let (freqs, regions) = laptop();
    let id = ideal(&freqs, &regions);
    let c = typical();
    let rules = Rules::nearfield();
    let dense = log_grid(20.0, 20_000.0, 384);
    let mut worst = (0.0f64, 0.0f64);
    let (mut at_hi, mut at_lo) = (String::new(), String::new());
    for m in [
        ChannelMode::PerChannel,
        ChannelMode::Global,
        ChannelMode::LinkedHf { link_hz: LINK_HZ },
        ChannelMode::GlobalResidual,
    ] {
        let r = realize(&freqs, &regions, &id, &c, m);
        for (ch, reg) in regions.iter().enumerate() {
            let off = r.correction.preamp_db + r.correction.channels[ch].gain_db;
            let resp = r.correction.response_db(ch, c.sample_rate, &dense);
            for (&f, &x) in dense.iter().zip(&resp) {
                let x = x - off;
                // The grid points around `f` (on a grid point, the point alone).
                let j = freqs.partition_point(|&g| g < f);
                let near: Vec<usize> = if freqs.get(j) == Some(&f) {
                    vec![j]
                } else {
                    vec![j - 1, j]
                };
                let hi = near
                    .iter()
                    .map(|&i| reg.max_db[i])
                    .fold(rules.boost_cap_db, f64::min);
                let lo = near
                    .iter()
                    .map(|&i| reg.min_db[i])
                    .fold(rules.cut_floor_db, f64::max);
                if x - hi > worst.0 {
                    worst.0 = x - hi;
                    at_hi = format!("{m:?} {} at {f:.1} Hz", reg.name);
                }
                if lo - x > worst.1 {
                    worst.1 = lo - x;
                    at_lo = format!("{m:?} {} at {f:.1} Hz", reg.name);
                }
            }
        }
    }
    eprintln!(
        "worst excess over the boost limit {:.4} dB ({at_hi}), under the cut limit {:.4} dB ({at_lo})",
        worst.0, worst.1
    );
    assert!(worst.0 <= 0.05 && worst.1 <= 0.05, "{worst:?}");
}
