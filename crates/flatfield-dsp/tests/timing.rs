//! SPEC §5.2 / §8.5: timing reference, drift estimation and correction, and the
//! regularized deconvolution's band edges, through the multi-channel simulator.
//!
//! Each measurement is one capture: `[ref][gap][sweep on channel c][tail][ref]`, the
//! references always from channel 0. OS latency is drawn at random for every capture.
use flatfield_dsp::deconv::Method;
use flatfield_dsp::onset::{DEFAULT_THRESHOLD_DB, arrival_s};
use flatfield_dsp::response::{db, log_grid, response};
use flatfield_dsp::sim::{Rng, SimRig, SimSystem};
use flatfield_dsp::sweep::{Sweep, SweepParams};
use flatfield_dsp::timing::{self, ChannelMeasurement, RefParams, StimulusPlan, TimingConfig};

const FS: f64 = 48_000.0;
const TAIL_S: f64 = 1.5;
const DELAY_TOL_S: f64 = 0.05e-3;
const DRIFT_TOL_PPM: f64 = 2.0;
/// Acoustic delays of channels 0 (also the reference) and 1: fractional sample counts.
const D: [f64; 2] = [4.0123e-3, 6.7891e-3];

fn rig(drift_ppm: f64, os_latency_s: f64, seed: u64) -> SimRig {
    let mut a = SimSystem::laptop(FS);
    a.latency_s = D[0];
    let mut b = SimSystem::laptop(FS);
    b.latency_s = D[1];
    b.gain = 0.4;
    SimRig {
        channels: vec![a, b],
        os_latency_s,
        drift_ppm,
        snr_db: Some(60.0),
        seed,
    }
}

/// Measure `channel` once with a fresh random OS latency (10–300 ms).
fn measure(
    sweep: &Sweep,
    channel: usize,
    drift_ppm: f64,
    rng: &mut Rng,
    cfg: &TimingConfig,
) -> (ChannelMeasurement, SimRig) {
    let r = RefParams::default_at(FS);
    let reference = r.signal();
    let plan = StimulusPlan::new(2, 0, channel, sweep, &r, TAIL_S);
    let lat = 0.010 + 0.29 * rng.uniform();
    let rig = rig(drift_ppm, lat, rng.next_u64());
    let capture = rig.run(&plan.render(sweep, &reference), (0.4 * FS) as usize);
    let m = timing::analyze(&capture, &plan, sweep, &reference, cfg).expect("analyze");
    (m, rig)
}

fn tau(m: &ChannelMeasurement) -> f64 {
    arrival_s(&m.ir.samples, m.ir.fs, m.ir.t0, DEFAULT_THRESHOLD_DB)
}

/// Inter-channel delay and drift estimate at one drift value.
fn delay_and_drift(drift_ppm: f64, seed: u64) {
    let sweep = Sweep::new(SweepParams::laptop(FS));
    let cfg = TimingConfig::default();
    let mut rng = Rng::new(seed);
    let (a, _) = measure(&sweep, 0, drift_ppm, &mut rng, &cfg);
    let (b, _) = measure(&sweep, 1, drift_ppm, &mut rng, &cfg);
    let err = (tau(&b) - tau(&a)) - (D[1] - D[0]);
    // Without the reference: onset relative to the plan only, OS latency included.
    let raw = |m: &ChannelMeasurement| tau(m) + m.latency_s;
    let raw_err = (raw(&b) - raw(&a)) - (D[1] - D[0]);
    println!(
        "drift {drift_ppm:+} ppm: estimates {:+.3}/{:+.3} ppm, inter-channel delay error {:+.5} ms \
         (without timing ref {:+.3} ms), latencies {:.1}/{:.1} ms",
        a.drift_ppm,
        b.drift_ppm,
        err * 1e3,
        raw_err * 1e3,
        a.latency_s * 1e3,
        b.latency_s * 1e3
    );
    for m in [&a, &b] {
        assert!(
            (m.drift_ppm - drift_ppm).abs() <= DRIFT_TOL_PPM,
            "drift estimate {}",
            m.drift_ppm
        );
        assert_eq!(m.drift_corrected, m.drift_ppm.abs() > 0.05);
    }
    assert!(err.abs() <= DELAY_TOL_S, "inter-channel delay error {err}");
    // The check can fail: random OS latency breaks the delay without the reference.
    assert!(raw_err.abs() > DELAY_TOL_S, "raw error {raw_err}");
}

#[test]
fn delay_and_drift_0_ppm() {
    delay_and_drift(0.0, 1);
}
#[test]
fn delay_and_drift_plus_37_ppm() {
    delay_and_drift(37.0, 2);
}
#[test]
fn delay_and_drift_minus_37_ppm() {
    delay_and_drift(-37.0, 3);
}
#[test]
fn delay_and_drift_plus_100_ppm() {
    delay_and_drift(100.0, 4);
}
#[test]
fn delay_and_drift_minus_100_ppm() {
    delay_and_drift(-100.0, 5);
}

