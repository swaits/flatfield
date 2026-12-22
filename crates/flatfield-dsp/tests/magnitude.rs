//! SPEC §8.5: recovered magnitude within ±0.1 dB of the true response, 20 Hz–20 kHz.
mod common;
#[path = "common/measure.rs"]
mod measure;

use common::*;
use flatfield_dsp::response::{db, log_grid, response};
use flatfield_dsp::sim::SimSystem;
use measure::measure;

fn max_error_db(sim: &SimSystem, ir_len: usize) -> (f64, f64, f64) {
    let sw = sweep();
    let (_, mut ir) = measure(sim, &sw);
    ir.samples.truncate(ir_len);
    let grid = log_grid(20.0, 20_000.0, 48);
    let got = response(&ir.samples, ir.fs, ir.t0, &grid);
    let (mut worst, mut at, mut sq) = (0.0f64, 0.0, 0.0);
    for (&f, &g) in grid.iter().zip(&got) {
        let e = db(g) - db(sim.true_response(f));
        sq += e * e;
        if e.abs() > worst {
            worst = e.abs();
            at = f;
        }
    }
    (worst, at, (sq / grid.len() as f64).sqrt())
}

#[test]
fn magnitude_within_0_1_db() {
    let sim = SimSystem::laptop(FS);
    let (worst, at, rms) = max_error_db(&sim, IR_LEN);
    println!("magnitude: max |error| {worst:.4} dB at {at:.1} Hz, rms {rms:.4} dB");
    assert!(worst <= 0.1, "max error {worst} dB at {at} Hz");
}

/// The check can fail: truncating the IR before the room modes have decayed breaks it.
#[test]
fn truncated_ir_fails_the_bar() {
    let sim = SimSystem::laptop(FS);
    let (worst, at, _) = max_error_db(&sim, PRE + 2400);
    println!("truncated (50 ms) IR: max |error| {worst:.3} dB at {at:.1} Hz");
    assert!(worst > 0.1);
}
