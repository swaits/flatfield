//! Acoustic timing reference and clock-drift correction (SPEC §5.2).
//!
//! The mic and the playback DAC run on different clocks and the OS adds an unknown,
//! run-to-run latency between them. Every capture therefore carries its own time base:
//!
//! ```text
//! playback  [lead][REF][gap][  sweep on channel c  ][tail][REF][post]
//!                  ^ref_pos  ^sweep_pos                   ^end_ref_pos
//! ```
//!
//! Both `REF`s are a short Hann-windowed log chirp (2–16 kHz, 10 ms) played from the fixed
//! *reference* channel `R`; the sweep is played from the channel `c` being measured.
//!
//! **Delay arithmetic.** With OS latency `λ` (unknown, constant within one capture), the
//! reference's acoustic path delay `d_R` (plus whatever constant bias the matched filter
//! has on that path) and channel `c`'s acoustic delay `d_c`, all in playback samples:
//!
//! - the start reference arrives at capture index `a₀ = λ + ref_pos + d_R`;
//! - deconvolving with time zero at `sweep_pos` puts channel `c`'s IR onset at `λ + d_c`.
//!
//! So `τ_c = onset − (a₀ − ref_pos) = d_c − d_R`: `λ` cancels. The IR returned by
//! [`analyze`] has its time zero at `a₀ − ref_pos`, so its onset time *is* `τ_c`. The
//! inter-channel delay is `τ_B − τ_A = d_B − d_A`, and `d_R` (and any matched-filter bias
//! on the reference path) cancels too, because every capture uses the same reference
//! channel. Absolute delays are relative to the reference channel's arrival.
//!
//! **Drift.** The mic clock running `δ` fast stretches the capture by `1 + δ`. The two
//! references are a known playback distance apart (`end_ref_pos − ref_pos`, ≈ sweep + tail,
//! several seconds) and travel the same acoustic path, so
//! `δ = (a₁ − a₀) / (end_ref_pos − ref_pos) − 1`. Each capture estimates its own drift
//! without depending on other captures (whose OS latency differs), and path delay and
//! matched-filter bias cancel in the difference. With ~0.01-sample arrival precision over
//! ~7 s the resolution is ~0.03 ppm. If `|δ|` exceeds [`TimingConfig::drift_threshold_ppm`]
//! the capture is resampled onto the playback clock before deconvolution.
//!
//! **Detection.** The arrival is the maximum of the cross-correlation of the capture with
//! the reference chirp (matched filter). The integer peak of `|c|` is refined by
//! maximizing the band-limited (windowed-sinc) interpolation of `±c` around it. The
//! estimator is shift-invariant, so its bias on a given path is the same at every
//! fractional position and cancels in every difference above.

use crate::deconv::{self, FullIr, Ir};
use crate::fft;
use crate::resample;
use crate::sweep::Sweep;
use std::f64::consts::PI;

/// Parameters of the timing-reference chirp.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RefParams {
    pub f_lo: f64,
    pub f_hi: f64,
    /// Length in samples.
    pub len: usize,
    pub fs: f64,
    pub amplitude: f64,
}

impl RefParams {
    /// 2–16 kHz, 10 ms. The top stays below the band where small tweeters and the
    /// windowed-sinc interpolator roll off; the bottom keeps it away from the sweep's LF
    /// energy at the capture's start.
    pub fn default_at(fs: f64) -> Self {
        RefParams {
            f_lo: 2_000.0,
            f_hi: 16_000.0,
            len: (0.010 * fs).round() as usize,
            fs,
            amplitude: 0.5,
        }
    }

    /// Hann-windowed exponential chirp.
    pub fn signal(&self) -> Vec<f64> {
        let t_len = self.len as f64 / self.fs;
        let l = t_len / (self.f_hi / self.f_lo).ln();
        let k = 2.0 * PI * self.f_lo * l;
        (0..self.len)
            .map(|n| {
                let t = n as f64 / self.fs;
                let w = 0.5 - 0.5 * (2.0 * PI * n as f64 / (self.len - 1) as f64).cos();
                self.amplitude * w * (k * ((t / l).exp() - 1.0)).sin()
            })
            .collect()
    }
}

/// Where everything sits in one measurement's playback, in playback samples.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StimulusPlan {
    pub n_channels: usize,
    /// Channel that plays both timing references.
    pub ref_channel: usize,
    /// Channel that plays the sweep.
    pub channel: usize,
    pub ref_pos: usize,
    pub sweep_pos: usize,
    pub end_ref_pos: usize,
    /// Total playback length.
    pub len: usize,
    pub ref_len: usize,
    pub sweep_len: usize,
}

/// Silence before the first reference, seconds.
pub const LEAD_S: f64 = 0.05;
/// Silence between the first reference and the sweep, seconds.
pub const GAP_S: f64 = 0.25;
/// Silence after the end reference, seconds.
pub const POST_S: f64 = 0.05;

