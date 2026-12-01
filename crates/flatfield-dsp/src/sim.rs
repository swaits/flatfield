//! Synthetic "speaker + room + mic" harness (SPEC §10). Every piece is known, so the
//! exact complex response of the linear system is available analytically for asserting.
//!
//! Signal chain, in order:
//! 1. optional memoryless nonlinearity `y = x + c2·x² + c3·x³` (driver distortion);
//! 2. speaker: biquad cascade (TDF-II) × gain;
//! 3. room modes: biquad cascade;
//! 4. reflections `1 + Σ gᵢ e^{−jωdᵢ}` and pure latency `e^{−jωτ}`, both applied exactly
//!    in the frequency domain (fractional delays are band-limited);
//! 5. optional clock drift: the mic clock runs `ppm` fast, so the capture is resampled with
//!    a Kaiser-windowed sinc interpolator;
//! 6. optional additive white Gaussian noise at a given SNR.

use crate::biquad::{Cascade, FilterSpec};
use crate::fft;
use num_complex::Complex64;
use std::f64::consts::PI;

/// A discrete reflection: delayed, scaled copy of the direct sound.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reflection {
    pub delay_s: f64,
    pub gain: f64,
}

/// Memoryless polynomial nonlinearity `y = x + c2·x² + c3·x³`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Nonlinearity {
    pub c2: f64,
    pub c3: f64,
}

/// A known synthetic measurement system.
#[derive(Clone, Debug)]
pub struct SimSystem {
    pub fs: f64,
    pub speaker: Cascade,
    /// Linear gain applied after the speaker cascade.
    pub gain: f64,
    pub room_modes: Cascade,
    pub reflections: Vec<Reflection>,
    /// Pure latency (integer + fractional samples allowed), seconds.
    pub latency_s: f64,
    pub nonlinearity: Option<Nonlinearity>,
    /// Signal-to-noise ratio of the capture, dB (`None` = noiseless).
    pub snr_db: Option<f64>,
    /// Mic clock error, parts per million (positive = mic clock fast).
    pub drift_ppm: f64,
    pub seed: u64,
}

impl SimSystem {
    /// A flat, delay-free, noiseless system (identity).
    pub fn flat(fs: f64) -> Self {
        SimSystem {
            fs,
            speaker: Cascade::default(),
            gain: 1.0,
            room_modes: Cascade::default(),
            reflections: Vec::new(),
            latency_s: 0.0,
            nonlinearity: None,
            snr_db: None,
            drift_ppm: 0.0,
            seed: 1,
        }
    }

    /// A laptop-ish speaker on a desk in a small room: 2nd-order HP at 150 Hz, a
    /// resonance bump, a crossover-like dip, HF shelf and LP, two room modes, three early
    /// reflections, 12.3456 ms latency, 60 dB SNR.
    pub fn laptop(fs: f64) -> Self {
        let speaker = Cascade::from_specs(
            &[
                FilterSpec::Highpass { f0: 150.0, q: 0.8 },
                FilterSpec::Peaking {
                    f0: 900.0,
                    q: 2.0,
                    gain_db: 6.0,
                },
                FilterSpec::Peaking {
                    f0: 4_000.0,
                    q: 3.0,
                    gain_db: -5.0,
                },
                FilterSpec::HighShelf {
                    f0: 10_000.0,
                    q: 0.7,
                    gain_db: -3.0,
                },
                FilterSpec::Lowpass {
                    f0: 18_000.0,
                    q: 0.7,
                },
            ],
            fs,
        );
        let room_modes = Cascade::from_specs(
            &[
                FilterSpec::Peaking {
                    f0: 45.0,
                    q: 8.0,
                    gain_db: 8.0,
                },
                FilterSpec::Peaking {
                    f0: 110.0,
                    q: 6.0,
                    gain_db: 5.0,
                },
            ],
            fs,
        );
        SimSystem {
            fs,
            speaker,
            gain: 0.5,
            room_modes,
            reflections: vec![
                Reflection {
                    delay_s: 1.1e-3,
                    gain: 0.4,
                },
                Reflection {
                    delay_s: 3.7e-3,
                    gain: 0.25,
                },
                Reflection {
                    delay_s: 7.9e-3,
                    gain: 0.15,
                },
            ],
            latency_s: 12.3456e-3,
            nonlinearity: None,
            snr_db: Some(60.0),
            drift_ppm: 0.0,
            seed: 1,
        }
    }

