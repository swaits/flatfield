//! SOLVER-2: matching a pair of speakers to each other (the owner's balancing rule) must
//! not leave the pair further from the curve on Review's own number than no correction.
//! The speakers are the 2026-12-21 audit's random plausible ones, rebuilt here exactly
//! (its seeds 661 and 566 got worse: 5.70 -> 6.77 dB and 9.74 -> 10.54 dB).

use flatfield_app::review::compute_solve;
use flatfield_app::{Decisions, TargetPreset};
use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::curves::HouseCurve;
use flatfield_dsp::response::db;
use flatfield_dsp::target::{ChannelMeasurements, grid};
use flatfield_session::ScenarioKind;

struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.unit()
    }
    fn log(&mut self, lo: f64, hi: f64) -> f64 {
        (lo.ln() + (hi.ln() - lo.ln()) * self.unit()).exp()
    }
}

fn smooth(freqs: &[f64], dbv: &[f64], frac: f64) -> Vec<f64> {
    let p: Vec<f64> = dbv.iter().map(|d| 10f64.powf(d / 10.0)).collect();
    flatfield_dsp::smoothing::fractional_octave(freqs, &p, frac)
        .into_iter()
        .map(|p| 10.0 * p.max(1e-30).log10())
        .collect()
}

/// One driver's own response (dB on `freqs`).
fn driver(rng: &mut Rng, freqs: &[f64], hp: f64, hp_n: i32, lp: f64, n_res: usize) -> Vec<f64> {
    let specs: Vec<FilterSpec> = (0..n_res)
        .map(|_| FilterSpec::Peaking {
            f0: rng.log(60.0, 16_000.0),
            q: rng.log(0.5, 10.0),
            gain_db: rng.range(-9.0, 9.0),
        })
        .collect();
    let c = Cascade::from_specs(&specs, 192_000.0);
    let tilt = rng.range(-1.5, 1.0);
    let lp_n = if rng.unit() < 0.5 { 1 } else { 2 };
    freqs
        .iter()
        .map(|&f| {
            db(c.response(f))
                - 10.0 * (1.0 + (hp / f).powi(2 * hp_n)).log10()
                - 10.0 * (1.0 + (f / lp).powi(2 * lp_n)).log10()
                + tilt * (f / 1_000.0).log2()
        })
        .collect()
}

