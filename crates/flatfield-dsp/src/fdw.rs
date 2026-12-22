//! Frequency-dependent windowing of impulse responses.
//!
//! The returned phase is referenced to `ref_index`: an ideal impulse at that
//! index has unit response at every frequency. Windows are asymmetric Hann
//! windows, with a short fade-in before the sound's first arrival and a longer
//! decay after it. This keeps the direct sound at unit gain while rejecting late
//! arrivals.
//!
//! The fade-in ends at the sound's first arrival, not at `ref_index`, and the weight stays
//! one from there through `ref_index`: callers pass the timing reference, which sits on
//! the impulse's peak, and a speaker's first sound can lead its peak by more than the
//! fade-in (0.14–0.22 ms on the owner's laptop, where the fade-in at 2.8 kHz is 0.21 ms). Dropping that first arrival let the later ones cancel into a
//! false null 4–15 dB deeper than the room-free reading
//! (`docs/findings/2026-12-06-first-arrival.md`).

use crate::onset;

use num_complex::Complex;
use std::f64::consts::TAU;

/// Parameters for [`fdw_response_with_params`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FdwParams {
    /// Number of cycles retained above the Schroeder transition.
    pub cycles: f64,
    /// Bass window length below the Schroeder transition, in seconds (never shorter than
    /// `cycles / f`).
    pub min_window_s: f64,
    /// Centre of the one-octave transition to the long bass window, in hertz. Set to zero
    /// to disable it.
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
/// Above the Schroeder transition, total window length is `cycles / f` seconds;
/// below it, `max(min_window_s, cycles / f)`, so the bass response includes the
/// room's steady-state behavior. The two are crossfaded (in log length) over the
/// octave centred on `schroeder_hz`, so the response has no step there. Ten
/// percent of each window precedes the reference, but the fade-in ends at the first
/// arrival if that comes earlier (see the module docs); but each side is at least four
/// periods of `fs/2 − f`, so an arrival at a fractional sample position keeps its
/// own sinc tails. Both sides use Hann half-windows, with unit weight from the first
/// arrival through the reference. The DFT is evaluated directly at each requested frequency.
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

    let anchor = window_anchor(ir, fs, ref_index);
    freqs
        .iter()
        .map(|&frequency| response_at_frequency(ir, fs, ref_index, anchor, frequency, params))
        .collect()
}

/// How far either side of `ref_index` the first arrival is looked for, s.
pub const ANCHOR_SEARCH_S: f64 = 1.0e-3;

/// Where the fade-in ends: the onset ([`onset::onset_index`], the same reference the
/// room-free gate starts from) of the sound within [`ANCHOR_SEARCH_S`] of `ref_index`,
/// never later than `ref_index`. The search stays local so a louder later arrival, or
/// noise elsewhere in the IR, cannot move the window off the direct sound.
fn window_anchor(ir: &[f64], fs: f64, ref_index: f64) -> f64 {
    let span = ANCHOR_SEARCH_S * fs;
    let lo = (ref_index - span).floor().max(0.0) as usize;
    let hi = ((ref_index + span).ceil() as usize + 1).min(ir.len());
    if lo >= hi {
        return ref_index;
    }
    let local = onset::onset_index_bridged(
        &ir[lo..hi],
        onset::DEFAULT_THRESHOLD_DB,
        onset::BRIDGE_S * fs,
    );
    if local.is_finite() {
        (lo as f64 + local).min(ref_index)
    } else {
        ref_index
    }
}