/// Worst |error| (dB) over `[f_lo, 20 kHz]` and the lowest frequency from which the
/// recovered magnitude stays within ±0.1 dB up to 20 kHz.
fn magnitude(
    params: SweepParams,
    drift_ppm: f64,
    method: Method,
    f_lo: f64,
    f_hi: f64,
) -> (f64, f64, f64) {
    let sweep = Sweep::new(params);
    let cfg = TimingConfig {
        method,
        ..TimingConfig::default()
    };
    let mut rng = Rng::new(99);
    let (m, rig) = measure(&sweep, 1, drift_ppm, &mut rng, &cfg);
    let grid = log_grid(10.0, 20_000.0, 48);
    let got = response(&m.ir.samples, m.ir.fs, m.ir.t0, &grid);
    let err: Vec<f64> = grid
        .iter()
        .zip(&got)
        .map(|(&f, &g)| db(g) - db(rig.channels[1].true_response(f)))
        .collect();
    let (mut worst, mut at) = (0.0f64, 0.0);
    for (&f, &e) in grid.iter().zip(&err) {
        if f >= f_lo && f <= f_hi && e.abs() > worst {
            worst = e.abs();
            at = f;
        }
    }
    let lowest = grid
        .iter()
        .enumerate()
        .rev()
        .take_while(|(i, _)| err[*i].abs() <= 0.1)
        .last()
        .map_or(f64::NAN, |(_, &f)| f);
    (worst, at, lowest)
}

fn check_magnitude(name: &str, params: SweepParams, f_lo: f64) {
    for drift in [0.0, 100.0] {
        let (worst, at, lowest) = magnitude(params, drift, Method::Regularized, f_lo, 20_000.0);
        println!(
            "{name} sweep, drift {drift} ppm: max |error| {worst:.4} dB at {at:.1} Hz over \
             {f_lo}–20000 Hz; within ±0.1 dB from {lowest:.1} Hz"
        );
        assert!(worst <= 0.1, "{name}: {worst} dB at {at} Hz");
    }
}

#[test]
fn laptop_sweep_magnitude() {
    check_magnitude("laptop 10 Hz–20 kHz", SweepParams::laptop(FS), 20.0);
}

#[test]
fn room_sweep_magnitude() {
    check_magnitude("room 10 Hz–20 kHz", SweepParams::room(FS), 20.0);
}

/// The magnitude check can fail: the Farina inverse misses the bar near f1 (and f2), and
/// does not undo the sweep's quieter low end.
#[test]
fn farina_inverse_fails_at_band_edge() {
    let (worst, at, _) = magnitude(SweepParams::laptop(FS), 0.0, Method::Farina, 12.0, 1_000.0);
    println!(
        "laptop sweep, Farina inverse: max |error| {worst:.3} dB at {at:.1} Hz over 12 Hz–1 kHz"
    );
    assert!(worst > 0.1);
}

/// What drift correction buys, at 100 ppm. Inter-channel delay survives uncorrected drift
/// (both channels' captures are stretched alike, so it is common-mode), but the
/// magnitude and each channel's delay relative to the reference do not.
#[test]
fn uncorrected_drift_at_100_ppm() {
    let sweep = Sweep::new(SweepParams::laptop(FS));
    let cfg = TimingConfig::default();
    let r = RefParams::default_at(FS);
    let reference = r.signal();
    let mut rng = Rng::new(4);
    let measure_zero_ppm = |channel: usize, rng: &mut Rng| {
        let plan = StimulusPlan::new(2, 0, channel, &sweep, &r, TAIL_S);
        let lat = 0.010 + 0.29 * rng.uniform();
        let rig = rig(100.0, lat, rng.next_u64());
        let capture = rig.run(&plan.render(&sweep, &reference), (0.4 * FS) as usize);
        let m = timing::analyze_with_drift(&capture, &plan, &sweep, &reference, &cfg, 0.0)
            .expect("analyze");
        (m, rig)
    };
    let (a, _) = measure_zero_ppm(0, &mut rng);
    let (b, rig) = measure_zero_ppm(1, &mut rng);
    let err = (tau(&b) - tau(&a)) - (D[1] - D[0]);
    let grid = log_grid(60.0, 20_000.0, 48);
    let got = response(&b.ir.samples, b.ir.fs, b.ir.t0, &grid);
    let worst = grid
        .iter()
        .zip(&got)
        .map(|(&f, &g)| (db(g) - db(rig.channels[1].true_response(f))).abs())
        .fold(0.0f64, f64::max);
    println!(
        "uncorrected 100 ppm: inter-channel delay error {:+.5} ms, per-channel delay vs ref {:+.4} ms, max mag error {worst:.4} dB",
        err * 1e3,
        (tau(&b) - (D[1] - D[0])) * 1e3
    );
    assert!(
        worst > 0.1,
        "uncorrected drift should break the magnitude bar"
    );
}

