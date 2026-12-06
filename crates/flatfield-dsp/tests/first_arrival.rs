//! The in-room reading keeps the first arrival.
//!
//! On the owner's laptop session (`docs/findings/2026-12-06-first-arrival.md`) every
//! impulse's first sound arrives 0.14–0.22 ms before its peak, and the timing reference
//! (time zero, `ir.t0`) sits on the peak. The in-room window faded in over only ~0.2 ms
//! before time zero at 2.8 kHz, so it dropped the first arrival, and the later arrivals
//! cancelled into a false null of −10 to −24 dB where the room-free reading said −6 to −9.
//!
//! The fake here is that shape: a first arrival 0.25 ms before the peak, the peak at time
//! zero, and a bounce half a period of 2.8 kHz after the peak that nearly cancels it
//! there. Nothing else is in the IR, so its whole response is the anechoic truth.
use flatfield_dsp::fdw::{FdwParams, fdw_response_with_params};
use num_complex::Complex64;
use std::f64::consts::{PI, TAU};

const FS: f64 = 48_000.0;
const T0: f64 = 4_800.0;
/// (time after the peak, s; gain).
const ARRIVALS: [(f64, f64); 3] = [(-0.25e-3, 0.5), (0.0, 1.0), (0.5 / 2_800.0, 0.9)];

fn sinc(x: f64) -> f64 {
    if x == 0.0 {
        1.0
    } else {
        (PI * x).sin() / (PI * x)
    }
}

/// Band-limited arrivals at fractional positions.
fn fake() -> Vec<f64> {
    (0..FS as usize)
        .map(|n| {
            ARRIVALS
                .iter()
                .map(|&(t, g)| g * sinc(n as f64 - (T0 + t * FS)))
                .sum()
        })
        .collect()
}

fn truth_db(f: f64) -> f64 {
    let c: Complex64 = ARRIVALS
        .iter()
        .map(|&(t, g)| Complex64::from_polar(g, -TAU * f * t))
        .sum();
    20.0 * c.norm().log10()
}

#[test]
fn in_room_reading_keeps_a_first_arrival_before_the_peak() {
    let ir = fake();
    let freqs: Vec<f64> = (0..=24)
        .map(|k| 2_300.0 * (3_200.0f64 / 2_300.0).powf(f64::from(k) / 24.0))
        .chain([2_800.0])
        .collect();
    let mut worst = (0.0f64, 0.0);
    for params in [FdwParams::nearfield(), FdwParams::rooms()] {
        let r = fdw_response_with_params(&ir, FS, T0, &freqs, &params);
        for (&f, c) in freqs.iter().zip(&r) {
            let got = 20.0 * c.norm().log10();
            let want = truth_db(f);
            if f == 2_800.0 {
                println!(
                    "{} cycles, 2.8 kHz: in-room {got:+.2} dB, anechoic truth {want:+.2} dB",
                    params.cycles
                );
                assert!(
                    (got - want).abs() <= 1.0,
                    "{} cycles: in-room {got:+.2} dB vs truth {want:+.2} dB at 2.8 kHz",
                    params.cycles
                );
            }
            // Reach: never a null deeper than the truth plus 1 dB anywhere in 2.3–3.2 kHz.
            if want - got > worst.0 {
                worst = (want - got, f);
            }
        }
    }
    println!(
        "deepest in-room reading below the truth in 2.3–3.2 kHz: {:.2} dB at {:.0} Hz",
        worst.0, worst.1
    );
    assert!(worst.0 <= 1.0, "{worst:?}");
}
