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
        assert_eq!(m.drift_corrected, drift_ppm.abs() > cfg.drift_threshold_ppm);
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
    let cfg = TimingConfig {
        drift_threshold_ppm: f64::INFINITY,
        ..TimingConfig::default()
    };
    let mut rng = Rng::new(4);
    let (a, _) = measure(&sweep, 0, 100.0, &mut rng, &cfg);
    let (b, rig) = measure(&sweep, 1, 100.0, &mut rng, &cfg);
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