    /// Exact complex response of the linear part at `f` Hz (excludes nonlinearity,
    /// noise and drift).
    pub fn true_response(&self, f: f64) -> Complex64 {
        let w = 2.0 * PI * f;
        let refl = self
            .reflections
            .iter()
            .fold(Complex64::new(1.0, 0.0), |acc, r| {
                acc + Complex64::from_polar(r.gain, -w * r.delay_s)
            });
        self.speaker.response(f)
            * self.gain
            * self.room_modes.response(f)
            * refl
            * Complex64::from_polar(1.0, -w * self.latency_s)
    }

    /// Play `stimulus` through the system and return the capture: the stimulus length
    /// plus `tail` samples (more if drift stretches it).
    pub fn run(&self, stimulus: &[f64], tail: usize) -> Vec<f64> {
        let len = stimulus.len() + tail;
        let mut y = vec![0.0; len];
        y[..stimulus.len()].copy_from_slice(stimulus);
        if let Some(nl) = self.nonlinearity {
            for v in y.iter_mut().take(stimulus.len()) {
                let x = *v;
                *v = x + nl.c2 * x * x + nl.c3 * x * x * x;
            }
        }
        self.speaker.process(&mut y);
        self.room_modes.process(&mut y);
        y.iter_mut().for_each(|v| *v *= self.gain);

        let max_delay = self
            .reflections
            .iter()
            .map(|r| r.delay_s)
            .fold(0.0f64, f64::max)
            + self.latency_s;
        let n = fft::next_pow2(len + (max_delay * self.fs).ceil() as usize + 4096);
        let mut spec = fft::rfft(&y, n);
        for (i, c) in spec.iter_mut().enumerate() {
            let w = 2.0 * PI * i as f64 / n as f64; // radians per sample
            let refl = self
                .reflections
                .iter()
                .fold(Complex64::new(1.0, 0.0), |acc, r| {
                    acc + Complex64::from_polar(r.gain, -w * r.delay_s * self.fs)
                });
            *c *= refl * Complex64::from_polar(1.0, -w * self.latency_s * self.fs);
        }
        let mut y = fft::irfft(&spec, n);
        y.truncate(len);

        if self.drift_ppm != 0.0 {
            y = apply_drift(&y, self.drift_ppm);
        }
        if let Some(snr) = self.snr_db {
            let m = stimulus.len().min(y.len());
            let rms = (y[..m].iter().map(|v| v * v).sum::<f64>() / m as f64).sqrt();
            let sigma = rms * 10f64.powf(-snr / 20.0);
            let mut rng = Rng::new(self.seed);
            y.iter_mut().for_each(|v| *v += sigma * rng.gaussian());
        }
        y
    }
}

/// Half-width (taps per side) of the drift resampler's windowed-sinc kernel.
pub const RESAMPLE_HALF_WIDTH: isize = 48;
const KAISER_BETA: f64 = 10.0;

fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, q) = (1.0, 1.0, x * x / 4.0);
    for k in 1..64 {
        term *= q / (k * k) as f64;
        sum += term;
        if term < sum * 1e-17 {
            break;
        }
    }
    sum
}

/// Kaiser window `w(r)` for `r ∈ [0, 1]`, tabulated on `r²` (linear interpolation).
struct KaiserTable(Vec<f64>);

impl KaiserTable {
    const N: usize = 1 << 16;

    fn new() -> Self {
        let norm = bessel_i0(KAISER_BETA);
        KaiserTable(
            (0..=Self::N)
                .map(|i| {
                    let r2 = i as f64 / Self::N as f64;
                    bessel_i0(KAISER_BETA * (1.0 - r2).max(0.0).sqrt()) / norm
                })
                .collect(),
        )
    }

