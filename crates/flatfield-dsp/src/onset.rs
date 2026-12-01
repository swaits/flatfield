//! Arrival time from IR onset: the point where |h| first rises through a threshold set
//! relative to the peak, found by walking back from the peak through the contiguous
//! above-threshold region (so noise before the arrival cannot trigger it), with linear
//! interpolation between samples for a sub-sample result.

/// Default onset threshold relative to the peak, dB.
pub const DEFAULT_THRESHOLD_DB: f64 = -12.0;

/// Index of the peak |h| with parabolic sub-sample interpolation.
pub fn peak_index(h: &[f64]) -> f64 {
    let (i, _) = h.iter().enumerate().fold((0, 0.0f64), |(bi, bv), (i, &v)| {
        if v.abs() > bv { (i, v.abs()) } else { (bi, bv) }
    });
    if i == 0 || i + 1 >= h.len() {
        return i as f64;
    }
    let (a, b, c) = (h[i - 1].abs(), h[i].abs(), h[i + 1].abs());
    let den = a - 2.0 * b + c;
    if den == 0.0 {
        i as f64
    } else {
        i as f64 + 0.5 * (a - c) / den
    }
}

/// Onset index (fractional) of `h` with threshold `threshold_db` relative to the peak.
pub fn onset_index(h: &[f64], threshold_db: f64) -> f64 {
    let ip = peak_index(h).round() as usize;
    let peak = h[ip].abs();
    let thr = peak * 10f64.powf(threshold_db / 20.0);
    let mut i = ip;
    while i > 0 && h[i - 1].abs() >= thr {
        i -= 1;
    }
    if i == 0 {
        return 0.0;
    }
    // Crossing between i-1 (below) and i (at/above).
    let (a, b) = (h[i - 1].abs(), h[i].abs());
    (i - 1) as f64 + (thr - a) / (b - a)
}

/// Arrival time in seconds of an IR whose time zero is at index `t0`.
pub fn arrival_s(h: &[f64], fs: f64, t0: f64, threshold_db: f64) -> f64 {
    (onset_index(h, threshold_db) - t0) / fs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parabolic_peak() {
        let h = [0.0, 0.5, 1.0, 0.5, 0.0];
        assert!((peak_index(&h) - 2.0).abs() < 1e-12);
        let h = [0.0, 0.6, 1.0, 0.4, 0.0];
        assert!(peak_index(&h) < 2.0);
    }

    #[test]
    fn onset_ignores_early_noise_and_interpolates() {
        let mut h = vec![0.0; 50];
        h[3] = 0.9; // isolated early spike below peak, separated by silence
        h[20] = 0.1;
        h[21] = 0.5;
        h[22] = 1.0;
        h[23] = -0.6;
        // threshold -6 dB ≈ 0.501: crossing between 21 (0.5) and 22 (1.0)? 0.5 < 0.501
        let o = onset_index(&h, -6.0);
        assert!(o > 21.0 && o < 21.01, "{o}");
    }
}