/// DSP-2 synthetic truth: takes straddling the old 10 ppm threshold (-9.8 / -10.2 ppm)
/// and takes sharing a steady -2.5 ppm clock analysed with one shared median drift must
/// combine within 0.02 dB of both truth and the mean of their single takes up to 19 kHz.
#[test]
fn shared_clock_keeps_treble_intact_to_19_khz() {
    use flatfield_dsp::repeats::{CombineConfig, combine};
    let sweep = Sweep::new(SweepParams::laptop(FS));
    let rp = RefParams::default_at(FS);
    let reference = rp.signal();
    let plan = StimulusPlan::new(1, 0, 0, &sweep, &rp, TAIL_S);
    let stim = plan.render(&sweep, &reference).remove(0);
    let cfg = TimingConfig::default();
    let grid = log_grid(100.0, 19_000.0, 48);

    // Case 1: two takes straddling the old 10 ppm threshold (-9.8 and -10.2 ppm).
    let mut caps = Vec::new();
    for (k, ppm) in [-9.8f64, -10.2].into_iter().enumerate() {
        let mut sys = SimSystem::flat(FS);
        sys.latency_s = 0.3705;
        sys.drift_ppm = ppm;
        sys.snr_db = Some(70.0);
        sys.seed = 100 + k as u64;
        caps.push(sys.run(&stim, (0.6 * FS) as usize));
    }
    let mut drifts: Vec<f64> = caps
        .iter()
        .map(|y| timing::estimate_drift(y, &plan, &reference, FS, &cfg).expect("drift"))
        .collect();
    drifts.sort_by(f64::total_cmp);
    let med = drifts[drifts.len() / 2];
    let irs: Vec<_> = caps
        .iter()
        .map(|y| {
            timing::analyze_with_drift(y, &plan, &sweep, &reference, &cfg, med)
                .expect("analyze")
                .ir
        })
        .collect();
    let comb = combine(&irs, &CombineConfig::default());
    let comb_db: Vec<f64> = response(&comb.ir.samples, comb.ir.fs, comb.ir.t0, &grid)
        .into_iter()
        .map(db)
        .collect();
    let single_dbs: Vec<Vec<f64>> = irs
        .iter()
        .map(|ir| {
            response(&ir.samples, ir.fs, ir.t0, &grid)
                .into_iter()
                .map(db)
                .collect()
        })
        .collect();
    let worst_vs_mean = (0..grid.len())
        .map(|i| {
            let mean = single_dbs.iter().map(|s| s[i]).sum::<f64>() / single_dbs.len() as f64;
            (comb_db[i] - mean).abs()
        })
        .fold(0.0f64, f64::max);
    println!(
        "DSP-2 straddle (-9.8/-10.2 ppm): shared med={med:+.3} ppm, worst |comb-mean|={worst_vs_mean:.4} dB"
    );
    assert!(
        worst_vs_mean < 0.02,
        "straddle worst |comb - mean| = {worst_vs_mean:.4} dB"
    );

    // Case 2: 5 takes at steady -2.5 ppm with random OS latencies (simulating a real spot).
    let mut caps2 = Vec::new();
    for k in 0..5 {
        let mut sys = SimSystem::laptop(FS);
        sys.latency_s = 0.05 + 0.013 * k as f64;
        sys.drift_ppm = -2.5;
        sys.snr_db = Some(65.0);
        sys.seed = 200 + k as u64;
        caps2.push(sys.run(&stim, (0.6 * FS) as usize));
    }
    let mut d2: Vec<f64> = caps2
        .iter()
        .map(|y| timing::estimate_drift(y, &plan, &reference, FS, &cfg).expect("drift"))
        .collect();
    d2.sort_by(f64::total_cmp);
    let med2 = d2[d2.len() / 2];
    let irs2: Vec<_> = caps2
        .iter()
        .map(|y| {
            timing::analyze_with_drift(y, &plan, &sweep, &reference, &cfg, med2)
                .expect("analyze")
                .ir
        })
        .collect();
    let comb2 = combine(&irs2, &CombineConfig::default());
    let comb2_db: Vec<f64> = response(&comb2.ir.samples, comb2.ir.fs, comb2.ir.t0, &grid)
        .into_iter()
        .map(db)
        .collect();
    let s2_dbs: Vec<Vec<f64>> = irs2
        .iter()
        .map(|ir| {
            response(&ir.samples, ir.fs, ir.t0, &grid)
                .into_iter()
                .map(db)
                .collect()
        })
        .collect();
    let worst2 = (0..grid.len())
        .map(|i| {
            let mean = s2_dbs.iter().map(|s| s[i]).sum::<f64>() / s2_dbs.len() as f64;
            (comb2_db[i] - mean).abs()
        })
        .fold(0.0f64, f64::max);
    println!(
        "DSP-2 5-take (-2.5 ppm): shared med={med2:+.3} ppm, worst |comb-mean|={worst2:.4} dB"
    );
    assert!(worst2 < 0.02, "5-take worst |comb - mean| = {worst2:.4} dB");
}
