//! THD: a known memoryless nonlinearity `y = x + c2·x² + c3·x³` driven by a sweep of peak
//! amplitude A gives, per fundamental, 2nd-harmonic amplitude `c2·A/2` and 3rd-harmonic
//! amplitude `c3·A³/4`, relative to a fundamental of `A·(1 + 3·c3·A²/4)`. Tolerance:
//! ±0.2 dB at 200 Hz–2 kHz (aliased harmonics of the top octave and noise leak in a little;
//! observed error is under 0.17 dB: each harmonic window now spans its whole gap, so it
//! also collects more of the 70 dB SNR noise).
mod common;
#[path = "common/measure.rs"]
mod measure;

use common::*;
use flatfield_dsp::deconv::{harmonic_irs, thd_vs_freq};
use flatfield_dsp::sim::{Nonlinearity, SimSystem};
use measure::measure;

#[test]
fn second_and_third_harmonic_levels() {
    harmonic_levels(2.5e-3);
}

/// Harmonic windows follow the linear IR's measured arrival: with 130 ms of latency the
/// nominal windows would miss H5 and catch H6 in H5's place.
#[test]
fn harmonic_levels_with_130_ms_latency() {
    harmonic_levels(0.130);
}

fn harmonic_levels(latency_s: f64) {
    let sw = sweep();
    let a = sw.params.amplitude;
    let (c2, c3) = (0.05, 0.1);
    let mut sim = SimSystem::flat(FS);
    sim.nonlinearity = Some(Nonlinearity { c2, c3 });
    sim.latency_s = latency_s;
    sim.snr_db = Some(70.0);
    let (full, ir) = measure(&sim, &sw);
    let harms = harmonic_irs(&full, &sw, 5, 256);
    let fund = 1.0 + 0.75 * c3 * a * a;
    let e2 = 20.0 * (c2 * a / 2.0 / fund).log10();
    let e3 = 20.0 * (c3 * a * a * a / 4.0 / a / fund).log10();
    for p in thd_vs_freq(&ir, &harms, &sw, &[200.0, 1_000.0, 2_000.0]) {
        let h2 = 20.0 * p.harmonics[0].log10();
        let h3 = 20.0 * p.harmonics[1].log10();
        let h4 = 20.0 * p.harmonics[2].log10();
        println!(
            "latency {:.0} ms: THD @ {:.0} Hz: H2 {h2:.2} dB (expect {e2:.2}), H3 {h3:.2} dB (expect {e3:.2}), H4 {h4:.1} dB, THD {:.3}%",
            latency_s * 1e3,
            p.f,
            p.thd * 100.0
        );
        assert!((h2 - e2).abs() <= 0.2);
        assert!((h3 - e3).abs() <= 0.2);
        assert!(h4 < e3 - 20.0, "no 4th harmonic was injected");
    }
}

#[test]
fn linear_noisy_capture_marks_harmonic_distortion_unmeasurable() {
    let sw = sweep();
    let mut sim = SimSystem::flat(FS);
    sim.snr_db = Some(50.0);
    let (full, ir) = measure(&sim, &sw);
    let got = flatfield_dsp::push::band_thd(&ir, &full, &sw, &[1_000.0]);
    assert!(
        got[0].is_nan(),
        "noise with no nonlinearity must report NaN, got {:.4}%",
        got[0] * 100.0
    );
}
