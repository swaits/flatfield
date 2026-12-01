//! Exponential sine sweep (ESS) and its inverse filter, after A. Farina, "Simultaneous
//! measurement of impulse response and distortion with a swept-sine technique" (AES 108th
//! Convention, 2000).
//!
//! `x(t) = A · w(t) · sin(2π f1 L (e^{t/L} − 1))`, `L = T / ln(f2/f1)`, instantaneous
//! frequency `f1 e^{t/L}`. The inverse filter is the time-reversed sweep with an
//! exponential envelope `e^{−t/L}` (−6 dB/octave), which flattens the sweep's pink
//! spectrum, scaled so that sweep ⊛ inverse has unity gain in the band.
//!
//! Everything is a pure function of [`SweepParams`], so a session stores only the params
//! and regenerates the audio bit-exactly.

use crate::fft;
use std::f64::consts::PI;

/// Parameters that fully define a sweep. Frequencies in Hz.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SweepParams {
    pub f1: f64,
    pub f2: f64,
    /// Sweep length in samples.
    pub len: usize,
    pub fs: f64,
    /// Raised-cosine fade-in length in samples.
    pub fade_in: usize,
    /// Raised-cosine fade-out length in samples.
    pub fade_out: usize,
    /// Peak amplitude (full scale = 1.0).
    pub amplitude: f64,
}

impl SweepParams {
    /// Sweep rate constant `L = T / ln(f2/f1)` in seconds.
    pub fn rate(&self) -> f64 {
        (self.len as f64 / self.fs) / (self.f2 / self.f1).ln()
    }

    /// Time (seconds) by which the k-th harmonic IR precedes the linear IR after
    /// deconvolution: `L · ln(k)`.
    pub fn harmonic_offset_s(&self, k: usize) -> f64 {
        self.rate() * (k as f64).ln()
    }

    /// Same as [`Self::harmonic_offset_s`] in (fractional) samples.
    pub fn harmonic_offset_samples(&self, k: usize) -> f64 {
        self.harmonic_offset_s(k) * self.fs
    }

    /// Instantaneous frequency (Hz) at sample `n`.
    pub fn freq_at(&self, n: f64) -> f64 {
        self.f1 * (n / (self.fs * self.rate())).exp()
    }
}

/// A generated sweep and its inverse filter.
#[derive(Clone, Debug)]
pub struct Sweep {
    pub params: SweepParams,
    pub signal: Vec<f64>,
    pub inverse: Vec<f64>,
}

fn fade(n: usize, len: usize, fade_in: usize, fade_out: usize) -> f64 {
    let mut g = 1.0;
    if fade_in > 0 && n < fade_in {
        g *= 0.5 - 0.5 * (PI * n as f64 / fade_in as f64).cos();
    }
    let from_end = len - 1 - n;
    if fade_out > 0 && from_end < fade_out {
        g *= 0.5 - 0.5 * (PI * from_end as f64 / fade_out as f64).cos();
    }
    g
}

impl Sweep {
    /// Generate the sweep and inverse filter from `params`.
    pub fn new(params: SweepParams) -> Self {
        let p = params;
        assert!(
            p.f1 > 0.0 && p.f2 > p.f1 && p.f2 <= p.fs / 2.0,
            "bad sweep band"
        );
        assert!(
            p.len >= 16 && p.fade_in + p.fade_out <= p.len,
            "bad sweep length"
        );
        let l = p.rate();
        let k = 2.0 * PI * p.f1 * l;
        let signal: Vec<f64> = (0..p.len)
            .map(|n| {
                let t = n as f64 / p.fs;
                p.amplitude
                    * fade(n, p.len, p.fade_in, p.fade_out)
                    * (k * ((t / l).exp() - 1.0)).sin()
            })
            .collect();
        let mut inverse: Vec<f64> = (0..p.len)
            .map(|n| signal[p.len - 1 - n] * (-(n as f64) / (p.fs * l)).exp())
            .collect();
        // Normalize: mean |X·Inv| over a band well inside [f1, f2] is set to 1.
        let nfft = fft::next_pow2(2 * p.len);
        let xs = fft::rfft(&signal, nfft);
        let is = fft::rfft(&inverse, nfft);
        let lo = (p.f1 * 4.0).max(p.f1);
        let hi = (p.f2 / 4.0).max(lo * 2.0);
        let (mut sum, mut cnt) = (0.0, 0usize);
        for (i, (a, b)) in xs.iter().zip(&is).enumerate() {
            let f = i as f64 * p.fs / nfft as f64;
            if f >= lo && f <= hi {
                sum += (a * b).norm();
                cnt += 1;
            }
        }
        let scale = cnt as f64 / sum;
        inverse.iter_mut().for_each(|v| *v *= scale);
        Sweep {
            params,
            signal,
            inverse,
        }
    }

    /// Index of time zero (the linear IR) in the full deconvolution output.
    pub fn zero_index(&self) -> usize {
        self.params.len - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> SweepParams {
        SweepParams {
            f1: 20.0,
            f2: 20_000.0,
            len: 1 << 14,
            fs: 48_000.0,
            fade_in: 256,
            fade_out: 256,
            amplitude: 0.5,
        }
    }

    #[test]
    fn regenerates_bit_exactly() {
        let a = Sweep::new(params());
        let b = Sweep::new(params());
        assert!(
            a.signal
                .iter()
                .zip(&b.signal)
                .all(|(x, y)| x.to_bits() == y.to_bits())
        );
        assert!(
            a.inverse
                .iter()
                .zip(&b.inverse)
                .all(|(x, y)| x.to_bits() == y.to_bits())
        );
    }

    #[test]
    fn amplitude_and_ends() {
        let s = Sweep::new(params());
        let peak = s.signal.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        assert!(peak <= 0.5 + 1e-12 && peak > 0.49);
        assert_eq!(s.signal[0], 0.0);
        assert!(s.signal[s.signal.len() - 1].abs() < 1e-3);
    }

    #[test]
    fn harmonic_offsets() {
        let p = params();
        assert_eq!(p.harmonic_offset_s(1), 0.0);
        let expect = (p.len as f64 / p.fs) * 2f64.ln() / 1000f64.ln();
        assert!((p.harmonic_offset_s(2) - expect).abs() < 1e-12);
        assert!((p.freq_at(0.0) - 20.0).abs() < 1e-12);
        assert!((p.freq_at(p.len as f64) - 20_000.0).abs() < 1e-6);
    }
}
