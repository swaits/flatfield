//! Impulse response → complex frequency response on a log-spaced grid, plus level helpers.

use crate::fft;
use num_complex::Complex64;
use std::f64::consts::PI;

/// Log-spaced frequencies from `f_lo` to `f_hi` inclusive (both ends present),
/// `points_per_octave` per octave.
pub fn log_grid(f_lo: f64, f_hi: f64, points_per_octave: usize) -> Vec<f64> {
    assert!(f_lo > 0.0 && f_hi > f_lo && points_per_octave > 0);
    let octaves = (f_hi / f_lo).log2();
    let n = (octaves * points_per_octave as f64).ceil() as usize;
    (0..=n)
        .map(|i| f_lo * (f_hi / f_lo).powf(i as f64 / n as f64))
        .collect()
}

/// Exact DTFT of `h` at `f` Hz, with sample index `t0` (may be fractional) taken as
/// time zero: `Σ h[n] e^{−j2πf(n − t0)/fs}`.
pub fn dtft(h: &[f64], fs: f64, t0: f64, f: f64) -> Complex64 {
    let w = 2.0 * PI * f / fs;
    let step = Complex64::from_polar(1.0, -w);
    let mut acc = Complex64::new(0.0, 0.0);
    let mut rot = Complex64::new(1.0, 0.0);
    for (n, &v) in h.iter().enumerate() {
        // Re-seed the phasor exactly every 1024 samples to bound rounding drift.
        if n % 1024 == 0 {
            rot = Complex64::from_polar(1.0, -w * n as f64);
        }
        acc += rot * v;
        rot *= step;
    }
    acc * Complex64::from_polar(1.0, w * t0)
}

/// Complex response of `h` at each frequency in `freqs` (see [`dtft`]).
pub fn response(h: &[f64], fs: f64, t0: f64, freqs: &[f64]) -> Vec<Complex64> {
    freqs.iter().map(|&f| dtft(h, fs, t0, f)).collect()
}

/// Magnitude in dB.
pub fn db(c: Complex64) -> f64 {
    20.0 * c.norm().log10()
}

/// Magnitudes in dB.
pub fn mag_db(r: &[Complex64]) -> Vec<f64> {
    r.iter().map(|&c| db(c)).collect()
}

/// Band-limited RMS level of an IR in dB: `10·log10(mean |H(f)|²)` over the FFT bins in
/// `[f_lo, f_hi]` (e.g. 500 Hz–2 kHz for mains, 40–120 Hz for subs).
pub fn band_level_db(h: &[f64], fs: f64, f_lo: f64, f_hi: f64) -> f64 {
    let n = fft::next_pow2(h.len()).max(1 << 12);
    let spec = fft::rfft(h, n);
    let (mut sum, mut cnt) = (0.0, 0usize);
    for (i, c) in spec.iter().enumerate() {
        let f = i as f64 * fs / n as f64;
        if f >= f_lo && f <= f_hi {
            sum += c.norm_sqr();
            cnt += 1;
        }
    }
    assert!(cnt > 0, "band_level_db: no bins in band");
    10.0 * (sum / cnt as f64).log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_ends_and_density() {
        let g = log_grid(20.0, 20_000.0, 48);
        assert!((g[0] - 20.0).abs() < 1e-12);
        assert!((g[g.len() - 1] - 20_000.0).abs() < 1e-9);
        assert_eq!(g.len(), (1000f64.log2() * 48.0).ceil() as usize + 1);
    }

    #[test]
    fn delayed_impulse_is_flat_with_linear_phase() {
        let mut h = vec![0.0; 64];
        h[10] = 0.5;
        let c = dtft(&h, 48_000.0, 10.0, 3_000.0);
        assert!((c - Complex64::new(0.5, 0.0)).norm() < 1e-12);
        let c = dtft(&h, 48_000.0, 0.0, 3_000.0);
        let expect = Complex64::from_polar(0.5, -2.0 * PI * 3_000.0 * 10.0 / 48_000.0);
        assert!((c - expect).norm() < 1e-12);
    }

    #[test]
    fn band_level_of_scaled_impulse() {
        let mut h = vec![0.0; 100];
        h[3] = 0.1;
        assert!((band_level_db(&h, 48_000.0, 500.0, 2_000.0) + 20.0).abs() < 1e-9);
    }
}
