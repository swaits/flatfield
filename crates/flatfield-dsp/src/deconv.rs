//! Deconvolution of a sweep capture into the full IR, then extraction of the linear IR
//! and the separated harmonic IRs (Farina 2000). THD vs frequency follows from the
//! harmonic IRs: the k-th harmonic IR evaluated at `k·f` is the k-th harmonic's
//! amplitude, relative to the excitation, when the fundamental is at `f`.

use crate::fft;
use crate::response;
use crate::sweep::{self, Sweep, SweepParams};
use num_complex::Complex64;
use realfft::RealFftPlanner;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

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
    /// `NaN` where `f` or `k·f` is outside the sweep band.
    pub harmonics: [f64; 4],
    /// `sqrt(Σ ratio²)` over the valid harmonics; `NaN` when none is valid.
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
        data: convolve_inverse(capture, inv.len(), &sweep.params, method),
        zero_index: zero,
        fs: sweep.params.fs,
    }
}

/// Plans (with their twiddle factors) are built once per length.
static PLANNER: LazyLock<Mutex<RealFftPlanner<f64>>> =
    LazyLock::new(|| Mutex::new(RealFftPlanner::new()));

fn planner() -> std::sync::MutexGuard<'static, RealFftPlanner<f64>> {
    PLANNER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Forward FFT of `x` zero-padded to `n` points.
fn forward(x: &[f64], n: usize) -> Vec<Complex64> {
    let r2c = planner().plan_fft_forward(n);
    let mut input = vec![0.0; n];
    input[..x.len()].copy_from_slice(x);
    let mut out = r2c.make_output_vec();
    r2c.process(&mut input, &mut out)
        .expect("forward: buffer sizes are set by the planner");
    out
}

/// Spectra kept (one is 16 MB at the app's sizes).
const KEPT_SPECTRA: usize = 4;

/// The `n`-point spectrum of the inverse filter of `p`'s shape at amplitude 1, computed
/// once per shape, filter and length.
fn unit_spectrum(p: &SweepParams, method: Method, n: usize) -> Arc<Vec<Complex64>> {
    type Kept = (SweepParams, Method, usize, Arc<Vec<Complex64>>);
    static KEPT: Mutex<Vec<Kept>> = Mutex::new(Vec::new());
    let unit = sweep::unit(p);
    let find = |kept: &[Kept]| {
        kept.iter()
            .position(|k| k.0 == unit.params && k.1 == method && k.2 == n)
    };
    let lock = || KEPT.lock().unwrap_or_else(PoisonError::into_inner);
    {
        let mut kept = lock();
        if let Some(i) = find(&kept) {
            // Most recently used last.
            let k = kept.remove(i);
            let spec = k.3.clone();
            kept.push(k);
            return spec;
        }
    }
    let inv = match method {
        Method::Regularized => &unit.regularized,
        Method::Farina => &unit.inverse,
    };
    let spec = Arc::new(forward(inv, n));
    let mut kept = lock();
    if find(&kept).is_none() {
        if kept.len() >= KEPT_SPECTRA {
            kept.remove(0);
        }
        kept.push((unit.params, method, n, spec.clone()));
    }
    spec
}

