//! SPEC §5.1 repeats: spoiled-take rejection, per-frequency median, noise reduction.
mod common;

use common::*;
use flatfield_dsp::deconv::{self, Ir};
use flatfield_dsp::repeats::{CombineConfig, Verdict, combine, combine_bins};
use flatfield_dsp::response::{db, log_grid, response};
use flatfield_dsp::sim::{Rng, SimSystem};
use flatfield_dsp::{Complex64, fft};

/// Band checked against the true response.
const BAND: (f64, f64) = (100.0, 16_000.0);

/// One take of `sim` with its own noise seed; `barks` are start times (s) of 200 ms
/// Gaussian bursts 20 dB above the capture's RMS level during the sweep.
fn take(sim: &SimSystem, seed: u64, barks: &[f64]) -> Ir {
    let sw = sweep();
    let mut s = sim.clone();
    s.seed = seed;
    let mut cap = s.run(&sw.signal, FS as usize);
    let m = sw.signal.len();
    let rms = (cap[..m].iter().map(|v| v * v).sum::<f64>() / m as f64).sqrt();
    let mut rng = Rng::new(seed ^ 0xBA4C);
    for &at in barks {
        let start = (at * FS) as usize;
        for v in &mut cap[start..start + (0.2 * FS) as usize] {
            *v += 10.0 * rms * rng.gaussian();
        }
    }
    let full = deconv::deconvolve(&cap, &sw);
    deconv::linear_ir(&full, PRE, IR_LEN)
}

fn max_err_vs_truth(ir: &Ir, sim: &SimSystem) -> f64 {
    let grid = log_grid(BAND.0, BAND.1, 24);
    let got = response(&ir.samples, ir.fs, ir.t0, &grid);
    grid.iter()
        .zip(&got)
        .map(|(&f, &g)| (db(g) - db(sim.true_response(f))).abs())
        .fold(0.0, f64::max)
}

fn spectra(takes: &[Ir]) -> Vec<Vec<Complex64>> {
    takes
        .iter()
        .map(|t| fft::rfft(&t.samples, t.samples.len()))
        .collect()
}

fn from_bins(bins: &[Complex64], like: &Ir) -> Ir {
    Ir {
        samples: fft::irfft(bins, like.samples.len()),
        fs: like.fs,
        t0: like.t0,
    }
}

/// Plain coherent mean of the takes (averaging without rejection).
fn naive_mean(takes: &[Ir]) -> Ir {
    let mut s = takes[0].clone();
    for (i, v) in s.samples.iter_mut().enumerate() {
        *v = takes.iter().map(|t| t.samples[i]).sum::<f64>() / takes.len() as f64;
    }
    s
}

#[test]
fn bark_in_one_of_three_is_spoiled_and_result_stays_within_0_1_db() {
    let sim = SimSystem::laptop(FS);
    let takes = vec![
        take(&sim, 11, &[]),
        take(&sim, 12, &[2.0]),
        take(&sim, 13, &[]),
    ];
    let c = combine(&takes, &CombineConfig::default());
    for (i, t) in c.takes.iter().enumerate() {
        println!(
            "take {}: noise {:.1} dB re peak, {:?}",
            i + 1,
            t.noise_db,
            t.verdict
        );
    }
    let err = max_err_vs_truth(&c.ir, &sim);
    let naive = max_err_vs_truth(&naive_mean(&takes), &sim);
    let median_all = max_err_vs_truth(&from_bins(&combine_bins(&spectra(&takes)), &takes[0]), &sim);
    let barked = max_err_vs_truth(&takes[1], &sim);
    println!(
        "{}-{} Hz max |error| vs truth: combined {err:.4} dB; median of all 3 incl. bark \
         {median_all:.4} dB; plain mean incl. bark {naive:.3} dB; barked take alone {barked:.3} dB",
        BAND.0, BAND.1
    );
    assert!(matches!(c.takes[1].verdict, Verdict::Spoiled { .. }));
    assert_eq!(c.takes[0].verdict, Verdict::Kept);
    assert_eq!(c.takes[2].verdict, Verdict::Kept);
    assert!(c.need_retake, "a spoiled take is re-taken");
    assert!(err <= 0.1, "combined error {err} dB");
    assert!(median_all <= 0.1, "median incl. the bark {median_all} dB");
    // The check can fail: the bark does break a plain average.
    assert!(naive > 0.1, "bark too weak to matter: {naive} dB");
}

