//! Shared helpers for the synthetic-harness acceptance tests.
#![allow(dead_code)]

use flatfield_dsp::deconv::{self, FullIr, Ir};
use flatfield_dsp::sim::SimSystem;
use flatfield_dsp::sweep::{Sweep, SweepParams};

pub const FS: f64 = 48_000.0;
/// Linear IR window: lead-in and total length (samples).
pub const PRE: usize = 12000;
pub const IR_LEN: usize = 1 << 16;

/// 5 Hz–24 kHz, 2^18 samples (≈5.5 s) at 48 kHz. Starting two octaves below 20 Hz with a
/// 0.25 s fade-in keeps the sweep's band-edge ripple out of the 20 Hz–20 kHz test band.
pub fn sweep() -> Sweep {
    Sweep::new(SweepParams {
        taper_hz: 0.0,
        f1: 5.0,
        f2: 24_000.0,
        len: 1 << 18,
        fs: FS,
        fade_in: 12000,
        fade_out: 2400,
        amplitude: 0.5,
    })
}

/// Play the sweep through `sim`, deconvolve, return the full and the linear IR.
pub fn measure(sim: &SimSystem, sweep: &Sweep) -> (FullIr, Ir) {
    let capture = sim.run(&sweep.signal, FS as usize);
    let full = deconv::deconvolve(&capture, sweep);
    let ir = deconv::linear_ir(&full, PRE, IR_LEN);
    (full, ir)
}
