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
//!
//! A sweep is linear in its amplitude (and its inverse filters in `1/amplitude`), so each
//! shape (every parameter but the amplitude) is built once at amplitude 1 and every level
//! is that sweep scaled.

use crate::fft;
use std::f64::consts::PI;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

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
    /// Below this frequency the sweep plays quieter, 6 dB per octave ([`taper_gain`]),
    /// to spare small drivers over-excursion; 0 = none (sweeps saved before it).
    pub taper_hz: f64,
}

/// Every setup's sweep starts here (owner 2026-12-04: one range for every setup).
pub const SWEEP_F1_HZ: f64 = 10.0;
/// The sweep plays quieter below this (docs/dsp-rationale.md, "One sweep range").
pub const SWEEP_TAPER_HZ: f64 = 40.0;

/// Amplitude of a sweep with taper corner `taper_hz` at `f`: 1 above the corner, `f /
/// taper_hz` below it (6 dB per octave, −12 dB at 10 Hz for a 40 Hz corner).
#[must_use]
pub fn taper_gain(taper_hz: f64, f: f64) -> f64 {
    if taper_hz > 0.0 && f < taper_hz {
        (f / taper_hz).max(0.0)
    } else {
        1.0
    }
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

    /// SPEC §5.1 sweep, the same for every setup: 10 Hz–20 kHz, quieter below 40 Hz
    /// ([`taper_gain`]), 2^18 samples (≈5.5 s at 48 kHz), 50 ms fade-in, 2 ms fade-out (a
    /// longer fade-out starves the last few hundred Hz below `f2` and costs ~1 dB at
    /// exactly 20 kHz), −6 dBFS peak.
    pub fn laptop(fs: f64) -> Self {
        Self::preset(SWEEP_F1_HZ, fs)
    }

    /// The room sweep: the same sweep as [`Self::laptop`] (one range for every setup).
    pub fn room(fs: f64) -> Self {
        Self::preset(SWEEP_F1_HZ, fs)
    }

    fn preset(f1: f64, fs: f64) -> Self {
        SweepParams {
            taper_hz: SWEEP_TAPER_HZ,
            f1,
            f2: 20_000.0,
            len: 1 << 18,
            fs,
            fade_in: (0.05 * fs) as usize,
            fade_out: (0.002 * fs) as usize,
            amplitude: 0.5,
        }
    }

    /// Instantaneous frequency (Hz) at sample `n`.
    pub fn freq_at(&self, n: f64) -> f64 {
        self.f1 * (n / (self.fs * self.rate())).exp()
    }
}

/// A generated sweep and its two inverse filters. Read them, never edit them:
/// deconvolution uses the spectrum shared by every sweep of the same shape.
#[derive(Clone, Debug)]
pub struct Sweep {
    pub params: SweepParams,
    pub signal: Vec<f64>,
    /// Farina time-domain inverse (time-reversed sweep with −6 dB/oct envelope).
    /// Time zero of `signal ⊛ inverse` is at [`Sweep::zero_index`].
    pub inverse: Vec<f64>,
    /// Frequency-domain regularized inverse (see [`regularized_inverse`]); the default
    /// for deconvolution. Time zero of `signal ⊛ regularized` is at `regularized_zero`.
    pub regularized: Vec<f64>,
    pub regularized_zero: usize,
}

/// Octave span of the raised-cosine (in log frequency) band-edge roll-off of the
/// regularized inverse, below `f1` and above `f2`.
pub const EDGE_OCTAVES_LO: f64 = 1.0;
pub const EDGE_OCTAVES_HI: f64 = 0.25;
/// In-band regularization relative to the sweep's nominal `|X|²` (−30 dB). Exact division
/// (≈0) also inverts the sweep's fine in-band Fresnel ripple, which puts faint echoes of
/// each harmonic IR into its neighbours' windows (±0.5 dB H3 error observed at −80 dB);
/// −30 dB suppresses that while still flattening the band edges. The uniform
/// `1/(1 + REG_IN_BAND)` gain it leaves is compensated.
pub const REG_IN_BAND: f64 = 1e-3;
/// Out-of-band regularization relative to the sweep's nominal `|X|²` at the nearer band
/// edge (0 dB): the inverse's gain outside the band never exceeds its gain at the edge,
/// so noise and distortion products there (e.g. the slow envelope of `x²`) are not
/// amplified into the harmonic windows.
pub const REG_OUT_OF_BAND: f64 = 1.0;

