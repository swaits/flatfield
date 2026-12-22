//! Arrival time from IR onset (SPEC §5.2): the earliest time, on the band-limited
//! (sinc-interpolated) waveform, at which |h(t)| rises through a threshold set relative to
//! the interpolated peak.
//!
//! The search walks back from the peak on a quarter-sample grid anchored at the peak and
//! keeps going across stretches below the threshold shorter than a *bridge* (default
//! 0.5 ms). So when the largest excursion is on a later half-cycle (a 2-way whose tweeter
//! arrives first, an inverted or resonant driver) the walk does not stop at the zero
//! crossing in between, while noise or a click separated from the arrival by more than
//! the bridge cannot trigger it. The crossing is then refined by bisection. Because both
//! the peak and the grid move with the signal, a fractional delay of the IR shifts the
//! onset by exactly that delay (up to the interpolator's accuracy), and the threshold is
//! relative to the true (interpolated) peak, so a sinc's −13.5 dB sidelobes never pass a
//! −12 dB threshold.

use crate::resample::{interpolate, refine_peak};

/// Default onset threshold relative to the peak, dB.
pub const DEFAULT_THRESHOLD_DB: f64 = -12.0;
/// Longest stretch below the threshold that the onset search bridges, seconds
/// ([`arrival_s`]).
pub const BRIDGE_S: f64 = 0.5e-3;
/// Bridge used by [`onset_index`], which has no sample rate: [`BRIDGE_S`] at 48 kHz.
pub const DEFAULT_BRIDGE_SAMPLES: f64 = 24.0;
/// Step of the backward search, samples. A band-limited signal cannot rise above and
/// fall back below the threshold within a quarter sample.
const STEP: f64 = 0.25;

fn argmax_abs(h: &[f64]) -> Option<usize> {
    let (i, v) = h.iter().enumerate().fold((0, 0.0f64), |(bi, bv), (i, &v)| {
        if v.abs() > bv { (i, v.abs()) } else { (bi, bv) }
    });
    (v > 0.0 && v.is_finite()).then_some(i)
}

/// Index of the peak |h|, refined to a sub-sample position on the band-limited waveform
/// ([`refine_peak`], signed). `NaN` for an empty or all-zero `h`.
pub fn peak_index(h: &[f64]) -> f64 {
    argmax_abs(h).map_or(f64::NAN, |i| refine_peak(h, i))
}

/// Onset index (fractional) of `h` with threshold `threshold_db` relative to the peak and
/// a bridge of [`DEFAULT_BRIDGE_SAMPLES`]. `NaN` for an empty or all-zero `h`.
pub fn onset_index(h: &[f64], threshold_db: f64) -> f64 {
    onset_index_bridged(h, threshold_db, DEFAULT_BRIDGE_SAMPLES)
}

