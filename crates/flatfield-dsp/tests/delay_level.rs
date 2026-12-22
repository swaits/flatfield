//! SPEC §8.5: inter-channel delay within ±0.05 ms, absolute delay vs known, channel level
//! match within ±0.1 dB.
mod common;
#[path = "common/measure.rs"]
mod measure;

use common::*;
use flatfield_dsp::onset::{DEFAULT_THRESHOLD_DB, arrival_s};
use flatfield_dsp::response::band_level_db;
use flatfield_dsp::sim::SimSystem;
use measure::measure;

const TOL_S: f64 = 0.05e-3;

fn channel(latency_s: f64, gain: f64, seed: u64) -> SimSystem {
    let mut s = SimSystem::laptop(FS);
    s.latency_s = latency_s;
    s.gain = gain;
    s.seed = seed;
    s
}

fn arrival(sim: &SimSystem) -> f64 {
    let (_, ir) = measure(sim, &sweep());
    arrival_s(&ir.samples, ir.fs, ir.t0, DEFAULT_THRESHOLD_DB)
}

#[test]
fn inter_channel_and_absolute_delay() {
    // 4.0123 ms = 192.59 samples; 6.7891 ms = 325.88 samples (both fractional).
    let (la, lb) = (4.0123e-3, 6.7891e-3);
    let a = arrival(&channel(la, 0.5, 11));
    let b = arrival(&channel(lb, 0.5, 22));
    let rel_err = (b - a) - (lb - la);
    let abs_err = a - la;
    println!(
        "delay: inter-channel error {:.5} ms, absolute error {:.5} ms (A), {:.5} ms (B)",
        rel_err * 1e3,
        abs_err * 1e3,
        (b - lb) * 1e3
    );
    assert!(rel_err.abs() <= TOL_S, "inter-channel error {rel_err}");
    assert!(abs_err.abs() <= TOL_S, "absolute error {abs_err}");
    assert!((b - lb).abs() <= TOL_S);
}

#[test]
fn level_difference() {
    let diff_db = -3.7;
    let ga = 0.5;
    let gb = ga * 10f64.powf(diff_db / 20.0);
    let level = |sim: &SimSystem| {
        let (_, ir) = measure(sim, &sweep());
        band_level_db(&ir.samples, ir.fs, 500.0, 2_000.0)
    };
    let a = level(&channel(5e-3, ga, 3));
    let b = level(&channel(5.5e-3, gb, 4));
    let err = (b - a) - diff_db;
    println!(
        "level: recovered {:.4} dB vs {diff_db} dB, error {err:.4} dB",
        b - a
    );
    assert!(err.abs() <= 0.1);
}