impl StimulusPlan {
    /// Lay out `[lead][ref][gap][sweep][tail][ref][post]` for `channel`. `tail_s` must
    /// cover the room's decay and the IR window that will be analysed (the end reference
    /// gates the capture there).
    pub fn new(
        n_channels: usize,
        ref_channel: usize,
        channel: usize,
        sweep: &Sweep,
        r: &RefParams,
        tail_s: f64,
    ) -> Self {
        assert!(ref_channel < n_channels && channel < n_channels);
        let fs = sweep.params.fs;
        let s = |sec: f64| (sec * fs).round() as usize;
        let ref_pos = s(LEAD_S);
        let sweep_pos = ref_pos + r.len + s(GAP_S);
        let end_ref_pos = sweep_pos + sweep.params.len + s(tail_s);
        StimulusPlan {
            n_channels,
            ref_channel,
            channel,
            ref_pos,
            sweep_pos,
            end_ref_pos,
            len: end_ref_pos + r.len + s(POST_S),
            ref_len: r.len,
            sweep_len: sweep.params.len,
        }
    }

    /// Per-channel playback buffers.
    pub fn render(&self, sweep: &Sweep, reference: &[f64]) -> Vec<Vec<f64>> {
        let mut out = vec![vec![0.0; self.len]; self.n_channels];
        let rc = &mut out[self.ref_channel];
        for (i, &v) in reference.iter().enumerate() {
            rc[self.ref_pos + i] += v;
            rc[self.end_ref_pos + i] += v;
        }
        let ch = &mut out[self.channel];
        for (i, &v) in sweep.signal.iter().enumerate() {
            ch[self.sweep_pos + i] += v;
        }
        out
    }

    /// Playback distance between the two references, samples.
    pub fn ref_spacing(&self) -> usize {
        self.end_ref_pos - self.ref_pos
    }
}

/// Analysis settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimingConfig {
    /// Resample the capture when `|drift|` exceeds this, ppm.
    pub drift_threshold_ppm: f64,
    /// Largest OS latency searched for the start reference, seconds.
    pub max_latency_s: f64,
    /// Largest drift searched for the end reference, ppm.
    pub max_drift_ppm: f64,
    /// Linear IR window: samples before time zero and total length.
    pub ir_pre: usize,
    pub ir_len: usize,
    pub method: deconv::Method,
}

impl Default for TimingConfig {
    fn default() -> Self {
        TimingConfig {
            drift_threshold_ppm: 10.0,
            max_latency_s: 0.5,
            max_drift_ppm: 500.0,
            ir_pre: 12_000,
            ir_len: 1 << 16,
            method: deconv::Method::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum TimingError {
    /// The capture is too short for the plan plus the searched latency.
    CaptureTooShort,
    /// No usable matched-filter peak (silence or clipping).
    RefNotFound,
}

impl std::fmt::Display for TimingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TimingError::CaptureTooShort => write!(f, "capture too short for the plan"),
            TimingError::RefNotFound => write!(f, "timing reference not found"),
        }
    }
}

impl std::error::Error for TimingError {}

/// Result of analysing one channel's capture.
#[derive(Clone, Debug)]
pub struct ChannelMeasurement {
    /// Estimated mic-vs-playback clock drift, ppm (positive = mic fast).
    pub drift_ppm: f64,
    /// Whether the capture was resampled to remove the drift.
    pub drift_corrected: bool,
    /// Start / end reference arrivals in the original capture, samples.
    pub ref_arrivals: (f64, f64),
    /// OS latency plus reference path delay, `a₀ − ref_pos` on the playback clock, s.
    pub latency_s: f64,
    /// Full deconvolution (time zero at `sweep_pos`, OS latency not removed).
    pub full: FullIr,
    /// Linear IR whose time zero is the reference arrival: its onset time is `d_c − d_R`.
    pub ir: Ir,
}

