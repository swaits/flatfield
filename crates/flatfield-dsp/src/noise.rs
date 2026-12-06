//! The noise under a measured response: what a deconvolved sweep holds where the speaker
//! is silent, per frequency, so a response (or a distortion harmonic) is only believed
//! where it stands clearly above it.
//!
//! An exponential sweep's deconvolution maps steady room noise onto every time slot. After
//! the linear IR has decayed (from [`NOISE_FROM_S`] after its time zero) the deconvolution
//! holds nothing but that noise, at every frequency: the capture is kept until the end
//! reference, 1.25 s after the sweep, so every frequency's part of the inverse filter still
//! lands inside it up to 1.24 s after time zero. The owner's laptop session read the same
//! noise 0.6 s and 2 s after the arrival within about 2 dB
//! (`docs/findings/2026-12-05-laptop-bass.md`).
//!
//! Its power spectral density `S(f)` (per sample, from a Hann-windowed FFT of that stretch,
//! averaged over a 1/3-octave band) then gives the noise any other window `w` of the same
//! deconvolution reads at `f`: `S(f) · Σ w²` (white or slowly varying noise; Bendat &
//! Piersol, *Random Data*, 4th ed., §11.5). So a response read with the frequency-dependent
//! window of [`crate::fdw`] is compared with the noise read through that same window, and
//! a harmonic read through its rectangular window with the noise through that one.
//! See `docs/dsp-rationale.md`, "Too quiet to measure".

use crate::deconv::{FullIr, Ir};
use crate::fdw::{self, FdwParams};
use crate::fft;
use crate::smoothing;

/// A response, or a harmonic, counts as measured only this far above its noise, dB (owner
/// 2026-12-05: "under 10 dB SNR is too quiet to measure"). At 10 dB the noise moves the
/// level by at most ±3.3 dB (`20·log10(1 ± 10^(−10/20))`), and two takes of the same point
/// disagree by up to ~5 dB; at 20 dB, by under 1 dB.
pub const MIN_SNR_DB: f64 = 10.0;

/// A 1/3-octave average within this many dB over [`MIN_SNR_DB`] is borderline (a noise
/// estimate from a few bins is good to about that), and is judged by the level drawn.
pub const BORDERLINE_DB: f64 = 1.0;

/// Where the noise is read, seconds after the IR's time zero: past the decay of a laptop or
/// a living room (RT60 ≤ 0.6 s puts the response 60 dB down by then).
pub const NOISE_FROM_S: f64 = 0.6;

/// The longest stretch read, seconds (the capture's tail covers every frequency to 1.24 s).
pub const NOISE_SPAN_S: f64 = 0.6;

/// Fewest samples a noise estimate is made from (0.1 s at 48 kHz).
const MIN_LEN: usize = 4_800;

/// Noise power spectral density, per sample (`E|X(f)|² = S(f)·Σw²` for any window `w`).
#[derive(Clone, Debug)]
pub struct NoisePsd {
    fs: f64,
    n: usize,
    /// `|FFT|² / Σw²` per bin, `0..=n/2`.
    bins: Vec<f64>,
}

impl NoisePsd {
    /// Estimate from `x` (noise only): Hann-windowed FFT. `None` if `x` is too short.
    #[must_use]
    pub fn of(x: &[f64], fs: f64) -> Option<Self> {
        let len = x.len();
        if len < MIN_LEN {
            return None;
        }
        let w: Vec<f64> = (0..len)
            .map(|i| 0.5 - 0.5 * (std::f64::consts::TAU * i as f64 / len as f64).cos())
            .collect();
        let w2: f64 = w.iter().map(|v| v * v).sum();
        let xw: Vec<f64> = x.iter().zip(&w).map(|(a, b)| a * b).collect();
        let n = fft::next_pow2(len);
        let bins = fft::rfft(&xw, n)
            .iter()
            .map(|c| c.norm_sqr() / w2)
            .collect();
        Some(Self { fs, n, bins })
    }

    /// The stretch of a windowed linear IR from [`NOISE_FROM_S`] after its time zero.
    #[must_use]
    pub fn of_ir_tail(ir: &Ir) -> Option<Self> {
        let from = (ir.t0 + NOISE_FROM_S * ir.fs).ceil().max(0.0) as usize;
        let to = (from + (NOISE_SPAN_S * ir.fs) as usize).min(ir.samples.len());
        Self::of(ir.samples.get(from..to)?, ir.fs)
    }

