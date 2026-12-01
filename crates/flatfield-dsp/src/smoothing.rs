//! Power-domain smoothing on logarithmically spaced frequency grids.

/// Average power over a fractional-octave band centered on each grid point.
///
/// `fraction` is the denominator in the octave width: `3.0` means 1/3 octave,
/// so the averaging limits are `f * 2^±1/6`. Points are included by their center
/// frequencies. At the ends of the grid, only the available points are averaged;
/// no artificial data is padded. The input grid must be strictly increasing.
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

/// Construct an inclusive, uniformly log-spaced frequency grid.
///
/// The number of intervals is the ceiling of the span in octaves multiplied by
/// `points_per_octave`, so the requested density is a lower bound and `f_hi` is
/// included exactly. Equal endpoints produce a one-element grid.
#[must_use]
pub fn log_grid(f_lo: f64, f_hi: f64, points_per_octave: usize) -> Vec<f64> {
    assert!(
        f_lo.is_finite() && f_hi.is_finite() && f_lo > 0.0 && f_hi >= f_lo,
        "grid endpoints must be finite, positive, and ordered"
    );
    assert!(points_per_octave > 0, "points_per_octave must be nonzero");
    if f_lo == f_hi {
        return vec![f_lo];
    }

    let octaves = (f_hi / f_lo).log2();
    let intervals = (octaves * points_per_octave as f64).ceil() as usize;
    (0..=intervals)
        .map(|index| {
            if index == intervals {
                f_hi
            } else {
                f_lo * (f_hi / f_lo).powf(index as f64 / intervals as f64)
            }
        })
        .collect()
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
    assert!(
        power.iter().all(|p| p.is_finite() && *p >= 0.0),
        "power values must be non-negative and finite"
    );
}

fn smooth_with_width(freqs: &[f64], power: &[f64], width_at: impl Fn(f64) -> f64) -> Vec<f64> {
    if freqs.is_empty() {
        return Vec::new();
    }

    let mut prefix = Vec::with_capacity(power.len() + 1);
    prefix.push(0.0);
    let mut cumulative = 0.0;
    for &value in power {
        cumulative += value;
        prefix.push(cumulative);
    }

    freqs
        .iter()
        .map(|&center| {
            let half_width = width_at(center) * 0.5;
            let low = center * 2.0_f64.powf(-half_width);
            let high = center * 2.0_f64.powf(half_width);
            let left = freqs.partition_point(|&f| f < low);
            let right = freqs.partition_point(|&f| f <= high);
            let count = right - left;
            debug_assert!(count > 0, "the center point must be in its own band");
            (prefix[right] - prefix[left]) / count as f64
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let low = freqs[notch] * 2.0_f64.powf(-1.0 / 6.0);
        let high = freqs[notch] * 2.0_f64.powf(1.0 / 6.0);
        let points_in_band = freqs.iter().filter(|&&f| f >= low && f <= high).count();
        let expected_power = (points_in_band - 1) as f64 / points_in_band as f64;

        println!(
            "notch power at {:.3} Hz: expected {expected_power:.12}, got {:.12}",
            freqs[notch], smoothed[notch]
        );
        assert!(
            (smoothed[notch] - expected_power).abs() <= 1e-12,
            "expected power {expected_power}, got {}",
            smoothed[notch]
        );
        assert!(smoothed[notch] > 0.85);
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
    fn log_grid_has_inclusive_endpoints_and_uniform_octave_steps() {
        let grid = log_grid(20.0, 20_000.0, 48);
        assert_eq!(grid.first(), Some(&20.0));
        assert_eq!(grid.last(), Some(&20_000.0));
        let step = grid[1] / grid[0];
        assert!(
            grid.windows(2)
                .all(|pair| ((pair[1] / pair[0]) - step).abs() < 1e-12)
        );
    }
}
