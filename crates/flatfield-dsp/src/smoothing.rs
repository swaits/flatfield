//! Power-domain smoothing on logarithmically spaced frequency grids.

/// Average power over a fractional-octave band centered on each grid point.
///
/// `fraction` is the denominator in the octave width: `3.0` means 1/3 octave,
/// so the averaging limits are `f * 2^±1/6`. Power is taken as piecewise linear in
/// log frequency between grid points and integrated over the band, so partial
/// segments count by the fraction inside it. At the ends of the grid, the band is
/// clipped to the grid; no artificial data is padded. The input grid must be
/// strictly increasing.
#[must_use]
pub fn fractional_octave(freqs: &[f64], power: &[f64], fraction: f64) -> Vec<f64> {
    validate_inputs(freqs, power);
    assert!(
        fraction.is_finite() && fraction > 0.0,
        "fraction must be positive and finite"
    );
    smooth_with_width(freqs, power, |_| 1.0 / fraction)
}

/// Smooth power with a frequency-dependent octave width.
///
/// Width is 1/48 octave at and below 100 Hz, and 1/6 octave at and above 10 kHz.
/// Between those frequencies, the logarithm of width follows a smoothstep curve
/// in log2 frequency: `t²(3 − 2t)`. This gives a gradual, monotonic transition
/// with zero slope at both ends. Averaging is always performed on power, not dB.
#[must_use]
pub fn variable(freqs: &[f64], power: &[f64]) -> Vec<f64> {
    validate_inputs(freqs, power);
    smooth_with_width(freqs, power, variable_octave_width)
}

/// Return the full octave width used by [`variable`] at `freq_hz`.
#[must_use]
pub fn variable_octave_width(freq_hz: f64) -> f64 {
    assert!(
        freq_hz.is_finite() && freq_hz > 0.0,
        "frequency must be positive and finite"
    );
    const LOW_HZ: f64 = 100.0;
    const HIGH_HZ: f64 = 10_000.0;
    const LOW_WIDTH: f64 = 1.0 / 48.0;
    const WIDTH_RATIO: f64 = 8.0; // (1/6) / (1/48)

    if freq_hz <= LOW_HZ {
        return LOW_WIDTH;
    }
    if freq_hz >= HIGH_HZ {
        return 1.0 / 6.0;
    }
    let t = (freq_hz / LOW_HZ).log2() / (HIGH_HZ / LOW_HZ).log2();
    let smoothstep = t * t * (3.0 - 2.0 * t);
    LOW_WIDTH * WIDTH_RATIO.powf(smoothstep)
}

fn validate_inputs(freqs: &[f64], power: &[f64]) {
    assert_eq!(
        freqs.len(),
        power.len(),
        "frequency and power grids must have equal lengths"
    );
    assert!(
        freqs.iter().all(|f| f.is_finite() && *f > 0.0),
        "frequencies must be positive and finite"
    );
    assert!(
        freqs.windows(2).all(|pair| pair[0] < pair[1]),
        "frequencies must be strictly increasing"
    );
}