/// Arrival (fractional sample index into `x`) of `reference` within `[lo, hi)` (start
/// indices searched), by matched filter with sinc-interpolated peak refinement.
pub fn find_ref(x: &[f64], reference: &[f64], lo: usize, hi: usize) -> Option<f64> {
    let l = reference.len();
    let hi = hi.min(x.len().saturating_sub(l));
    if hi <= lo || l == 0 {
        return None;
    }
    let seg = &x[lo..hi + l];
    let rev: Vec<f64> = reference.iter().rev().copied().collect();
    let conv = fft::convolve(seg, &rev);
    // c[m] = Σ seg[m+j]·ref[j] = conv[m + l − 1], m ∈ [0, hi − lo).
    let c = &conv[l - 1..l - 1 + (hi - lo)];
    let (im, peak) = c.iter().enumerate().fold((0, 0.0f64), |(bi, bv), (i, &v)| {
        if v.abs() > bv { (i, v.abs()) } else { (bi, bv) }
    });
    if !(peak > 0.0 && peak.is_finite()) {
        return None;
    }
    let sign = c[im].signum();
    let f = |t: f64| sign * resample::interpolate(c, t);
    // Golden-section search for the maximum on [im − 1, im + 1].
    let g = (5f64.sqrt() - 1.0) / 2.0;
    let (mut a, mut b) = (im as f64 - 1.0, im as f64 + 1.0);
    let (mut x1, mut x2) = (b - g * (b - a), a + g * (b - a));
    let (mut f1, mut f2) = (f(x1), f(x2));
    for _ in 0..48 {
        if f1 > f2 {
            b = x2;
            x2 = x1;
            f2 = f1;
            x1 = b - g * (b - a);
            f1 = f(x1);
        } else {
            a = x1;
            x1 = x2;
            f1 = f2;
            x2 = a + g * (b - a);
            f2 = f(x2);
        }
    }
    Some(lo as f64 + 0.5 * (a + b))
}

/// Drift in ppm from two reference arrivals `a0`, `a1` (capture samples) that were played
/// `spacing` playback samples apart.
pub fn drift_ppm(a0: f64, a1: f64, spacing: usize) -> f64 {
    ((a1 - a0) / spacing as f64 - 1.0) * 1e6
}

/// Analyse one capture made with `plan`: find both references, estimate and (if over
/// threshold) remove drift, gate out the references, deconvolve and window the linear IR
/// with time zero at the reference arrival.
pub fn analyze(
    capture: &[f64],
    plan: &StimulusPlan,
    sweep: &Sweep,
    reference: &[f64],
    cfg: &TimingConfig,
) -> Result<ChannelMeasurement, TimingError> {
    let fs = sweep.params.fs;
    let max_lat = (cfg.max_latency_s * fs).ceil() as usize;
    if capture.len() < plan.len + max_lat / 2 {
        return Err(TimingError::CaptureTooShort);
    }
    let a0 = find_ref(capture, reference, plan.ref_pos, plan.ref_pos + max_lat)
        .ok_or(TimingError::RefNotFound)?;
    let spacing = plan.ref_spacing() as f64;
    let slack = (spacing * cfg.max_drift_ppm * 1e-6).ceil() as usize + 16;
    let expect1 = (a0 + spacing).round() as usize;
    let a1 = find_ref(
        capture,
        reference,
        expect1.saturating_sub(slack),
        expect1 + slack,
    )
    .ok_or(TimingError::RefNotFound)?;
    let ppm = drift_ppm(a0, a1, plan.ref_spacing());

    let corrected = ppm.abs() > cfg.drift_threshold_ppm;
    let (mut y, b0, b1) = if corrected {
        let r = 1.0 + ppm * 1e-6;
        (resample::remove_drift(capture, ppm), a0 / r, a1 / r)
    } else {
        (capture.to_vec(), a0, a1)
    };
    // λ + d_R on the playback clock: offset between plan and capture.
    let offset = b0 - plan.ref_pos as f64;
    // Gate: keep from 0.1 s before the sweep's planned start (shifted by the offset)
    // up to 10 ms before the end reference's arrival.
    let gate_lo = (offset + plan.sweep_pos as f64 - 0.1 * fs).max(0.0) as usize;
    let gate_hi = ((b1 - 0.01 * fs).max(0.0) as usize).min(y.len());
    y[..gate_lo.min(gate_hi)].iter_mut().for_each(|v| *v = 0.0);
    y[gate_hi..].iter_mut().for_each(|v| *v = 0.0);

    let mut full = deconv::deconvolve_with(&y, sweep, cfg.method);
    // Time zero of the deconvolution = capture index `sweep_pos`.
    full.zero_index += plan.sweep_pos;
    let ir = deconv::slice_window(
        &full,
        full.zero_index as f64 + offset,
        cfg.ir_pre,
        cfg.ir_len,
    );
    Ok(ChannelMeasurement {
        drift_ppm: ppm,
        drift_corrected: corrected,
        ref_arrivals: (a0, a1),
        latency_s: offset / fs,
        full,
        ir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_fractional_ref_in_noise_free_signal() {
        let r = RefParams::default_at(48_000.0);
        let s = r.signal();
        let mut x = vec![0.0; 20_000];
        // Place a band-limited copy at 1234.37 by interpolation.
        let t0 = 1234.37;
        for (n, v) in x.iter_mut().enumerate() {
            *v = resample::interpolate(&s, n as f64 - t0);
        }
        let got = find_ref(&x, &s, 0, 10_000).unwrap();
        assert!((got - t0).abs() < 1e-3, "{got}");
    }
}
