//! Deconvolution of a sweep capture into the full IR, then extraction of the linear IR
//! and the separated harmonic IRs (Farina 2000). THD vs frequency follows from the
//! harmonic IRs: the k-th harmonic IR evaluated at `k·f` is the k-th harmonic's
//! amplitude, relative to the excitation, when the fundamental is at `f`.

use crate::fft;
use crate::response;
use crate::sweep::Sweep;

/// The full deconvolution output (`capture ⊛ inverse`).
#[derive(Clone, Debug)]
pub struct FullIr {
    pub data: Vec<f64>,
    /// Index of time zero (the linear IR's origin): capture sample 0 aligned with
    /// playback sample 0.
    pub zero_index: usize,
    pub fs: f64,
}

/// A windowed impulse response.
#[derive(Clone, Debug)]
pub struct Ir {
    pub samples: Vec<f64>,
    pub fs: f64,
    /// Index inside `samples` that corresponds to time zero (may be fractional).
    pub t0: f64,
}

/// One point of THD vs fundamental frequency.
#[derive(Clone, Debug)]
pub struct ThdPoint {
    /// Fundamental frequency, Hz.
    pub f: f64,
    /// Amplitude of harmonics 2..=5 relative to the fundamental (linear ratio);
    /// `NaN` where `k·f` is outside the sweep band.
    pub harmonics: [f64; 4],
    /// `sqrt(Σ ratio²)` over the valid harmonics.
    pub thd: f64,
}

/// Which inverse filter to deconvolve with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Method {
    /// Frequency-domain regularized inverse ([`crate::sweep::regularized_inverse`]):
    /// flat to the sweep's band edges. The default.
    #[default]
    Regularized,
    /// Farina's time-domain inverse (time-reversed, amplitude-compensated sweep). Needs
    /// the sweep to start ~2 octaves below the lowest frequency of interest for ±0.1 dB.
    Farina,
}

/// Deconvolve `capture` with the sweep's default (regularized) inverse filter. Time zero
/// corresponds to capture sample 0 aligned with sweep sample 0.
pub fn deconvolve(capture: &[f64], sweep: &Sweep) -> FullIr {
    deconvolve_with(capture, sweep, Method::default())
}

/// Deconvolve `capture` with the chosen inverse filter.
pub fn deconvolve_with(capture: &[f64], sweep: &Sweep, method: Method) -> FullIr {
    let (inv, zero) = match method {
        Method::Regularized => (&sweep.regularized, sweep.regularized_zero),
        Method::Farina => (&sweep.inverse, sweep.zero_index()),
    };
    FullIr {
        data: fft::convolve(capture, inv),
        zero_index: zero,
        fs: sweep.params.fs,
    }
}

/// Rectangular window of `len` samples starting `pre` samples before the (fractional)
/// index `center` of `full`; the returned IR's time zero is `center`.
pub fn slice_window(full: &FullIr, center: f64, pre: usize, len: usize) -> Ir {
    let start = center.floor() as isize - pre as isize;
    let samples = (0..len)
        .map(|i| {
            let idx = start + i as isize;
            if idx >= 0 && (idx as usize) < full.data.len() {
                full.data[idx as usize]
            } else {
                0.0
            }
        })
        .collect();
    Ir {
        samples,
        fs: full.fs,
        t0: center - start as f64,
    }
}

/// Linear IR: `pre` samples before time zero, `len` samples total (rectangular window).
pub fn linear_ir(full: &FullIr, pre: usize, len: usize) -> Ir {
    slice_window(full, full.zero_index as f64, pre, len)
}

/// Largest window length (samples) that keeps harmonic `k`'s window clear of harmonic
/// `k−1`, given `pre` samples of lead-in.
pub fn harmonic_window_len(sweep: &Sweep, k: usize, pre: usize) -> usize {
    let p = &sweep.params;
    let gap = p.harmonic_offset_samples(k) - p.harmonic_offset_samples(k - 1);
    ((gap * 0.9) as usize).saturating_sub(pre).max(1) + pre
}

/// Harmonic IRs for k = 2..=`kmax`, each windowed `pre` samples before its arrival and as
/// long as fits before the next lower harmonic. `t0` of each is its own arrival.
pub fn harmonic_irs(full: &FullIr, sweep: &Sweep, kmax: usize, pre: usize) -> Vec<Ir> {
    (2..=kmax)
        .map(|k| {
            let center = full.zero_index as f64 - sweep.params.harmonic_offset_samples(k);
            let len = harmonic_window_len(sweep, kmax.max(k), pre);
            slice_window(full, center, pre, len)
        })
        .collect()
}

/// THD vs fundamental frequency at each `freqs` point, from the linear IR and the harmonic
/// IRs for k = 2..=5 (as returned by [`harmonic_irs`] with `kmax == 5`).
pub fn thd_vs_freq(linear: &Ir, harmonics: &[Ir], sweep: &Sweep, freqs: &[f64]) -> Vec<ThdPoint> {
    let p = &sweep.params;
    freqs
        .iter()
        .map(|&f| {
            let h1 = response::dtft(&linear.samples, linear.fs, linear.t0, f).norm();
            let mut out = [f64::NAN; 4];
            let mut sum = 0.0;
            for (i, hk) in harmonics.iter().take(4).enumerate() {
                let k = (i + 2) as f64;
                if k * f <= p.f2 && k * f < p.fs / 2.0 {
                    let r = response::dtft(&hk.samples, hk.fs, hk.t0, k * f).norm() / h1;
                    out[i] = r;
                    sum += r * r;
                }
            }
            ThdPoint {
                f,
                harmonics: out,
                thd: sum.sqrt(),
            }
        })
        .collect()
}