/// Mean over `[c·2^−w/2, c·2^+w/2]` (clipped to the grid) of the power curve taken as
/// piecewise linear in log2 frequency between grid points. Integrating with fractional
/// segment weights smooths even when the band is narrower than a grid step, is exactly
/// symmetric about each point, and sums only the segments in the band (no running
/// prefix sum, so a quiet region next to one 150 dB louder keeps full precision).
fn smooth_with_width(freqs: &[f64], power: &[f64], width_at: impl Fn(f64) -> f64) -> Vec<f64> {
    let safe = |v: f64| if v.is_finite() && v >= 0.0 { v } else { 0.0 };
    let n = freqs.len();
    if n < 2 {
        return power.iter().map(|&v| safe(v)).collect();
    }
    let u: Vec<f64> = freqs.iter().map(|f| f.log2()).collect();
    (0..n)
        .map(|c| {
            let half_width = width_at(freqs[c]) * 0.5;
            let a = (u[c] - half_width).max(u[0]);
            let b = (u[c] + half_width).min(u[n - 1]);
            if b <= a {
                return safe(power[c]);
            }
            let mut i = u.partition_point(|&x| x <= a).clamp(1, n - 1) - 1;
            let mut area = 0.0;
            while i < n - 1 && u[i] < b {
                let (lo, hi) = (a.max(u[i]), b.min(u[i + 1]));
                if hi > lo {
                    let (p0, p1) = (safe(power[i]), safe(power[i + 1]));
                    let slope = (p1 - p0) / (u[i + 1] - u[i]);
                    let at = |x: f64| p0 + slope * (x - u[i]);
                    area += 0.5 * (at(lo) + at(hi)) * (hi - lo);
                }
                i += 1;
            }
            area / (b - a)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::response::log_grid;

    #[test]
    fn flat_spectrum_stays_flat_including_edges() {
        let freqs = log_grid(20.0, 20_000.0, 48);
        let power = vec![1.0; freqs.len()];

        for smoothed in [
            fractional_octave(&freqs, &power, 3.0),
            variable(&freqs, &power),
        ] {
            let worst_error = smoothed
                .iter()
                .map(|value| (value - 1.0).abs())
                .fold(0.0, f64::max);
            assert!(worst_error <= 1e-12, "flat-spectrum error: {worst_error}");
        }
    }

    /// Brute-force reference: mean of the piecewise-linear (in log2 f) interpolant of
    /// `power` over `[c·2^−w/2, c·2^+w/2]` clipped to the grid, by dense sampling.
    fn reference(freqs: &[f64], power: &[f64], width_at: impl Fn(f64) -> f64) -> Vec<f64> {
        let u: Vec<f64> = freqs.iter().map(|f| f.log2()).collect();
        let interp = |x: f64| {
            let i = u.partition_point(|&v| v <= x).clamp(1, u.len() - 1) - 1;
            let t = (x - u[i]) / (u[i + 1] - u[i]);
            power[i] + (power[i + 1] - power[i]) * t
        };
        freqs
            .iter()
            .map(|&c| {
                let hw = width_at(c) * 0.5;
                let (a, b) = (
                    (c.log2() - hw).max(u[0]),
                    (c.log2() + hw).min(u[u.len() - 1]),
                );
                let m = 20_000;
                (0..m)
                    .map(|k| interp(a + (b - a) * (k as f64 + 0.5) / m as f64))
                    .sum::<f64>()
                    / m as f64
            })
            .collect()
    }

    fn bumpy(freqs: &[f64]) -> Vec<f64> {
        freqs
            .iter()
            .enumerate()
            .map(|(i, f)| 1.0 + 0.8 * (i as f64 * 1.7).sin() + 0.1 * f.log10())
            .collect()
    }

    #[test]
    fn narrow_notch_is_averaged_in_power_not_db() {
        let freqs = log_grid(20.0, 20_000.0, 48);
        let notch = freqs
            .iter()
            .position(|&f| f >= 1_000.0)
            .expect("grid includes 1 kHz");
        let mut power = vec![1.0; freqs.len()];
        power[notch] = 0.0;

        let smoothed = fractional_octave(&freqs, &power, 3.0);
        // The notch is a triangle (in log f) one grid step wide at its base on each side,
        // so it removes one step of area from a 1/3-octave band.
        let step = (freqs[notch + 1] / freqs[notch - 1]).log2() / 2.0;
        let expected_power = 1.0 - step * 3.0;
        println!(
            "notch power at {:.3} Hz: expected {expected_power:.12}, got {:.12}",
            freqs[notch], smoothed[notch]
        );
        assert!(
            (smoothed[notch] - expected_power).abs() <= 1e-9,
            "expected power {expected_power}, got {}",
            smoothed[notch]
        );
    }

    #[test]
    fn variable_matches_integral_reference_on_a_bumpy_spectrum() {
        let freqs = log_grid(20.0, 20_000.0, 48);
        let power = bumpy(&freqs);
        let got = variable(&freqs, &power);
        let want = reference(&freqs, &power, variable_octave_width);
        let worst = got
            .iter()
            .zip(&want)
            .map(|(g, w)| (g - w).abs() / w)
            .fold(0.0, f64::max);
        let moved = got
            .iter()
            .zip(&power)
            .map(|(g, p)| (g - p).abs())
            .fold(0.0, f64::max);
        println!(
            "variable vs integral reference: worst relative error {worst:.2e}; max change {moved:.3}"
        );
        assert!(worst < 1e-6, "{worst}");
        assert!(moved > 0.1, "variable() did not smooth");
        let frac = fractional_octave(&freqs, &power, 6.0);
        let want = reference(&freqs, &power, |_| 1.0 / 6.0);
        assert!(
            frac.iter()
                .zip(&want)
                .all(|(g, w)| (g - w).abs() / w < 1e-6)
        );
    }

    #[test]
    fn variable_smooths_a_bass_notch_on_a_48_ppo_grid() {
        // At 200 Hz the width is just over 1/48 octave, one grid step: a notch there must
        // still be partly filled in from its neighbours (whole-bin averaging left it at 0).
        let freqs = log_grid(20.0, 20_000.0, 48);
        let i = freqs.iter().position(|&f| f >= 200.0).unwrap();
        let mut power = vec![1.0; freqs.len()];
        power[i] = 0.0;
        let s = variable(&freqs, &power);
        println!(
            "variable at a 200 Hz notch: {:.4} (neighbours {:.4}, {:.4})",
            s[i],
            s[i - 1],
            s[i + 1]
        );
        assert!(s[i] > 0.2 && s[i] < 0.5, "{}", s[i]);
        assert!(s[i - 1] < 1.0 && s[i + 1] < 1.0);
    }

    #[test]
    fn smoothing_is_accurate_across_a_wide_dynamic_range() {
        // 150 dB between the two halves: a running prefix sum loses the quiet half.
        let freqs = log_grid(20.0, 20_000.0, 48);
        let half = freqs.len() / 2;
        let power: Vec<f64> = (0..freqs.len())
            .map(|i| if i < half { 1e12 } else { 1e-3 })
            .collect();
        let s = fractional_octave(&freqs, &power, 3.0);
        let worst = s[half + 20..]
            .iter()
            .map(|v| (v / 1e-3 - 1.0).abs())
            .fold(0.0, f64::max);
        println!("wide range: worst relative error in the quiet half {worst:.2e}");
        assert!(worst < 1e-9, "{worst}");
    }

    #[test]
    fn variable_smoothing_is_narrower_at_50_hz_than_at_10_khz() {
        let bass_width = variable_octave_width(50.0);
        let treble_width = variable_octave_width(10_000.0);
        println!("variable widths: 50 Hz={bass_width:.12}, 10 kHz={treble_width:.12} octaves");
        assert!(bass_width < treble_width);
        assert!((bass_width - 1.0 / 48.0).abs() <= 1e-15);
        assert!((treble_width - 1.0 / 6.0).abs() <= 1e-15);
    }

    #[test]
    fn smoothing_ignores_non_finite_power_without_panicking() {
        let freqs = log_grid(20.0, 20_000.0, 48);
        let mut power = vec![1.0; freqs.len()];
        power[10] = f64::NAN;
        power[50] = f64::INFINITY;
        let a = fractional_octave(&freqs, &power, 3.0);
        let b = variable(&freqs, &power);
        assert!(a.iter().all(|v| v.is_finite() && *v >= 0.0));
        assert!(b.iter().all(|v| v.is_finite() && *v >= 0.0));
    }

    #[test]
    fn variable_smoothing_follows_smoothstep_transition() {
        let freqs = log_grid(20.0, 20_000.0, 48);
        let idx_of = |target: f64| {
            freqs
                .iter()
                .enumerate()
                .min_by(|a, b| (a.1 - target).abs().total_cmp(&(b.1 - target).abs()))
                .unwrap()
                .0
        };
        let (i_lo, i_hi) = (idx_of(250.0), idx_of(4_000.0));
        let mut power = vec![1.0; freqs.len()];
        power[i_lo] = 10_000.0;
        power[i_hi] = 10_000.0;
        let s = variable(&freqs, &power);
        let db_lo = 10.0 * s[i_lo].log10();
        let db_hi = 10.0 * s[i_hi].log10();
        assert!(
            db_lo > 38.2,
            "250 Hz narrow peak smoothed too wide: {db_lo:.3} dB"
        );
        assert!(
            db_hi < 32.1,
            "4 kHz peak smoothed too narrow: {db_hi:.3} dB"
        );
    }
}
