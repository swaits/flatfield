//! Thin helpers over `realfft`: forward/inverse real FFT, sizing and convolution.

use num_complex::Complex64;
use realfft::RealFftPlanner;

/// Smallest power of two `>= n` (returns 1 for `n == 0`).
pub fn next_pow2(n: usize) -> usize {
    n.max(1).next_power_of_two()
}

/// Forward real FFT of `x`, zero-padded (or truncated) to `n` points.
/// Returns `n / 2 + 1` bins. Unnormalized.
pub fn rfft(x: &[f64], n: usize) -> Vec<Complex64> {
    let mut planner = RealFftPlanner::<f64>::new();
    let r2c = planner.plan_fft_forward(n);
    let mut input = vec![0.0; n];
    let m = x.len().min(n);
    input[..m].copy_from_slice(&x[..m]);
    let mut out = r2c.make_output_vec();
    r2c.process(&mut input, &mut out)
        .expect("rfft: buffer sizes are set by the planner");
    out
}

/// Inverse real FFT of `n / 2 + 1` bins back to `n` real samples, normalized by `1 / n`
/// so that `irfft(rfft(x, n), n) == x`. The imaginary parts of the DC and Nyquist bins
/// are ignored.
pub fn irfft(spec: &[Complex64], n: usize) -> Vec<f64> {
    assert_eq!(
        spec.len(),
        n / 2 + 1,
        "irfft: spectrum must have n/2+1 bins"
    );
    let mut planner = RealFftPlanner::<f64>::new();
    let c2r = planner.plan_fft_inverse(n);
    let mut input = spec.to_vec();
    input[0].im = 0.0;
    if n.is_multiple_of(2) {
        input[n / 2].im = 0.0;
    }
    let mut out = c2r.make_output_vec();
    c2r.process(&mut input, &mut out)
        .expect("irfft: buffer sizes are set by the planner");
    let scale = 1.0 / n as f64;
    out.iter_mut().for_each(|v| *v *= scale);
    out
}

/// Direct (O(N·M)) linear convolution. Output length `a.len() + b.len() - 1`.
pub fn convolve_direct(a: &[f64], b: &[f64]) -> Vec<f64> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let mut out = vec![0.0; a.len() + b.len() - 1];
    for (i, &av) in a.iter().enumerate() {
        for (j, &bv) in b.iter().enumerate() {
            out[i + j] += av * bv;
        }
    }
    out
}

/// Fast linear convolution via FFT. Output length `a.len() + b.len() - 1`.
pub fn convolve(a: &[f64], b: &[f64]) -> Vec<f64> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let len = a.len() + b.len() - 1;
    let n = next_pow2(len);
    let fa = rfft(a, n);
    let fb = rfft(b, n);
    let prod: Vec<Complex64> = fa.iter().zip(&fb).map(|(x, y)| x * y).collect();
    let mut out = irfft(&prod, n);
    out.truncate(len);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_pow2_values() {
        assert_eq!(next_pow2(0), 1);
        assert_eq!(next_pow2(1), 1);
        assert_eq!(next_pow2(5), 8);
        assert_eq!(next_pow2(1024), 1024);
        assert_eq!(next_pow2(1025), 2048);
    }

    #[test]
    fn roundtrip() {
        let x: Vec<f64> = (0..100).map(|i| ((i * 7) % 13) as f64 - 6.0).collect();
        let y = irfft(&rfft(&x, 128), 128);
        for (a, b) in x.iter().zip(&y) {
            assert!((a - b).abs() < 1e-12);
        }
        assert!(y[100..].iter().all(|v| v.abs() < 1e-12));
    }

    #[test]
    fn fast_matches_direct() {
        let a: Vec<f64> = (0..37).map(|i| (i as f64 * 0.3).sin()).collect();
        let b: Vec<f64> = (0..20).map(|i| (i as f64 * 0.7).cos()).collect();
        let d = convolve_direct(&a, &b);
        let f = convolve(&a, &b);
        assert_eq!(d.len(), f.len());
        for (x, y) in d.iter().zip(&f) {
            assert!((x - y).abs() < 1e-12);
        }
    }
}