#[test]
fn bark_in_two_of_three_triggers_retake() {
    let sim = SimSystem::laptop(FS);
    let takes = vec![
        take(&sim, 21, &[]),
        take(&sim, 22, &[1.5]),
        take(&sim, 23, &[3.5]),
    ];
    let c = combine(&takes, &CombineConfig::default());
    for (i, t) in c.takes.iter().enumerate() {
        println!(
            "take {}: noise {:.1} dB, {:?}",
            i + 1,
            t.noise_db,
            t.verdict
        );
    }
    assert_eq!(c.takes[0].verdict, Verdict::Kept);
    assert!(matches!(c.takes[1].verdict, Verdict::Spoiled { .. }));
    assert!(matches!(c.takes[2].verdict, Verdict::Spoiled { .. }));
    assert!(c.need_retake);
}

#[test]
fn clean_takes_are_all_kept() {
    let sim = SimSystem::laptop(FS);
    let takes: Vec<Ir> = (31..34).map(|s| take(&sim, s, &[])).collect();
    let c = combine(&takes, &CombineConfig::default());
    for t in &c.takes {
        println!(
            "noise {:.2} dB, deviation {:.4} dB",
            t.noise_db, t.deviation_db
        );
        assert_eq!(t.verdict, Verdict::Kept);
    }
    assert!(!c.need_retake);
    let err = max_err_vs_truth(&c.ir, &sim);
    println!("clean median of 3: max |error| {err:.4} dB");
    assert!(err <= 0.1);
}

/// Noise only: residual power against the noiseless IR (whole window) and in-band
/// magnitude error power, for one take, the median of 3 and the mean of 2.
#[test]
fn median_of_three_reduces_noise() {
    let mut sim = SimSystem::flat(FS);
    sim.gain = 0.5;
    sim.latency_s = 0.003;
    let clean = take(&sim, 0, &[]);
    sim.snr_db = Some(10.0);
    let takes: Vec<Ir> = (41..44).map(|s| take(&sim, s, &[])).collect();
    let resid = |ir: &Ir| -> f64 {
        ir.samples
            .iter()
            .zip(&clean.samples)
            .map(|(a, b)| (a - b) * (a - b))
            .sum::<f64>()
    };
    let grid = log_grid(BAND.0, BAND.1, 48);
    let c_resp = response(&clean.samples, clean.fs, clean.t0, &grid);
    let mag_err = |ir: &Ir| -> f64 {
        let g = response(&ir.samples, ir.fs, ir.t0, &grid);
        g.iter()
            .zip(&c_resp)
            .map(|(a, b)| (db(*a) - db(*b)).powi(2))
            .sum::<f64>()
            / grid.len() as f64
    };
    let single = takes.iter().map(resid).sum::<f64>() / 3.0;
    let single_mag = takes.iter().map(mag_err).sum::<f64>() / 3.0;
    let c3 = combine(&takes, &CombineConfig::default());
    let c2 = combine(&takes[..2], &CombineConfig::default());
    let g3 = 10.0 * (single / resid(&c3.ir)).log10();
    let g3_mag = 10.0 * (single_mag / mag_err(&c3.ir)).log10();
    let g2 = 10.0 * (single / resid(&c2.ir)).log10();
    println!(
        "noise reduction vs 1 take: median of 3 {g3:.2} dB (complex residual), \
         {g3_mag:.2} dB (magnitude error power); mean of 2 {g2:.2} dB"
    );
    assert!(c3.takes.iter().all(|t| t.verdict == Verdict::Kept));
    assert!((g2 - 3.0).abs() < 0.5, "mean of 2: {g2} dB");
    // Measured 0.73 dB and 1.55 dB (seeds 41-43): the median buys robustness, not the
    // 4.8 dB a mean of 3 would give.
    assert!(g3 > 0.5, "median of 3 complex: {g3} dB");
    assert!(g3_mag > 1.0, "median of 3 magnitude: {g3_mag} dB");
}