/// Target band of the regularized inverse: 1 on `[f1, f2]`, raised-cosine roll-off in
/// log frequency to 0 over `EDGE_OCTAVES_LO` below `f1` and `EDGE_OCTAVES_HI` above
/// `f2` (capped below Nyquist).
pub fn band_target(p: &SweepParams, f: f64) -> f64 {
    let lo0 = p.f1 * 2f64.powf(-EDGE_OCTAVES_LO);
    let hi1 = (p.f2 * 2f64.powf(EDGE_OCTAVES_HI)).min(p.fs / 2.0);
    let rc = |x: f64| 0.5 - 0.5 * (PI * x.clamp(0.0, 1.0)).cos();
    if f <= lo0 || f >= hi1 {
        0.0
    } else if f < p.f1 {
        rc((f / lo0).ln() / (p.f1 / lo0).ln())
    } else if f <= p.f2 || hi1 <= p.f2 {
        1.0
    } else {
        rc((hi1 / f).ln() / (hi1 / p.f2).ln())
    }
}

/// Frequency-domain regularized inverse of `signal`:
/// `Inv(f) = D(f) · X*(f) / (|X(f)|² + β(f))`, with `D` = [`band_target`] and a
/// frequency-dependent regularization `β(f) = S(f)·(REG_IN_BAND + REG_OUT_OF_BAND·(1 − D(f)))`
/// (Kirkeby & Nelson style). `S(f) = c / clamp(f, f1, f2)` is the sweep's nominal pink
/// power spectrum, with `c` the median of `|X(f)|²·f` over `[2·f1, f2/2]`. Because it divides by the actual sweep spectrum, the
/// fade-in and the Fresnel ripple at the sweep's band edges are removed exactly, so the
/// response is flat right down to `f1`; the Farina inverse only approximates `1/X`. Its
/// phase is that of `X*`, so harmonic IRs still land at `−L·ln k` as with Farina.
///
/// Returns the filter (length `4·next_pow2(len)`, the time-reversed sweep placed one
/// quarter in so band-edge ringing on both sides fits without circular wrap) and its
/// time-zero index.
pub fn regularized_inverse(p: &SweepParams, signal: &[f64]) -> (Vec<f64>, usize) {
    let n = 4 * fft::next_pow2(p.len);
    let pad = n / 4;
    let xs = fft::rfft(signal, n);
    let bin = |f: f64| ((f * n as f64 / p.fs) as usize).min(xs.len() - 1);
    let (b_lo, b_hi) = (bin(2.0 * p.f1), bin(p.f2 / 2.0).max(bin(2.0 * p.f1) + 1));
    let mut pf: Vec<f64> = (b_lo..b_hi)
        .map(|i| xs[i].norm_sqr() * (i as f64 * p.fs / n as f64))
        .collect();
    pf.sort_by(f64::total_cmp);
    let c = pf[pf.len() / 2];
    // Time-reversed sweep delayed by `pad`: R(f) = X*(f)·e^{−jω(len−1+pad)}.
    let shift = (p.len - 1 + pad) as f64;
    let spec: Vec<_> = xs
        .iter()
        .enumerate()
        .map(|(i, x)| {
            let f = i as f64 * p.fs / n as f64;
            let w = 2.0 * PI * i as f64 / n as f64;
            let d = band_target(p, f);
            if d == 0.0 {
                return num_complex::Complex64::new(0.0, 0.0);
            }
            let taper = taper_gain(p.taper_hz, f.clamp(p.f1, p.f2)).powi(2);
            let beta =
                c * taper / f.clamp(p.f1, p.f2) * (REG_IN_BAND + REG_OUT_OF_BAND * (1.0 - d));
            x.conj()
                * num_complex::Complex64::from_polar(
                    d * (1.0 + REG_IN_BAND) / (x.norm_sqr() + beta),
                    -w * shift,
                )
        })
        .collect();
    // signal ⊛ inv has its zero at (len−1+pad).
    (fft::irfft(&spec, n), p.len - 1 + pad)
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

/// Shapes kept built (the app uses one per sample rate; a unit laptop sweep with its
/// inverse filters is 12 MB).
const KEPT_SHAPES: usize = 4;

/// The sweep of `p`'s shape at amplitude 1, built on first use and shared. `p` is
/// checked first, so a bad request never reaches the shared list.
pub(crate) fn unit(p: &SweepParams) -> Arc<Sweep> {
    type Slot = (SweepParams, Arc<OnceLock<Arc<Sweep>>>);
    static BUILT: Mutex<Vec<Slot>> = Mutex::new(Vec::new());
    check(p);
    let shape = SweepParams {
        amplitude: 1.0,
        ..*p
    };
    let slot = {
        let mut built = BUILT.lock().unwrap_or_else(PoisonError::into_inner);
        // Most recently used last.
        let entry = match built.iter().position(|(q, _)| *q == shape) {
            Some(i) => built.remove(i),
            None => (shape, Arc::default()),
        };
        if built.len() >= KEPT_SHAPES {
            built.remove(0);
        }
        let slot = entry.1.clone();
        built.push(entry);
        slot
    };
    // Built outside the list's lock: other shapes never wait for this one.
    slot.get_or_init(|| Arc::new(Sweep::build(shape))).clone()
}

fn check(p: &SweepParams) {
    assert!(
        p.fs.is_finite() && p.fs > 0.0 && p.f1 > 0.0 && p.f2 > p.f1 && p.f2 <= p.fs / 2.0,
        "bad sweep band: need 0 < f1 < f2 <= fs/2"
    );
    assert!(
        p.amplitude.is_finite() && p.amplitude > 0.0,
        "bad sweep amplitude {}: must be finite and > 0",
        p.amplitude
    );
    assert!(
        p.len >= 16 && p.fade_in + p.fade_out <= p.len,
        "bad sweep length"
    );
}

fn scaled(x: &[f64], k: f64) -> Vec<f64> {
    x.iter().map(|v| v * k).collect()
}

impl Sweep {
    /// Generate the sweep and inverse filter from `params`.
    pub fn new(params: SweepParams) -> Self {
        let u = unit(&params);
        let a = params.amplitude;
        Sweep {
            params,
            signal: scaled(&u.signal, a),
            inverse: scaled(&u.inverse, 1.0 / a),
            regularized: scaled(&u.regularized, 1.0 / a),
            regularized_zero: u.regularized_zero,
        }
    }

    /// Only the signal of [`Sweep::new`], for callers that never deconvolve.
    pub fn signal_of(params: SweepParams) -> Vec<f64> {
        scaled(&unit(&params).signal, params.amplitude)
    }

    /// The sweep computed directly at `params`, nothing shared.
    fn build(params: SweepParams) -> Self {
        let p = params;
        let l = p.rate();
        let k = 2.0 * PI * p.f1 * l;
        let signal: Vec<f64> = (0..p.len)
            .map(|n| {
                let t = n as f64 / p.fs;
                p.amplitude
                    * taper_gain(p.taper_hz, p.freq_at(n as f64))
                    * fade(n, p.len, p.fade_in, p.fade_out)
                    * (k * ((t / l).exp() - 1.0)).sin()
            })
            .collect();
        let mut inverse: Vec<f64> = (0..p.len)
            .map(|n| signal[p.len - 1 - n] * (-(n as f64) / (p.fs * l)).exp())
            .collect();
        // Normalize: mean |X·Inv| over the middle half (in log f) of the part of the band
        // swept at full level (fades excluded) is set to 1. Defined for any band, however
        // narrow or close to Nyquist; if no FFT bin falls inside, the nearest bin is used.
        let nfft = fft::next_pow2(2 * p.len);
        let xs = fft::rfft(&signal, nfft);
        let is = fft::rfft(&inverse, nfft);
        let f_a = p.freq_at(p.fade_in as f64);
        let f_b = p.freq_at((p.len - p.fade_out) as f64).min(0.45 * p.fs);
        let quarter = (f_b / f_a).max(1.0).powf(0.25);
        let (lo, hi) = (f_a * quarter, f_b / quarter);
        let bin_hz = p.fs / nfft as f64;
        let (mut sum, mut cnt) = (0.0, 0usize);
        for (i, (a, b)) in xs.iter().zip(&is).enumerate() {
            let f = i as f64 * bin_hz;
            if f >= lo && f <= hi {
                sum += (a * b).norm();
                cnt += 1;
            }
        }
        if cnt == 0 {
            let i = (((lo * hi).sqrt() / bin_hz).round() as usize).min(xs.len() - 1);
            sum = (xs[i] * is[i]).norm();
            cnt = 1;
        }
        let scale = cnt as f64 / sum;
        inverse.iter_mut().for_each(|v| *v *= scale);
        let (regularized, regularized_zero) = regularized_inverse(&p, &signal);
        Sweep {
            params,
            signal,
            inverse,
            regularized,
            regularized_zero,
        }
    }

    /// Index of time zero (the linear IR) in the full Farina deconvolution output.
    pub fn zero_index(&self) -> usize {
        self.params.len - 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> SweepParams {
        SweepParams {
            taper_hz: 0.0,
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
    fn scaled_unit_sweep_matches_one_built_at_its_level() {
        for amplitude in [0.5, 0.0123, 0.891_250_938] {
            let p = SweepParams {
                amplitude,
                taper_hz: SWEEP_TAPER_HZ,
                ..params()
            };
            let (old, new) = (Sweep::build(p), Sweep::new(p));
            assert_eq!(new.params, p);
            assert_eq!(new.regularized_zero, old.regularized_zero);
            for (what, o, n) in [
                ("signal", &old.signal, &new.signal),
                ("inverse", &old.inverse, &new.inverse),
                ("regularized", &old.regularized, &new.regularized),
                ("signal_of", &old.signal, &Sweep::signal_of(p)),
            ] {
                assert_eq!(o.len(), n.len(), "{what}");
                let peak = o.iter().fold(0.0f64, |m, v| m.max(v.abs()));
                let worst = o
                    .iter()
                    .zip(n)
                    .fold(0.0f64, |m, (x, y)| m.max((x - y).abs()));
                println!(
                    "{amplitude}: {what} differs by {:e} of its peak",
                    worst / peak
                );
                assert!(
                    worst <= 1e-12 * peak,
                    "{what} at {amplitude}: differs by {worst:e} (peak {peak:e})"
                );
            }
        }
    }

    #[test]
    fn amplitude_and_ends() {
        let s = Sweep::new(params());
        let peak = s.signal.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        assert!(peak <= 0.5 + 1e-12 && peak > 0.49);
        assert_eq!(s.signal[0], 0.0);
        assert!(s.signal[s.signal.len() - 1].abs() < 1e-3);
    }

    fn narrow(f1: f64, f2: f64) -> SweepParams {
        SweepParams {
            taper_hz: 0.0,
            f1,
            f2,
            len: 65_536,
            fs: 48_000.0,
            fade_in: 256,
            fade_out: 256,
            amplitude: 0.5,
        }
    }

    /// Mean gain (dB) of `signal ⊛ inv` over the middle third (in log f) of the band.
    fn mid_band_gain_db(s: &Sweep, inv: &[f64]) -> f64 {
        let p = s.params;
        let n = fft::next_pow2(s.signal.len() + inv.len());
        let (xs, is) = (fft::rfft(&s.signal, n), fft::rfft(inv, n));
        let r = (p.f2 / p.f1).powf(1.0 / 3.0);
        let (lo, hi) = (p.f1 * r, p.f2 / r);
        let (mut sum, mut cnt) = (0.0, 0);
        for (i, (a, b)) in xs.iter().zip(&is).enumerate() {
            let f = i as f64 * p.fs / n as f64;
            if f >= lo && f <= hi {
                sum += (a * b).norm();
                cnt += 1;
            }
        }
        20.0 * (sum / cnt as f64).log10()
    }

    #[test]
    fn inverses_have_unity_gain_for_narrow_and_high_bands() {
        // Includes the SPEC §5.1 sub sweep (10–300 Hz).
        for (f1, f2) in [
            (50.0, 300.0),
            (100.0, 300.0),
            (8_000.0, 20_000.0),
            (10.0, 300.0),
            (20.0, 20_000.0),
        ] {
            let s = Sweep::new(narrow(f1, f2));
            let farina = mid_band_gain_db(&s, &s.inverse);
            let reg = mid_band_gain_db(&s, &s.regularized);
            println!("{f1}–{f2} Hz: Farina {farina:+.4} dB, regularized {reg:+.4} dB");
            assert!(farina.abs() < 0.1, "{f1}–{f2}: Farina gain {farina} dB");
            assert!(reg.abs() < 0.02, "{f1}–{f2}: regularized gain {reg} dB");
        }
    }

    #[test]
    #[should_panic(expected = "amplitude")]
    fn rejects_non_positive_amplitude() {
        let _ = Sweep::new(SweepParams {
            amplitude: 0.0,
            ..narrow(50.0, 300.0)
        });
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

    #[test]
    fn tapered_sweep_attenuates_linearly_in_frequency() {
        let flat = Sweep::new(SweepParams {
            taper_hz: 0.0,
            ..narrow(10.0, 1_000.0)
        });
        let tap = Sweep::new(SweepParams {
            taper_hz: 100.0,
            ..narrow(10.0, 1_000.0)
        });
        let ratio = crate::response::dtft(&tap.signal, 48_000.0, 0.0, 25.0).norm()
            / crate::response::dtft(&flat.signal, 48_000.0, 0.0, 25.0).norm();
        assert!(
            (ratio - 0.25).abs() < 0.05,
            "25 Hz taper ratio {ratio:.4} vs 0.25"
        );
    }
}