/// `capture ⊛ inverse` as [`fft::convolve`] computes it, with the inverse filter's
/// spectrum taken from its shape at amplitude 1 and scaled by `1 / amplitude`.
fn convolve_inverse(capture: &[f64], inv_len: usize, p: &SweepParams, method: Method) -> Vec<f64> {
    if capture.is_empty() {
        return Vec::new();
    }
    let len = capture.len() + inv_len - 1;
    let n = fft::next_pow2(len);
    let unit = unit_spectrum(p, method, n);
    let mut spec = forward(capture, n);
    for (x, y) in spec.iter_mut().zip(unit.iter()) {
        *x *= y;
    }
    spec[0].im = 0.0;
    spec[n / 2].im = 0.0;
    let c2r = planner().plan_fft_inverse(n);
    let mut out = c2r.make_output_vec();
    c2r.process(&mut spec, &mut out)
        .expect("inverse: buffer sizes are set by the planner");
    out.truncate(len);
    let scale = 1.0 / (n as f64 * p.amplitude);
    out.iter_mut().for_each(|v| *v *= scale);
    out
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

/// Lead-in actually used before harmonic `k`'s arrival (`k = 1` is the linear IR):
/// `pre`, clamped to half the gap to the next higher harmonic, which arrives earlier.
fn harmonic_lead(sweep: &Sweep, k: usize, pre: usize) -> usize {
    let p = &sweep.params;
    let gap_left = p.harmonic_offset_samples(k + 1) - p.harmonic_offset_samples(k);
    (pre as f64).min(0.5 * gap_left).floor() as usize
}

/// Lead-in and total length (samples) of harmonic `k`'s window (`k ≥ 2`).
///
/// Windows tile the deconvolution without overlapping: harmonic `k`'s window starts its
/// lead before its arrival (`pre`, clamped to half the gap to harmonic `k+1`) and ends
/// where harmonic `k−1`'s window starts. So every harmonic gets the decay time its own
/// gap allows.
///
/// # Panics
///
/// Panics if `k < 2`.
pub fn harmonic_window(sweep: &Sweep, k: usize, pre: usize) -> (usize, usize) {
    assert!(
        k >= 2,
        "harmonic windows need k >= 2 (k = 1 is the linear IR)"
    );
    let p = &sweep.params;
    let lead = harmonic_lead(sweep, k, pre);
    let gap_right = p.harmonic_offset_samples(k) - p.harmonic_offset_samples(k - 1);
    let post = (gap_right - harmonic_lead(sweep, k - 1, pre) as f64)
        .floor()
        .max(1.0);
    (lead, lead + post as usize)
}

/// Total length (samples) of harmonic `k`'s window; see [`harmonic_window`].
///
/// # Panics
///
/// Panics if `k < 2`.
pub fn harmonic_window_len(sweep: &Sweep, k: usize, pre: usize) -> usize {
    harmonic_window(sweep, k, pre).1
}

/// Index in `full` of the linear IR's arrival, taken as its largest sample. The search
/// starts half the H2 offset before time zero (so a channel closer than the timing
/// reference is still found) and runs to the end; the linear IR dominates the harmonics.
pub fn linear_arrival(full: &FullIr, sweep: &Sweep) -> f64 {
    let half_h2 = (0.5 * sweep.params.harmonic_offset_samples(2)) as usize;
    let lo = full.zero_index.saturating_sub(half_h2).min(full.data.len());
    let (i, _) = full.data[lo..]
        .iter()
        .enumerate()
        .fold((0, 0.0f64), |(bi, bv), (i, &v)| {
            if v.abs() > bv { (i, v.abs()) } else { (bi, bv) }
        });
    (lo + i) as f64
}

/// Harmonic IRs for k = 2..=`kmax`, located relative to the linear IR's measured arrival
/// ([`linear_arrival`]), so system and OS latency do not move them out of their windows.
/// Each is windowed per [`harmonic_window`]; `t0` of each is its own arrival.
pub fn harmonic_irs(full: &FullIr, sweep: &Sweep, kmax: usize, pre: usize) -> Vec<Ir> {
    harmonic_irs_at(full, sweep, kmax, pre, linear_arrival(full, sweep))
}

/// As [`harmonic_irs`], with the linear IR's arrival (an index into `full`, e.g. from the
/// timing reference or an onset) given by the caller.
pub fn harmonic_irs_at(
    full: &FullIr,
    sweep: &Sweep,
    kmax: usize,
    pre: usize,
    arrival: f64,
) -> Vec<Ir> {
    (2..=kmax)
        .map(|k| {
            let center = arrival - sweep.params.harmonic_offset_samples(k);
            let (lead, len) = harmonic_window(sweep, k, pre);
            slice_window(full, center, lead, len)
        })
        .collect()
}

/// THD vs fundamental frequency at each `freqs` point, from the linear IR and the harmonic
/// IRs for k = 2..=5 (as returned by [`harmonic_irs`] with `kmax == 5`).
///
/// A harmonic is measured only where both `f` and `k·f` lie in the sweep band (and below
/// Nyquist). Where none is measurable, or the linear response at `f` is zero, `thd` is
/// `NaN`, never a false 0 %.
pub fn thd_vs_freq(linear: &Ir, harmonics: &[Ir], sweep: &Sweep, freqs: &[f64]) -> Vec<ThdPoint> {
    let p = &sweep.params;
    freqs
        .iter()
        .map(|&f| {
            let h1 = response::dtft(&linear.samples, linear.fs, linear.t0, f).norm();
            let fund_ok = f >= p.f1 && f <= p.f2 && h1 > 0.0 && h1.is_finite();
            let mut out = [f64::NAN; 4];
            let (mut sum, mut any) = (0.0, false);
            for (i, hk) in harmonics.iter().take(4).enumerate() {
                let k = (i + 2) as f64;
                if fund_ok && k * f <= p.f2 && k * f < p.fs / 2.0 {
                    let r = response::dtft(&hk.samples, hk.fs, hk.t0, k * f).norm() / h1;
                    out[i] = r;
                    sum += r * r;
                    any = true;
                }
            }
            ThdPoint {
                f,
                harmonics: out,
                thd: if any { sum.sqrt() } else { f64::NAN },
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn short_sweep() -> Sweep {
        Sweep::new(SweepParams {
            taper_hz: 0.0,
            f1: 20.0,
            f2: 20_000.0,
            len: 1 << 14,
            fs: 48_000.0,
            fade_in: 256,
            fade_out: 256,
            amplitude: 0.5,
        })
    }

    #[test]
    fn shared_spectrum_matches_plain_convolution_at_every_level() {
        for amplitude in [0.5, 0.0123, 0.891_250_938] {
            let sw = Sweep::new(SweepParams {
                amplitude,
                ..short_sweep().params
            });
            let capture: Vec<f64> = (0..20_000)
                .map(|i| (i as f64 * 0.37).sin() * 0.3 + (i as f64 * 0.011).cos() * 0.1)
                .collect();
            for (method, inv) in [
                (Method::Regularized, &sw.regularized),
                (Method::Farina, &sw.inverse),
            ] {
                let old = fft::convolve(&capture, inv);
                // Twice: building the shared spectrum, then reading it.
                for _ in 0..2 {
                    let new = deconvolve_with(&capture, &sw, method).data;
                    assert_eq!(old.len(), new.len());
                    let peak = old.iter().fold(0.0f64, |m, v| m.max(v.abs()));
                    let worst = old
                        .iter()
                        .zip(&new)
                        .fold(0.0f64, |m, (x, y)| m.max((x - y).abs()));
                    println!("{amplitude} {method:?}: differs by {:e}", worst / peak);
                    assert!(
                        worst <= 1e-12 * peak,
                        "{method:?} at {amplitude}: {worst:e}"
                    );
                }
            }
        }
    }

    /// A deconvolution containing only a linear impulse `latency` samples after time zero.
    fn impulse_full(sweep: &Sweep, latency: usize) -> FullIr {
        let zero = sweep.params.len - 1;
        let mut data = vec![0.0; 3 * sweep.params.len];
        data[zero + latency] = 1.0;
        FullIr {
            data,
            zero_index: zero,
            fs: sweep.params.fs,
        }
    }

    #[test]
    fn harmonic_windows_fit_their_own_gaps() {
        let sw = short_sweep();
        let p = sw.params;
        let off = |k: usize| p.harmonic_offset_samples(k);
        let irs = harmonic_irs(&impulse_full(&sw, 0), &sw, 5, 512);
        let mut lens = Vec::new();
        for (i, ir) in irs.iter().enumerate() {
            let k = i + 2;
            let post = ir.samples.len() as f64 - ir.t0;
            let (gap_right, gap_left) = (off(k) - off(k - 1), off(k + 1) - off(k));
            println!(
                "H{k}: lead {:.1}, post {post:.1} samples (gap to H{} {gap_right:.1}, to H{} {gap_left:.1})",
                ir.t0,
                k - 1,
                k + 1
            );
            assert!(post >= 0.4 * gap_right, "H{k} post window {post}");
            assert!(
                ir.t0 <= 0.5 * gap_left + 1.0,
                "H{k} lead {} overlaps H{}",
                ir.t0,
                k + 1
            );
            lens.push(ir.samples.len());
        }
        assert!(
            lens[0] > lens[3],
            "every window has the narrowest length: {lens:?}"
        );
    }

    #[test]
    #[should_panic(expected = "need k >= 2")]
    fn harmonic_window_rejects_k_below_2() {
        let _ = harmonic_window_len(&short_sweep(), 1, 64);
    }

    #[test]
    fn thd_is_nan_where_no_harmonic_is_measurable() {
        let sw = Sweep::new(SweepParams::laptop(48_000.0));
        let full = impulse_full(&sw, 0);
        let lin = linear_ir(&full, 256, 4096);
        let harms = harmonic_irs(&full, &sw, 5, 256);
        let pts = thd_vs_freq(&lin, &harms, &sw, &[12_000.0, 5.0, 1_000.0]);
        for p in &pts {
            println!(
                "THD @ {} Hz: harmonics {:?}, thd {}",
                p.f, p.harmonics, p.thd
            );
        }
        // 12 kHz: 2·f is above f2, so nothing is measured; 5 Hz is below f1.
        assert!(pts[0].thd.is_nan(), "false 0 % at 12 kHz: {}", pts[0].thd);
        assert!(pts[1].thd.is_nan() && pts[1].harmonics.iter().all(|h| h.is_nan()));
        assert!(pts[2].thd.abs() < 1e-6, "a linear system has no distortion");
        // A silent linear IR gives NaN, not inf.
        let silent = Ir {
            samples: vec![0.0; 64],
            fs: 48_000.0,
            t0: 0.0,
        };
        assert!(
            thd_vs_freq(&silent, &harms, &sw, &[1_000.0])[0]
                .thd
                .is_nan()
        );
    }
}