/// Onset index of `h`, bridging stretches below the threshold up to `bridge` samples long.
pub fn onset_index_bridged(h: &[f64], threshold_db: f64, bridge: f64) -> f64 {
    let Some(ip) = argmax_abs(h) else {
        return f64::NAN;
    };
    let tp = refine_peak(h, ip);
    let mag = |t: f64| interpolate(h, t).abs();
    let thr = mag(tp) * 10f64.powf(threshold_db / 20.0);
    // `last` = earliest grid point found at or above the threshold.
    let mut last = 0usize;
    let mut k = 1usize;
    while (k - last) as f64 * STEP <= bridge {
        if mag(tp - k as f64 * STEP) >= thr {
            last = k;
        }
        k += 1;
    }
    // Crossing between grid points last+1 (below) and last (at/above).
    let (mut lo, mut hi) = (tp - (last + 1) as f64 * STEP, tp - last as f64 * STEP);
    for _ in 0..40 {
        let mid = 0.5 * (lo + hi);
        if mag(mid) >= thr {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    0.5 * (lo + hi)
}

/// Arrival time in seconds of an IR whose time zero is at index `t0`, bridging gaps up to
/// [`BRIDGE_S`]. `NaN` for an empty or all-zero `h`.
pub fn arrival_s(h: &[f64], fs: f64, t0: f64, threshold_db: f64) -> f64 {
    (onset_index_bridged(h, threshold_db, BRIDGE_S * fs) - t0) / fs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::biquad::{Cascade, FilterSpec};
    use crate::fft;
    use std::f64::consts::PI;

    /// Band-limited (FFT) fractional delay of `h` by `d` samples.
    fn delay(h: &[f64], d: f64) -> Vec<f64> {
        let n = fft::next_pow2(2 * h.len());
        let mut spec = fft::rfft(h, n);
        let last = spec.len() - 1;
        for (k, c) in spec.iter_mut().enumerate() {
            let rot = crate::Complex64::from_polar(1.0, -2.0 * PI * k as f64 * d / n as f64);
            *c *= rot;
            if k == last {
                *c = crate::Complex64::new(c.re, 0.0);
            }
        }
        fft::irfft(&spec, n)[..h.len()].to_vec()
    }

    fn sinc_at(len: usize, t0: f64) -> Vec<f64> {
        (0..len)
            .map(|n| {
                let x = PI * (n as f64 - t0);
                if x == 0.0 { 1.0 } else { x.sin() / x }
            })
            .collect()
    }

    /// LR4 2-way at 2.5 kHz: tweeter (with an 18 kHz LP) starting at sample 100, woofer 12
    /// samples later.
    fn two_way() -> Vec<f64> {
        let fs = 48_000.0;
        let bw = std::f64::consts::FRAC_1_SQRT_2;
        let tw = Cascade::from_specs(
            &[
                FilterSpec::Highpass { f0: 2_500.0, q: bw },
                FilterSpec::Highpass { f0: 2_500.0, q: bw },
                FilterSpec::Lowpass {
                    f0: 18_000.0,
                    q: bw,
                },
            ],
            fs,
        );
        let wf = Cascade::from_specs(
            &[
                FilterSpec::Lowpass { f0: 2_500.0, q: bw },
                FilterSpec::Lowpass { f0: 2_500.0, q: bw },
            ],
            fs,
        );
        let mut t = vec![0.0; 2048];
        t[100] = 1.0;
        tw.process(&mut t);
        let mut w = vec![0.0; 2048];
        w[112] = 1.0;
        wf.process(&mut w);
        t.iter().zip(&w).map(|(a, b)| a + b).collect()
    }

    #[test]
    fn parabolic_peak() {
        let h = [0.0, 0.5, 1.0, 0.5, 0.0];
        println!("symmetric peak {}", peak_index(&h));
        assert!((peak_index(&h) - 2.0).abs() < 1e-6);
        let h = [0.0, 0.6, 1.0, 0.4, 0.0];
        assert!(peak_index(&h) < 2.0);
    }

    #[test]
    fn peak_uses_signed_neighbours() {
        // The larger neighbour (in signed terms) is on the right: the peak is right of 2.
        let p = peak_index(&[0.0, -0.5, 1.0, 0.4, 0.0]);
        println!("peak of [0,-0.5,1,0.4,0]: {p:.4}");
        assert!(p > 2.0, "{p}");
        let p = peak_index(&[0.0, 0.5, -1.0, -0.4, 0.0]);
        assert!(p > 2.0, "{p}");
    }

    #[test]
    fn peak_of_fractional_sinc_is_exact() {
        let mut worst = 0.0f64;
        for t0 in [100.0, 100.1, 100.3, 100.5, 100.77] {
            let p = peak_index(&sinc_at(400, t0));
            worst = worst.max((p - t0).abs());
        }
        println!("sinc peak: worst error {worst:.5} samples");
        // The residual is the Kaiser interpolator's roll-off above ~0.9·Nyquist acting on
        // a full-band sinc; the old three-point parabola was off by 0.23 samples here.
        assert!(worst < 0.01, "{worst}");
    }

    #[test]
    fn onset_ignores_isolated_early_spike() {
        let mut h = vec![0.0; 200];
        h[3] = 0.9; // isolated click well before the arrival
        h[100] = 1.0;
        let o = onset_index(&h, -12.0);
        assert!((o - 100.0).abs() < 1.0, "{o}");
    }

    #[test]
    fn onset_of_empty_or_silent_is_nan() {
        assert!(onset_index(&[], -12.0).is_nan());
        assert!(onset_index(&[0.0; 16], -12.0).is_nan());
        assert!(peak_index(&[]).is_nan());
    }

    #[test]
    fn onset_finds_tweeter_of_two_way_before_the_peak() {
        let h = two_way();
        println!(
            "two-way: h[100]={:+.3} h[101]={:+.3} h[102]={:+.3}",
            h[100], h[101], h[102]
        );
        let o = onset_index(&h, DEFAULT_THRESHOLD_DB);
        println!("two-way onset {o:.3} (tweeter starts at 100, woofer at 112)");
        assert!((99.0..=100.5).contains(&o), "{o}");
    }

    #[test]
    fn onset_is_shift_invariant_for_fractional_delays() {
        // Ideal band-limited impulse and the two-way, each delayed by fractions of a sample.
        let base_imp = onset_index(&sinc_at(512, 200.0), DEFAULT_THRESHOLD_DB);
        let xo = two_way();
        let base_xo = onset_index(&xo, DEFAULT_THRESHOLD_DB);
        let mut worst = 0.0f64;
        for d in [0.1, 0.25, 0.37, 0.5, 0.75, 0.9] {
            let e1 = onset_index(&sinc_at(512, 200.0 + d), DEFAULT_THRESHOLD_DB) - base_imp - d;
            let e2 = onset_index(&delay(&xo, d), DEFAULT_THRESHOLD_DB) - base_xo - d;
            worst = worst.max(e1.abs()).max(e2.abs());
        }
        println!("onset shift-invariance: worst error {worst:.4} samples");
        // 0.05 samples ≈ 1 µs at 48 kHz, far inside the ±0.05 ms inter-channel bar.
        assert!(worst < 0.05, "{worst}");
    }

    #[test]
    fn arrival_s_bridges_half_ms_at_96_khz() {
        let fs = 96_000.0;
        let mut h = vec![0.0; 1024];
        h[400] = 0.3;
        h[436] = 1.0;
        let t = arrival_s(&h, fs, 0.0, DEFAULT_THRESHOLD_DB);
        assert!(
            t <= 401.0 / fs,
            "96 kHz arrival missed 0.375 ms early tweeter arrival: {:.4} ms",
            t * 1e3
        );
    }
}