/// The audit's speaker pair `seed` (three spots each) and its house curve.
fn speaker(seed: u64) -> (Vec<ChannelMeasurements>, HouseCurve) {
    let freqs = grid();
    let mut rng = Rng::new(seed);
    let (hp, room) = match seed % 3 {
        0 => (rng.log(150.0, 500.0), false),
        1 => (rng.log(45.0, 130.0), true),
        _ => (rng.log(28.0, 70.0), true),
    };
    let hp_n = if rng.unit() < 0.5 { 1 } else { 2 };
    let lp = rng.log(9_000.0, 30_000.0);
    let n_res = 3 + (rng.next() % 7) as usize;
    let left = driver(&mut rng, &freqs, hp, hp_n, lp, n_res);
    let mut right = left.clone();
    let tol = FilterSpec::Peaking {
        f0: rng.log(80.0, 12_000.0),
        q: rng.log(0.7, 6.0),
        gain_db: rng.range(-3.0, 3.0),
    };
    let tc = Cascade::from_specs(&[tol], 192_000.0);
    let weak = if rng.unit() < 0.2 {
        rng.range(1.2, 1.8)
    } else {
        1.0
    };
    for (i, &f) in freqs.iter().enumerate() {
        right[i] += db(tc.response(f)) - 10.0 * (1.0 + (hp * weak / f).powi(2 * hp_n)).log10()
            + 10.0 * (1.0 + (hp / f).powi(2 * hp_n)).log10();
    }
    let noise_floor = rng.range(-75.0, -45.0);
    let mk = |rng: &mut Rng, base: &[f64], name: &str, level: f64| -> ChannelMeasurements {
        let positions = (0..3)
            .map(|_| {
                let refl: Vec<(f64, f64)> = (0..2)
                    .map(|_| (rng.range(0.05, 0.55), rng.log(0.1e-3, 2.5e-3)))
                    .collect();
                let raw: Vec<f64> = freqs
                    .iter()
                    .zip(base)
                    .map(|(&f, &b)| {
                        let (mut re, mut im) = (1.0, 0.0);
                        for &(a, t) in &refl {
                            let w = 2.0 * std::f64::consts::PI * f * t;
                            re += a * w.cos();
                            im -= a * w.sin();
                        }
                        b + 10.0 * (re * re + im * im).max(1e-12).log10()
                    })
                    .collect();
                let mut s = smooth(&freqs, &raw, if room { 12.0 } else { 6.0 });
                let mid: Vec<f64> = freqs
                    .iter()
                    .zip(&s)
                    .filter(|(f, _)| **f >= 500.0 && **f <= 2_000.0)
                    .map(|(_, x)| *x)
                    .collect();
                let mid = mid.iter().sum::<f64>() / mid.len() as f64;
                for x in &mut s {
                    *x = if *x - mid < noise_floor {
                        f64::NAN
                    } else {
                        *x + level
                    };
                }
                s
            })
            .collect();
        ChannelMeasurements {
            name: name.into(),
            positions,
            weights: vec![1.0; 3],
        }
    };
    let l_level = rng.range(-30.0, -12.0);
    let r_level = l_level + rng.range(-2.5, 2.5);
    let channels = vec![
        mk(&mut rng, &left, "Left", l_level),
        mk(&mut rng, &right, "Right", r_level),
    ];
    // The audit drew its own limits next (unused by the app); keep the draws in step.
    if seed.is_multiple_of(3) && rng.unit() < 0.5 {
        rng.unit();
    }
    if rng.unit() < 0.5 {
        for _ in 0..80 {
            rng.next();
        }
    }
    let curve = match rng.next() % 5 {
        0 => HouseCurve::Flat,
        1 => HouseCurve::Laptop,
        2 => HouseCurve::HarmanRoom,
        3 => HouseCurve::Bk1974,
        _ => HouseCurve::GentleTilt,
    };
    (channels, curve)
}

fn solve(seed: u64) -> flatfield_app::SolvedReview {
    let (channels, curve) = speaker(seed);
    eprintln!("seed {seed}: {curve:?}");
    let mut d = Decisions::for_scenario(ScenarioKind::Stereo);
    d.target = TargetPreset::from_curve(curve);
    compute_solve(&d, &channels)
}

#[test]
fn matched_pairs_never_end_worse_than_uncorrected() {
    for seed in [661, 566] {
        let s = solve(seed);
        let (before, after) = s.session_miss();
        eprintln!(
            "seed {seed}: {before:.3} -> {after:.3} dB; {}",
            s.summary_sentence
        );
        assert!(after <= before, "seed {seed}: {before:.3} -> {after:.3} dB");
        assert!(
            s.summary_sentence.contains("matched only partly")
                || s.summary_sentence.contains("holds the pair back"),
            "seed {seed}: not said: {}",
            s.summary_sentence
        );
    }
}

/// A pair that matching does not hurt stays matched in full, and nothing is said.
#[test]
fn an_ordinary_pair_stays_fully_matched() {
    let s = solve(7);
    let (before, after) = s.session_miss();
    eprintln!(
        "seed 7: {before:.3} -> {after:.3} dB; {}",
        s.summary_sentence
    );
    assert!(after < before);
    assert!(
        !s.summary_sentence.contains("matched"),
        "{}",
        s.summary_sentence
    );
    assert!(
        !s.summary_sentence.contains("holds"),
        "{}",
        s.summary_sentence
    );
}