fn response_at_frequency(
    ir: &[f64],
    fs: f64,
    ref_index: f64,
    anchor: f64,
    frequency: f64,
    params: &FdwParams,
) -> Complex<f64> {
    if ir.is_empty() {
        return Complex::new(0.0, 0.0);
    }

    let window_s = window_seconds(frequency, params);
    // Each side is at least EDGE_CYCLES periods of the distance to Nyquist: a sampled IR
    // of a band-limited arrival at a fractional position has sinc tails on both sides,
    // and cutting them short smears the spectrum's edge at Nyquist down into the top
    // octave (−3.6 dB at 20 kHz for a half-sample delay with a 6-cycle window).
    let edge_s = if frequency < fs / 2.0 {
        (EDGE_CYCLES / (fs / 2.0 - frequency)).min(params.min_window_s)
    } else {
        params.min_window_s
    };
    let pre_s = (window_s * 0.1).max(edge_s);
    let post_s = (window_s * 0.9).max(edge_s);
    let first_f = (anchor - pre_s * fs).ceil().max(0.0);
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
        let index = (first + offset) as f64;
        let weight = if index < anchor {
            let phase = ((index - anchor) / fs + pre_s) / pre_s;
            0.5 * (1.0 - (std::f64::consts::PI * phase).cos())
        } else if index <= ref_index {
            1.0
        } else {
            let time_s = (index - ref_index) / fs;
            0.5 * (1.0 + (std::f64::consts::PI * time_s / post_s).cos())
        };
        sum += sample * weight * phasor;
        phasor *= step;
    }

    sum
}

/// Sum of the squared weights of the window [`fdw_response_with_params`] reads `frequency`
/// with (not cut short by the IR's ends, and with no sound leading the reference, which
/// would add one per sample of lead): what white noise of unit variance per sample adds
/// to the response's power there.
#[must_use]
pub fn window_energy(fs: f64, frequency: f64, params: &FdwParams) -> f64 {
    let window_s = window_seconds(frequency, params);
    let edge_s = if frequency < fs / 2.0 {
        (EDGE_CYCLES / (fs / 2.0 - frequency)).min(params.min_window_s)
    } else {
        params.min_window_s
    };
    let pre_s = (window_s * 0.1).max(edge_s);
    let post_s = (window_s * 0.9).max(edge_s);
    // A Hann half-window's squared weights average 3/8.
    0.375 * fs * (pre_s + post_s)
}

/// Minimum length of each side of the window, in periods of `fs/2 − f`.
const EDGE_CYCLES: f64 = 4.0;