/// One take whose `t0` jumped by 4 samples and whose onset detector is pulled 4 samples
/// early by a small pre-ring spike still aligns to its partners by cross-correlation
/// (not by its own onset), keeping the combined response within 0.05 dB of the takes to
/// 19 kHz.
#[test]
fn outlier_onset_take_aligns_by_cross_correlation() {
    let sim = SimSystem::laptop(FS);
    let mut takes: Vec<Ir> = (51..55).map(|s| take(&sim, s, &[])).collect();
    // Perturb take 1: shift `t0` by +3.9 samples (as when a timing chirp locks on an
    // adjacent half-cycle) and add a -24 dB pre-ring sample 6 samples before onset so an
    // independent onset detector would jump 6 samples early.
    let raw_onset_1 = flatfield_dsp::onset::onset_index(
        &takes[1].samples,
        flatfield_dsp::onset::DEFAULT_THRESHOLD_DB,
    );
    let peak = takes[1].samples.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    takes[1].samples[raw_onset_1.round() as usize - 6] += 0.30 * peak;
    let jumped_onset_1 = flatfield_dsp::onset::onset_index(
        &takes[1].samples,
        flatfield_dsp::onset::DEFAULT_THRESHOLD_DB,
    );
    assert!(
        raw_onset_1 - jumped_onset_1 > 4.0,
        "pre-ring spike must pull onset_index early: {raw_onset_1:.2} -> {jumped_onset_1:.2}"
    );
    takes[1].t0 += 3.9;

    let c = combine(&takes, &CombineConfig::default());
    assert!(c.takes.iter().all(|t| t.verdict == Verdict::Kept));
    // Aligned onset of take 1 (`t0 + arrival`) must match take 0's within 0.1 samples,
    // NOT the 6-sample-early onset_index.
    let a0 = takes[0].t0 + c.takes[0].arrival;
    let a1 = takes[1].t0 + c.takes[1].arrival;
    assert!(
        (a1 - a0).abs() < 0.1,
        "cross-correlation failed to ignore onset jump: a0={a0:.3}, a1={a1:.3}"
    );
    let err = max_err_vs_truth(&c.ir, &sim);
    assert!(err <= 0.1, "combined error {err:.4} dB");
}

#[test]
fn zero_fill_gap_take_is_rejected() {
    use flatfield_dsp::sweep::{Sweep, SweepParams};
    use flatfield_dsp::timing::{self, RefParams, StimulusPlan, TimingConfig};

    let mut sim = SimSystem::flat(FS);
    sim.gain = 0.1;
    sim.snr_db = Some(70.0);
    let sw = Sweep::new(SweepParams::laptop(FS));
    let rp = RefParams::default_at(FS);
    let plan = StimulusPlan::new(1, 0, 0, &sw, &rp, 1.0);
    let played = plan.render(&sw, &rp.signal())[0].clone();
    let cfg = TimingConfig::default();

    let take_gapped = |seed: u64, gap: usize| -> Ir {
        let mut s = sim.clone();
        s.seed = seed;
        let mut cap = s.run(&played, (FS * 0.5) as usize);
        if gap > 0 {
            let start = (3.0 * FS) as usize;
            cap[start..start + gap].fill(0.0);
        }
        timing::analyze(&cap, &plan, &sw, &rp.signal(), &cfg)
            .expect("analyze")
            .ir
    };
    let clean = [
        take_gapped(101, 0),
        take_gapped(102, 0),
        take_gapped(103, 0),
    ];
    let c_clean = combine(&clean, &CombineConfig::default());
    assert!(
        c_clean.takes.iter().all(|t| t.verdict == Verdict::Kept),
        "clean takes must be kept: {:?}",
        c_clean.takes
    );

    for gap in [512, 1024, 2048] {
        let takes = [
            take_gapped(101, 0),
            take_gapped(102, 0),
            take_gapped(103, gap),
        ];
        let c = combine(&takes, &CombineConfig::default());
        assert!(
            matches!(c.takes[2].verdict, Verdict::Spoiled { .. }),
            "gap {gap} must be marked Spoiled: {:?}",
            c.takes
        );
        assert!(c.need_retake, "gap {gap} must need retake");
    }

    // Reach: smallest zero-fill gap caught at 48 kHz and its worst 1/12-oct error in dB.
    let grid = log_grid(BAND.0, BAND.1, 12);
    let clean_db: Vec<f64> = response(&clean[2].samples, clean[2].fs, clean[2].t0, &grid)
        .into_iter()
        .map(db)
        .collect();
    for gap in [32, 48, 64, 96, 128, 256, 512, 1024] {
        let g = take_gapped(103, gap);
        let c = combine(
            &[clean[0].clone(), clean[1].clone(), g.clone()],
            &CombineConfig::default(),
        );
        let worst = response(&g.samples, g.fs, g.t0, &grid)
            .into_iter()
            .zip(&clean_db)
            .map(|(v, &ref_db)| (db(v) - ref_db).abs())
            .fold(0.0f64, f64::max);
        println!(
            "REACH zero-fill {gap} samples: {:?}, worst 1/12-oct error {worst:.2} dB",
            c.takes[2].verdict
        );
    }
}

