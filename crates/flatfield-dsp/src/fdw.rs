//! Frequency-dependent windowing of impulse responses.
//!
//! The returned phase is referenced to `ref_index`: an ideal impulse at that
//! index has unit response at every frequency. Windows are asymmetric Hann
//! windows, with a short fade-in before the reference and a longer decay after
//! it. This keeps the direct sound at unit gain while rejecting late arrivals.

use num_complex::Complex;
use std::f64::consts::TAU;

/// Parameters for [`fdw_response_with_params`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FdwParams {
    /// Number of cycles retained at frequencies at and above `schroeder_hz`.
    pub cycles: f64,
    /// Fixed window length below `schroeder_hz`, in seconds.
    pub min_window_s: f64,
    /// Transition to the fixed long window, in hertz. Set to zero to disable it.
    pub schroeder_hz: f64,
}

impl FdwParams {
    /// Room defaults: 15 cycles and a one-second window below 250 Hz.
    #[must_use]
    pub const fn rooms() -> Self {
        Self {
            cycles: 15.0,
            min_window_s: 1.0,
            schroeder_hz: 250.0,
        }
    }

    /// Nearfield defaults: 6 cycles and a one-second window below 250 Hz.
    #[must_use]
    pub const fn nearfield() -> Self {
        Self {
            cycles: 6.0,
            ..Self::rooms()
        }
    }
}

impl Default for FdwParams {
    fn default() -> Self {
        Self::rooms()
    }
}

/// Measure an impulse response with frequency-dependent windowing.
///
/// This convenience function uses the room defaults for the low-frequency
/// window and `cycles` above the Schroeder transition. Use
/// [`fdw_response_with_params`] to choose all parameters.
#[must_use]
pub fn fdw_response(
    ir: &[f64],
    fs: f64,
    ref_index: f64,
    cycles: f64,
    freqs: &[f64],
) -> Vec<Complex<f64>> {
    let params = FdwParams {
        cycles,
        ..FdwParams::rooms()
    };
    fdw_response_with_params(ir, fs, ref_index, freqs, &params)
}

/// Measure an impulse response with explicit frequency-dependent windows.
///
/// At and above `schroeder_hz`, total window length is `cycles / f` seconds.
/// Below it, length is `min_window_s`, so the bass response includes the room's
/// steady-state behavior. Ten percent of each window precedes the reference;
/// both sides use Hann half-windows and the reference itself has unit weight.
/// The DFT is evaluated directly at each requested frequency.
///
/// # Panics
///
/// Panics if the sample rate, reference index, cycles, or window parameters are
/// not finite and physically meaningful, or if a requested frequency is
/// negative or non-finite.
#[must_use]
pub fn fdw_response_with_params(
    ir: &[f64],
    fs: f64,
    ref_index: f64,
    freqs: &[f64],
    params: &FdwParams,
) -> Vec<Complex<f64>> {
    assert!(fs.is_finite() && fs > 0.0, "fs must be positive and finite");
    assert!(
        ref_index.is_finite() && ref_index >= 0.0,
        "ref_index must be non-negative and finite"
    );
    assert!(
        params.cycles.is_finite() && params.cycles > 0.0,
        "cycles must be positive and finite"
    );
    assert!(
        params.min_window_s.is_finite() && params.min_window_s > 0.0,
        "min_window_s must be positive and finite"
    );
    assert!(
        params.schroeder_hz.is_finite() && params.schroeder_hz >= 0.0,
        "schroeder_hz must be non-negative and finite"
    );
    assert!(
        freqs.iter().all(|f| f.is_finite() && *f >= 0.0),
        "frequencies must be non-negative and finite"
    );

    freqs
        .iter()
        .map(|&frequency| response_at_frequency(ir, fs, ref_index, frequency, params))
        .collect()
}