/// Total window length at `frequency`: `cycles / f`, crossfaded in log length over one
/// octave centred on `schroeder_hz` (raised cosine in log2 f) to the bass window
/// `max(min_window_s, cycles / f)`. Continuous, never shorter than `cycles / f`, and
/// non-increasing with frequency.
fn window_seconds(frequency: f64, params: &FdwParams) -> f64 {
    if frequency == 0.0 {
        return params.min_window_s;
    }
    let cycles_s = params.cycles / frequency;
    if params.schroeder_hz == 0.0 {
        return cycles_s;
    }
    let bass_s = params.min_window_s.max(cycles_s);
    let x = (frequency / params.schroeder_hz).log2();
    let bass_weight = if x <= -0.5 {
        1.0
    } else if x >= 0.5 {
        0.0
    } else {
        0.5 - 0.5 * (std::f64::consts::PI * x).sin()
    };
    cycles_s.powf(1.0 - bass_weight) * bass_s.powf(bass_weight)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::response::log_grid;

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

    fn sinc_ir(len: usize, t0: f64) -> Vec<f64> {
        (0..len)
            .map(|n| {
                let x = std::f64::consts::PI * (n as f64 - t0);
                if x == 0.0 { 1.0 } else { x.sin() / x }
            })
            .collect()
    }

    #[test]
    fn fractional_delay_impulse_is_flat_to_20_khz() {
        let fs = 48_000.0;
        let freqs = log_grid(20.0, 20_000.0, 24);
        let mut worst = (0.0f64, 0.0, 0.0, "");
        for (name, params) in [
            ("nearfield", FdwParams::nearfield()),
            ("rooms", FdwParams::rooms()),
        ] {
            for frac in [0.0, 0.25, 0.5, 0.75] {
                let t0 = 4_800.0 + frac;
                let ir = sinc_ir(fs as usize + 9_600, t0);
                let r = fdw_response_with_params(&ir, fs, t0, &freqs, &params);
                for (&f, &v) in freqs.iter().zip(&r) {
                    let e = magnitude_db(v);
                    if e.abs() > worst.0.abs() {
                        worst = (e, f, frac, name);
                    }
                }
            }
        }
        println!(
            "fractional-delay impulse: worst {:+.4} dB at {:.0} Hz (delay +{} sample, {})",
            worst.0, worst.1, worst.2, worst.3
        );
        assert!(worst.0.abs() <= 0.05, "{worst:?}");
    }

    #[test]
    fn window_length_is_continuous_and_never_shrinks_toward_bass() {
        let grid = log_grid(20.0, 20_000.0, 192);
        for params in [
            FdwParams::nearfield(),
            FdwParams::rooms(),
            // cycles / schroeder (60 ms) is longer than the fixed bass window (20 ms).
            FdwParams {
                cycles: 15.0,
                min_window_s: 0.02,
                schroeder_hz: 250.0,
            },
        ] {
            let w: Vec<f64> = grid.iter().map(|&f| window_seconds(f, &params)).collect();
            let worst_step = w
                .windows(2)
                .map(|p| (p[0] / p[1]).ln().abs())
                .fold(0.0, f64::max);
            println!(
                "{params:?}: largest window step between 1/192-oct points ×{:.3}",
                worst_step.exp()
            );
            assert!(
                w.windows(2).all(|p| p[1] <= p[0]),
                "window grows with frequency"
            );
            // A pure cycles/f window changes by 2^(1/192) per step; allow a few times that.
            assert!(worst_step < 0.05, "window jumps by ×{}", worst_step.exp());
            assert!(
                w.iter()
                    .zip(&grid)
                    .all(|(&s, &f)| s >= params.cycles / f * 0.999)
            );
        }
    }

    #[test]
    fn reflection_response_has_no_step_at_schroeder() {
        let fs = 48_000.0;
        let reference = 4_800;
        let mut ir = vec![0.0; fs as usize * 2];
        ir[reference] = 1.0;
        ir[reference + (0.026 * fs) as usize] = 0.5;
        let freqs = log_grid(100.0, 400.0, 192);
        let r =
            fdw_response_with_params(&ir, fs, reference as f64, &freqs, &FdwParams::nearfield());
        let db: Vec<f64> = r.iter().copied().map(magnitude_db).collect();
        // Steepest slope (dB/Hz) between neighbouring points within [lo, hi) Hz.
        let max_step = |lo: f64, hi: f64| {
            db.windows(2)
                .zip(freqs.windows(2))
                .filter(|(_, f)| f[0] >= lo && f[0] < hi)
                .map(|(p, f)| ((p[1] - p[0]).abs() / (f[1] - f[0]), f[0]))
                .fold((0.0, 0.0), |a, b| if b.0 > a.0 { b } else { a })
        };
        // Below the transition the full comb is in the window; its own slope bounds how
        // fast the response may change anywhere in the transition.
        let (comb, _) = max_step(100.0, 170.0);
        let (step, at) = max_step(170.0, 400.0);
        println!(
            "26 ms reflection: steepest slope {step:.3} dB/Hz at {at:.1} Hz \
             (comb's own slope below the transition {comb:.3} dB/Hz)"
        );
        assert!(step <= comb * 1.1, "{step} dB/Hz at {at} Hz");
    }

    #[test]
    fn window_energy_matches_empirical_white_noise_power() {
        let fs = 48_000.0;
        let params = FdwParams::nearfield();
        let f = 1_000.0;
        let expect = window_energy(fs, f, &params);
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            if (seed & 1) == 0 { 1.0 } else { -1.0 }
        };
        let trials = 512usize;
        let mut sum_pwr = 0.0;
        let mut buf = vec![0.0; 1_200];
        for _ in 0..trials {
            for v in &mut buf[200..] {
                *v = next();
            }
            sum_pwr += fdw_response_with_params(&buf, fs, 200.0, &[f], &params)[0].norm_sqr();
        }
        let empirical = sum_pwr / trials as f64;
        // Signal starts at `ref_index`, so only the post-reference half (0.9 of the window) sees noise.
        let post_expect = 0.9 * expect;
        let rel_err = (empirical - post_expect).abs() / post_expect;
        assert!(
            rel_err < 0.12,
            "empirical {empirical:.2} vs expected {post_expect:.2}"
        );
    }
}