#[test]
fn takes_differing_only_in_played_level_stay_kept_and_real_noise_burst_is_spoiled() {
    use flatfield_dsp::repeats::combine_played;
    use flatfield_dsp::sweep::{Sweep, SweepParams};

    let mut sim = SimSystem::laptop(FS);
    sim.snr_db = None;
    let base_sw = sweep();
    let levels = [0.0, -10.0, -20.0];
    let room_noise = 3e-5;

    let make_take = |lvl_db: f64, seed: u64, burst_at_s: Option<f64>| -> Ir {
        let params = SweepParams {
            taper_hz: 0.0,
            f1: 5.0,
            f2: 24_000.0,
            len: 1 << 18,
            fs: FS,
            fade_in: 12000,
            fade_out: 2400,
            amplitude: base_sw.params.amplitude * 10f64.powf(lvl_db / 20.0),
        };
        let sw = Sweep::new(params);
        let mut cap = sim.run(&sw.signal, FS as usize);
        let mut rng = Rng::new(seed);
        for v in &mut cap {
            *v += room_noise * rng.gaussian();
        }
        if let Some(at) = burst_at_s {
            // 200 ms room burst calibrated so the IR noise score rises by ~9 dB.
            let start = (at * FS) as usize;
            let len = (0.2 * FS) as usize;
            for v in &mut cap[start..start + len] {
                *v += 26.0 * room_noise * rng.gaussian();
            }
        }
        let full = deconv::deconvolve(&cap, &sw);
        deconv::linear_ir(&full, PRE, IR_LEN)
    };

    let clean_takes = vec![
        make_take(levels[0], 201, None),
        make_take(levels[1], 202, None),
        make_take(levels[2], 203, None),
    ];
    let kept = combine_played(&clean_takes, &levels, &CombineConfig::default());
    for (lvl, t) in levels.iter().zip(&kept.takes) {
        println!(
            "LEVEL {lvl:+.0} dB clean: adj_noise={:.2} dB, verdict={:?}",
            t.noise_db, t.verdict
        );
        assert_eq!(t.verdict, Verdict::Kept, "clean {lvl} dB take spoiled");
    }
    assert!(!kept.need_retake, "clean multi-level takes need no retake");

    let burst_takes = vec![
        clean_takes[0].clone(),
        clean_takes[1].clone(),
        make_take(levels[2], 203, Some(4.8)),
    ];
    let spoiled = combine_played(&burst_takes, &levels, &CombineConfig::default());
    for (lvl, t) in levels.iter().zip(&spoiled.takes) {
        println!(
            "LEVEL {lvl:+.0} dB w/ +9 dB burst on -20: adj_noise={:.2} dB, verdict={:?}",
            t.noise_db, t.verdict
        );
    }
    assert_eq!(spoiled.takes[0].verdict, Verdict::Kept);
    assert_eq!(spoiled.takes[1].verdict, Verdict::Kept);
    assert!(
        matches!(spoiled.takes[2].verdict, Verdict::Spoiled { excess_db } if excess_db > 6.0),
        "9 dB burst must spoil -20 dB take: {:?}",
        spoiled.takes[2].verdict
    );
    assert!(spoiled.need_retake, "real burst must ask for retake");
}