fn response_at_frequency(
    ir: &[f64],
    fs: f64,
    ref_index: f64,
    frequency: f64,
    params: &FdwParams,
) -> Complex<f64> {
    if ir.is_empty() {
        return Complex::new(0.0, 0.0);
    }

    let window_s = window_seconds(frequency, params);
    let pre_s = window_s * 0.1;
    let post_s = window_s - pre_s;
    let first_f = (ref_index - pre_s * fs).ceil().max(0.0);
    let last_f = (ref_index + post_s * fs).floor().min(ir.len() as f64 - 1.0);
    if first_f > last_f {
        return Complex::new(0.0, 0.0);
    }

    let first = first_f as usize;
    let last = last_f as usize;
    let first_offset = first as f64 - ref_index;
    let step = Complex::from_polar(1.0, -TAU * frequency / fs);
    let mut phasor = Complex::from_polar(1.0, -TAU * frequency * first_offset / fs);
    let mut sum = Complex::new(0.0, 0.0);

    for (offset, &sample) in ir[first..=last].iter().enumerate() {
        let index = first + offset;
        let time_s = (index as f64 - ref_index) / fs;
        let weight = if time_s < 0.0 {
            let phase = (time_s + pre_s) / pre_s;
            0.5 * (1.0 - (std::f64::consts::PI * phase).cos())
        } else {
            0.5 * (1.0 + (std::f64::consts::PI * time_s / post_s).cos())
        };
        sum += sample * weight * phasor;
        phasor *= step;
    }

    sum
}

fn window_seconds(frequency: f64, params: &FdwParams) -> f64 {
    if frequency == 0.0 || frequency < params.schroeder_hz {
        params.min_window_s
    } else {
        params.cycles / frequency.max(f64::MIN_POSITIVE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smoothing::log_grid;

    fn magnitude_db(value: Complex<f64>) -> f64 {
        20.0 * value.norm().log10()
    }

    #[test]
    fn ideal_impulse_is_flat_at_every_frequency() {
        let fs = 48_000.0;
        let reference = 2_400;
        let mut ir = vec![0.0; fs as usize];
        ir[reference] = 1.0;
        let mut freqs = vec![0.0];
        freqs.extend(log_grid(20.0, 20_000.0, 12));

        let response = fdw_response(&ir, fs, reference as f64, 15.0, &freqs);
        let worst_error_db = response
            .iter()
            .map(|&value| magnitude_db(value).abs())
            .fold(0.0, f64::max);
        println!("ideal impulse worst magnitude error: {worst_error_db:.12} dB");
        assert!(
            worst_error_db <= 0.01,
            "worst ideal-impulse error was {worst_error_db} dB"
        );
    }

    #[test]
    fn window_excludes_reflection_at_high_frequency_but_keeps_it_in_bass() {
        let fs = 48_000.0;
        let reference = 4_800;
        let delay = 960; // 20 ms
        let mut ir = vec![0.0; fs as usize];
        ir[reference] = 1.0;
        ir[reference + delay] = 0.5;
        let params = FdwParams {
            cycles: 6.0,
            min_window_s: 0.2,
            schroeder_hz: 500.0,
        };
        let freqs = [125.0, 250.0, 375.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0];

        let response = fdw_response_with_params(&ir, fs, reference as f64, &freqs, &params);
        let levels_db: Vec<f64> = response.iter().copied().map(magnitude_db).collect();
        println!("reflection levels at {freqs:?} Hz: {levels_db:?} dB");

        for &level_db in &levels_db[..3] {
            assert!(
                level_db.abs() > 0.1,
                "low-frequency comb ripple vanished: {levels_db:?}"
            );
        }
        assert!(
            levels_db[0] < 0.0 && levels_db[1] > 0.0 && levels_db[2] < 0.0,
            "expected alternating constructive and destructive interference: {levels_db:?}"
        );
        for &level_db in &levels_db[3..] {
            assert!(
                level_db.abs() <= 0.1,
                "high-frequency reflection leaked through: {levels_db:?}"
            );
        }
    }
}