    /// The stretch of a full deconvolution from [`NOISE_FROM_S`] after the linear IR's
    /// arrival (an index into `full.data`).
    #[must_use]
    pub fn of_full(full: &FullIr, arrival: f64) -> Option<Self> {
        let from = (arrival + NOISE_FROM_S * full.fs).ceil().max(0.0) as usize;
        let to = (from + (NOISE_SPAN_S * full.fs) as usize).min(full.data.len());
        Self::of(full.data.get(from..to)?, full.fs)
    }

    /// Mean density over the 1/3-octave band centred on `f` (at least one bin).
    #[must_use]
    pub fn at(&self, f: f64) -> f64 {
        let edge = 2f64.powf(1.0 / 6.0);
        let bin = |hz: f64| hz * self.n as f64 / self.fs;
        let last = self.bins.len() - 1;
        let lo = (bin(f / edge).ceil() as usize).min(last);
        let hi = (bin(f * edge).floor() as usize).clamp(lo, last);
        self.bins[lo..=hi].iter().sum::<f64>() / (hi - lo + 1) as f64
    }

    /// The noise power a response read with the frequency-dependent window `params`
    /// ([`fdw::fdw_response_with_params`]) holds at each of `freqs`.
    #[must_use]
    pub fn through_fdw(&self, freqs: &[f64], params: &FdwParams) -> Vec<f64> {
        freqs
            .iter()
            .map(|&f| self.at(f) * fdw::window_energy(self.fs, f, params))
            .collect()
    }
}

/// Grid points (of `freqs`) whose response power `power` (as read through the window the
/// noise `noise` was read through) is less than [`MIN_SNR_DB`] above that noise. The
/// 1/3-octave smoothed level decides (a narrow dip inside a measured band is not marked),
/// except where it is borderline, less than [`BORDERLINE_DB`] over the limit: there the
/// level that is drawn, the [`smoothing::variable`] curve (1/48 octave in the bass), must
/// clear it too. The owner's laptop session read 10.2 dB at 1/3 octave and 7.2 dB drawn at
/// 32.7 Hz, a point drawn near the noise and 11 dB under the nearest measured one, alone
/// below the marked bass.
#[must_use]
pub fn too_quiet(freqs: &[f64], power: &[f64], noise: &[f64]) -> Vec<bool> {
    let third = smoothing::fractional_octave(freqs, power, 3.0);
    let drawn = smoothing::variable(freqs, power);
    let k = min_snr_power();
    let k_border = 10f64.powf((MIN_SNR_DB + BORDERLINE_DB) / 10.0);
    third
        .iter()
        .zip(&drawn)
        .zip(noise)
        .map(|((t, d), n)| *t < k * n || (*t < k_border * n && *d < k * n))
        .collect()
}

/// [`MIN_SNR_DB`] as a power ratio.
#[must_use]
pub fn min_snr_power() -> f64 {
    10f64.powf(MIN_SNR_DB / 10.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fdw::fdw_response_with_params;
    use crate::response::log_grid;
    use crate::sim::Rng;

    /// White noise of variance 1: the FDW reading of pure noise matches what
    /// [`NoisePsd::through_fdw`] predicts from a separate stretch, within 1.5 dB on average.
    #[test]
    fn fdw_noise_prediction_matches_a_noise_only_reading() {
        let fs = 48_000.0;
        let mut rng = Rng::new(5);
        let x: Vec<f64> = (0..4 * 48_000).map(|_| rng.gaussian()).collect();
        let psd = NoisePsd::of(&x[..28_800], fs).unwrap();
        let freqs = log_grid(50.0, 16_000.0, 3);
        let p = FdwParams::nearfield();
        let want = psd.through_fdw(&freqs, &p);
        // Average many readings of noise-only stretches at different reference points.
        let mut got = vec![0.0; freqs.len()];
        let refs = [60_000.0, 90_000.0, 120_000.0, 150_000.0];
        for &r in &refs {
            for (g, c) in got
                .iter_mut()
                .zip(fdw_response_with_params(&x, fs, r, &freqs, &p))
            {
                *g += c.norm_sqr() / refs.len() as f64;
            }
        }
        let err: Vec<f64> = got
            .iter()
            .zip(&want)
            .map(|(g, w)| 10.0 * (g / w).log10())
            .collect();
        let mean = err.iter().sum::<f64>() / err.len() as f64;
        println!("noise reading vs prediction: mean {mean:+.2} dB, {err:.1?}");
        assert!(mean.abs() < 1.5, "mean {mean:+.2} dB");
    }
}
