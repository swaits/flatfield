//! The simulator's clock-drift injection is right (correction is tested in `timing.rs`).
use flatfield_dsp::onset::peak_index;
use flatfield_dsp::sim::{SimSystem, apply_drift};
use std::f64::consts::PI;

const FS: f64 = 48_000.0;

#[test]
fn impulses_land_where_100_ppm_puts_them() {
    // 481 000·ratio lands on the same fraction as 1 000·ratio; 483 000·ratio does not.
    for p2 in [481_000usize, 483_000] {
        impulses_land(p2);
    }
}

fn impulses_land(p2: usize) {
    let ppm = 100.0;
    let ratio = 1.0 + ppm * 1e-6;
    let mut sim = SimSystem::flat(FS);
    sim.drift_ppm = ppm;
    let p1 = 1_000usize;
    let mut x = vec![0.0; 490_000];
    x[p1] = 1.0;
    x[p2] = 1.0;
    let y = sim.run(&x, 0);
    assert_eq!(y.len(), (x.len() as f64 * ratio).round() as usize);
    let half = y.len() / 2;
    let got1 = peak_index(&y[..half]);
    let got2 = half as f64 + peak_index(&y[half..]);
    let (e1, e2) = (p1 as f64 * ratio, p2 as f64 * ratio);
    println!(
        "drift: peaks at {got1:.3}/{got2:.3}, expected {e1:.3}/{e2:.3} (spacing stretched by {:.3} samples)",
        (got2 - got1) - (p2 - p1) as f64
    );
    // The spacing is the drift measure. Both peaks sit at different fractional positions
    // (p·ratio), so this only holds if the peak estimator is unbiased at every fraction.
    // The residual (≤ ~0.01 sample) is the drift resampler's Kaiser kernel, which is not
    // band-limited below the interpolator's passband; a three-point parabola was biased
    // by up to ~0.2 sample and only cancelled when both peaks shared a fraction.
    let spacing_err = (got2 - got1) - (e2 - e1);
    assert!(
        spacing_err.abs() < 0.02,
        "p2 {p2}: spacing error {spacing_err}"
    );
    assert!(
        (got1 - e1).abs() < 0.02 && (got2 - e2).abs() < 0.02,
        "p2 {p2}"
    );
}

#[test]
fn resampled_sine_is_accurate() {
    let ppm = 100.0;
    let ratio = 1.0 + ppm * 1e-6;
    let f = 1_000.0;
    let x: Vec<f64> = (0..48_000)
        .map(|n| (2.0 * PI * f * n as f64 / FS).sin())
        .collect();
    let y = apply_drift(&x, ppm);
    // Away from the edges, y[n] = sin(2π f n / (fs·ratio)).
    let mut err = 0.0f64;
    for (n, &v) in y.iter().enumerate().take(40_000).skip(1_000) {
        let expect = (2.0 * PI * f * (n as f64 / ratio) / FS).sin();
        err = err.max((v - expect).abs());
    }
    println!("drift: sine max error {:.1} dB", 20.0 * err.log10());
    assert!(err < 1e-4, "{err}");
}