    fn at_r2(&self, r2: f64) -> f64 {
        let p = r2 * Self::N as f64;
        let i = p.floor() as usize;
        if i >= Self::N {
            return self.0[Self::N];
        }
        let fr = p - i as f64;
        self.0[i] * (1.0 - fr) + self.0[i + 1] * fr
    }
}

fn interpolate_with(x: &[f64], t: f64, table: &KaiserTable) -> f64 {
    let base = t.floor() as isize;
    let frac = t - base as f64;
    let hw = RESAMPLE_HALF_WIDTH;
    if frac == 0.0 {
        return if base >= 0 && (base as usize) < x.len() {
            x[base as usize]
        } else {
            0.0
        };
    }
    // sin(π(t − k)) = sin(π·frac) · (−1)^(base − k)
    let s0 = (PI * frac).sin();
    let mut acc = 0.0;
    for k in (base - hw + 1)..=(base + hw) {
        if k < 0 || k as usize >= x.len() {
            continue;
        }
        let d = t - k as f64;
        let r = d / hw as f64;
        let sign = if (base - k) % 2 == 0 { 1.0 } else { -1.0 };
        acc += x[k as usize] * sign * s0 / (PI * d) * table.at_r2(r * r);
    }
    acc
}

/// Band-limited value of `x` at fractional index `t` (Kaiser-windowed sinc, β = 10,
/// 48 taps per side).
pub fn interpolate(x: &[f64], t: f64) -> f64 {
    interpolate_with(x, t, &KaiserTable::new())
}

/// Simulate a mic clock running `ppm` fast relative to the playback clock: output sample
/// `n` is the input signal at index `n / (1 + ppm·1e-6)`. Output length is
/// `round(len · (1 + ppm·1e-6))`.
pub fn apply_drift(x: &[f64], ppm: f64) -> Vec<f64> {
    let ratio = 1.0 + ppm * 1e-6;
    let out_len = (x.len() as f64 * ratio).round() as usize;
    let table = KaiserTable::new();
    (0..out_len)
        .map(|n| interpolate_with(x, n as f64 / ratio, &table))
        .collect()
}

/// Deterministic SplitMix64 generator with Box–Muller Gaussian samples.
#[derive(Clone, Debug)]
pub struct Rng {
    state: u64,
    spare: Option<f64>,
}

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng {
            state: seed,
            spare: None,
        }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in (0, 1).
    pub fn uniform(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64 + 0.5) / (1u64 << 53) as f64
    }

    /// Standard normal sample.
    pub fn gaussian(&mut self) -> f64 {
        if let Some(s) = self.spare.take() {
            return s;
        }
        let (u1, u2) = (self.uniform(), self.uniform());
        let r = (-2.0 * u1.ln()).sqrt();
        let (s, c) = (2.0 * PI * u2).sin_cos();
        self.spare = Some(r * s);
        r * c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_system_is_identity() {
        let sim = SimSystem::flat(48_000.0);
        let x: Vec<f64> = (0..1000)
            .map(|i| ((i * 31) % 17) as f64 / 17.0 - 0.5)
            .collect();
        let y = sim.run(&x, 10);
        for (a, b) in x.iter().zip(&y) {
            assert!((a - b).abs() < 1e-12);
        }
    }

    #[test]
    fn integer_latency_shifts() {
        let mut sim = SimSystem::flat(48_000.0);
        sim.latency_s = 7.0 / 48_000.0;
        let mut x = vec![0.0; 64];
        x[2] = 1.0;
        let y = sim.run(&x, 16);
        assert!((y[9] - 1.0).abs() < 1e-9);
        assert!(y[8].abs() < 1e-9);
    }

    #[test]
    fn gaussian_has_unit_variance() {
        let mut r = Rng::new(42);
        let n = 100_000;
        let v: Vec<f64> = (0..n).map(|_| r.gaussian()).collect();
        let mean = v.iter().sum::<f64>() / n as f64;
        let var = v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n as f64;
        assert!(mean.abs() < 0.02 && (var - 1.0).abs() < 0.02);
    }
}
