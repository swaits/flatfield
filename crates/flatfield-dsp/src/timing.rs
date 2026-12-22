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
//! `δ = (a₁ − a₀) / (end_ref_pos − ref_pos) − 1`. The end reference is searched with the
//! same polarity as the start reference so two near-equal carrier half-cycles cannot flip
//! sign and slip by half a cycle (~4 samples, ~11.4 ppm). Sessions share one clock value
//! (the median across the session's takes, [`analyze_with_drift`]) rather than correcting
//! each take by its own reading, and every non-zero drift is resampled onto the playback
//! clock (no threshold branch).
//!
//! **Detection.** The arrival is the maximum of the cross-correlation of the capture with
//! the reference chirp (matched filter), searched over [`MAX_LATENCY_S`] of OS latency.
//! The maximum of a window always exists, so it is accepted as the reference only when it
//! stands [`MIN_REF_PROMINENCE_DB`] above the window's median; otherwise the capture is
//! refused ([`TimingError::RefNotFound`]), never analysed from a noise peak. The integer
//! peak of `|c|` is refined by maximizing the band-limited (windowed-sinc) interpolation
//! of `±c` around it. The estimator is shift-invariant, so its bias on a given path is the
//! same at every fractional position and cancels in every difference above.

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
        Self::for_params(n_channels, ref_channel, channel, &sweep.params, r, tail_s)
    }

    /// As [`Self::new`], from the sweep's settings alone: the layout needs no signal, and
    /// making one takes tens of milliseconds.
    pub fn for_params(
        n_channels: usize,
        ref_channel: usize,
        channel: usize,
        sweep: &crate::sweep::SweepParams,
        r: &RefParams,
        tail_s: f64,
    ) -> Self {
        assert!(ref_channel < n_channels && channel < n_channels);
        let fs = sweep.fs;
        let s = |sec: f64| (sec * fs).round() as usize;
        let ref_pos = s(LEAD_S);
        let sweep_pos = ref_pos + r.len + s(GAP_S);
        let end_ref_pos = sweep_pos + sweep.len + s(tail_s);
        StimulusPlan {
            n_channels,
            ref_channel,
            channel,
            ref_pos,
            sweep_pos,
            end_ref_pos,
            len: end_ref_pos + r.len + s(POST_S),
            ref_len: r.len,
            sweep_len: sweep.len,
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
    /// Largest OS latency searched for the start reference, seconds.
    pub max_latency_s: f64,
    /// Largest drift searched for the end reference, ppm. 1000: two consumer clocks
    /// are rated ±100 ppm each, and a USB mic that adapts its rate can run further
    /// off (sweeps logged at up to +544 ppm in the owner's session); the window
    /// is ±0.33 s × 1000 ppm = ±335 samples, still far narrower than the gap
    /// before anything else the stimulus plays.
    pub max_drift_ppm: f64,
    /// Linear IR window: samples before time zero and total length.
    pub ir_pre: usize,
    pub ir_len: usize,
    pub method: deconv::Method,
}

/// Largest OS latency the start-reference search covers, seconds. Sound servers add
/// whole buffers of delay (0.62–0.66 s measured on a laptop through PipeWire); the
/// capture tail ([`TimingConfig::max_latency_s`] plus a margin, in `flatfield-audio`)
/// follows from this, so the end reference is recorded at any latency searched.
pub const MAX_LATENCY_S: f64 = 2.0;

/// The start reference counts as found only if its matched-filter peak stands this far
/// above the median of the searched window, dB. Measured on a real laptop session
/// (33 sweeps, UMIK-2, 70 dB SPL): the reference stood 55.7–67.0 dB above the median;
/// the strongest peak of the noise before it arrived, and of a noise-only recording,
/// stood 14.9–19.8 dB above theirs (17 dB is what Gaussian noise gives over a 2 s
/// window). 36 dB leaves 16 dB above the noise and 20 dB below the reference.
pub const MIN_REF_PROMINENCE_DB: f64 = 36.0;

/// The end reference's peak must be at least this fraction of the start reference's:
/// it is the same chirp over the same path (0.94–1.04 in that session).
pub const MIN_END_REF_RATIO: f64 = 0.5;

impl Default for TimingConfig {
    fn default() -> Self {
        TimingConfig {
            max_latency_s: MAX_LATENCY_S,
            max_drift_ppm: 1000.0,
            ir_pre: 12_000,
            ir_len: 1 << 16,
            method: deconv::Method::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum TimingError {
    /// The capture ends before the plan does, or before the end reference arrived.
    CaptureTooShort,
    /// No matched-filter peak that is clearly the reference (silence, noise only).
    RefNotFound,
    /// Timing chirps may have been heard, but no sweep signal or non-finite audio came back.
    NoSound,
}

impl std::fmt::Display for TimingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TimingError::CaptureTooShort => write!(f, "capture too short for the plan"),
            TimingError::RefNotFound => write!(f, "timing reference not found"),
            TimingError::NoSound => write!(f, "no sound heard"),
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
    /// Matched-filter `|c|` at the start reference (see [`RefPeak::peak`]).
    pub ref_peak: f64,
    /// OS latency plus reference path delay, `a₀ − ref_pos` on the playback clock, s.
    pub latency_s: f64,
    /// Full deconvolution (time zero at `sweep_pos`, OS latency not removed).
    pub full: FullIr,
    /// Linear IR whose time zero is the reference arrival: its onset time is `d_c − d_R`.
    pub ir: Ir,
}

/// The strongest matched-filter peak in a searched window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RefPeak {
    /// Arrival, fractional sample index into the searched signal.
    pub at: f64,
    /// `|c|` at the peak (integer lag).
    pub peak: f64,
    /// Peak over the median `|c|` of the searched window, dB (infinite in a noise-free
    /// window).
    pub prominence_db: f64,
}

/// Matched-filter peak of `reference` within `[lo, hi)` (start indices searched), with
/// sinc-interpolated refinement ([`resample::refine_peak`]). When `sign` is `Some(s)`,
/// only peaks of that polarity (`c[i] * s > 0`) are considered, preventing a half-cycle
/// sign flip between the start and end references over the same acoustic path.
fn ref_peak_signed(
    x: &[f64],
    reference: &[f64],
    lo: usize,
    hi: usize,
    sign: Option<f64>,
) -> Option<(RefPeak, f64)> {
    let l = reference.len();
    let hi = hi.min(x.len().saturating_sub(l));
    if hi <= lo || l == 0 {
        return None;
    }
    let hw = resample::RESAMPLE_HALF_WIDTH as usize;
    let pad_lo = hw.min(lo);
    let pad_hi = hw.min(x.len().saturating_sub(l + hi));
    let seg = &x[lo - pad_lo..hi + pad_hi + l];
    let rev: Vec<f64> = reference.iter().rev().copied().collect();
    let conv = fft::convolve(seg, &rev);
    // c_full[k] = Σ x[lo - pad_lo + k + j]·ref[j]; searched slice is c_full[pad_lo..pad_lo + hi - lo].
    let c_full = &conv[l - 1..l - 1 + pad_lo + (hi - lo) + pad_hi];
    let c = &c_full[pad_lo..pad_lo + (hi - lo)];
    let (im, peak) = match sign {
        Some(s) => c.iter().enumerate().fold((0, 0.0f64), |(bi, bv), (i, &v)| {
            let sv = v * s;
            if sv > bv { (i, sv) } else { (bi, bv) }
        }),
        None => c.iter().enumerate().fold((0, 0.0f64), |(bi, bv), (i, &v)| {
            if v.abs() > bv { (i, v.abs()) } else { (bi, bv) }
        }),
    };
    if !(peak > 0.0 && peak.is_finite()) {
        return None;
    }
    let mut mags: Vec<f64> = c.iter().map(|v| v.abs()).collect();
    let mid = mags.len() / 2;
    let (_, median, _) = mags.select_nth_unstable_by(mid, f64::total_cmp);
    Some((
        RefPeak {
            at: (lo - pad_lo) as f64 + resample::refine_peak(c_full, pad_lo + im),
            peak,
            prominence_db: 20.0 * (peak / *median).log10(),
        },
        c[im].signum(),
    ))
}

/// Matched-filter peak of `reference` within `[lo, hi)` (start indices searched), with
/// sinc-interpolated refinement ([`resample::refine_peak`]). `None` when the window is
/// empty or holds nothing but zeros.
pub fn ref_peak(x: &[f64], reference: &[f64], lo: usize, hi: usize) -> Option<RefPeak> {
    ref_peak_signed(x, reference, lo, hi, None).map(|(p, _)| p)
}

/// Arrival (fractional sample index into `x`) of the strongest matched-filter peak of
/// `reference` within `[lo, hi)`: [`ref_peak`] without the evidence. It does not judge
/// whether that peak is the reference; [`analyze`] does.
pub fn find_ref(x: &[f64], reference: &[f64], lo: usize, hi: usize) -> Option<f64> {
    ref_peak(x, reference, lo, hi).map(|p| p.at)
}

/// Drift in ppm from two reference arrivals `a0`, `a1` (capture samples) that were played
/// `spacing` playback samples apart.
pub fn drift_ppm(a0: f64, a1: f64, spacing: usize) -> f64 {
    ((a1 - a0) / spacing as f64 - 1.0) * 1e6
}

/// Median of finite clock-drift readings (ppm), or `0.0` when none are finite.
pub fn median_drift(drifts: impl IntoIterator<Item = f64>) -> f64 {
    let mut v: Vec<f64> = drifts.into_iter().filter(|d| d.is_finite()).collect();
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f64::total_cmp);
    let mid = v.len() / 2;
    if v.len() % 2 == 1 {
        v[mid]
    } else {
        0.5 * (v[mid - 1] + v[mid])
    }
}

fn find_start(
    capture: &[f64],
    plan: &StimulusPlan,
    reference: &[f64],
    fs: f64,
    cfg: &TimingConfig,
) -> Result<(RefPeak, f64), TimingError> {
    if !capture.iter().all(|v| v.is_finite()) {
        return Err(TimingError::NoSound);
    }
    if capture.len() < plan.len {
        return Err(TimingError::CaptureTooShort);
    }
    let max_lat = (cfg.max_latency_s * fs).ceil() as usize;
    ref_peak_signed(
        capture,
        reference,
        plan.ref_pos,
        plan.ref_pos + max_lat,
        None,
    )
    .filter(|(p, _)| p.prominence_db >= MIN_REF_PROMINENCE_DB)
    .ok_or(TimingError::RefNotFound)
}

fn find_end(
    capture: &[f64],
    plan: &StimulusPlan,
    reference: &[f64],
    cfg: &TimingConfig,
    start: RefPeak,
    sign: f64,
) -> Result<f64, TimingError> {
    let spacing = plan.ref_spacing() as f64;
    if start.at + spacing + reference.len() as f64 > capture.len() as f64 {
        return Err(TimingError::CaptureTooShort);
    }
    let slack = (spacing * cfg.max_drift_ppm * 1e-6).ceil() as usize + 16;
    let expect1 = (start.at + spacing).round() as usize;
    // Same chirp over the same path with the same polarity: anything much weaker or
    // opposite sign is not the matching lobe of the end reference.
    ref_peak_signed(
        capture,
        reference,
        expect1.saturating_sub(slack),
        expect1 + slack,
        Some(sign),
    )
    .filter(|(p, _)| p.peak >= start.peak * MIN_END_REF_RATIO)
    .map(|(p, _)| p.at)
    .ok_or(TimingError::RefNotFound)
}

/// Estimate a capture's clock drift (ppm) from its start and end references without
/// resampling or deconvolving.
pub fn estimate_drift(
    capture: &[f64],
    plan: &StimulusPlan,
    reference: &[f64],
    fs: f64,
    cfg: &TimingConfig,
) -> Result<f64, TimingError> {
    if !capture.iter().all(|v| v.is_finite()) {
        return Err(TimingError::NoSound);
    }
    let (start, sign) = find_start(capture, plan, reference, fs, cfg)?;
    let a1 = find_end(capture, plan, reference, cfg, start, sign)?;
    Ok(drift_ppm(start.at, a1, plan.ref_spacing()))
}

/// Analyse one capture made with `plan`: find both references, estimate and remove
/// drift, gate out the references, deconvolve and window the linear IR with time zero
/// at the reference arrival.
pub fn analyze(
    capture: &[f64],
    plan: &StimulusPlan,
    sweep: &Sweep,
    reference: &[f64],
    cfg: &TimingConfig,
) -> Result<ChannelMeasurement, TimingError> {
    let start = find_start(capture, plan, reference, sweep.params.fs, cfg)?;
    analyze_from(capture, plan, sweep, reference, cfg, start, None)
}

/// As [`analyze`], using one shared clock drift `ppm` (e.g. the session median) for
/// every take rather than each take's own reading. Works even if the end reference was
/// cut off.
pub fn analyze_with_drift(
    capture: &[f64],
    plan: &StimulusPlan,
    sweep: &Sweep,
    reference: &[f64],
    cfg: &TimingConfig,
    ppm: f64,
) -> Result<ChannelMeasurement, TimingError> {
    let start = find_start(capture, plan, reference, sweep.params.fs, cfg)?;
    analyze_from(capture, plan, sweep, reference, cfg, start, Some(ppm))
}

/// As [`analyze`], but with `near = (around, slack, known_peak)` the start reference is
/// searched only within `slack` samples of `around` (an arrival already known, e.g. from
/// another sweep of the same stream, which shares its latency) and accepted when its peak
/// is at least [`MIN_END_REF_RATIO`] of `known_peak`: the same chirp over the same path.
/// A noise elsewhere in the full latency window then cannot outshine it.
pub fn analyze_near(
    capture: &[f64],
    plan: &StimulusPlan,
    sweep: &Sweep,
    reference: &[f64],
    cfg: &TimingConfig,
    near: (f64, usize, f64),
) -> Result<ChannelMeasurement, TimingError> {
    if !capture.iter().all(|v| v.is_finite()) {
        return Err(TimingError::NoSound);
    }
    let (around, slack, known_peak) = near;
    if capture.len() < plan.len {
        return Err(TimingError::CaptureTooShort);
    }
    let at = around.round().max(0.0) as usize;
    let start = ref_peak_signed(
        capture,
        reference,
        at.saturating_sub(slack),
        at + slack + 1,
        None,
    )
    .filter(|(p, _)| p.peak >= known_peak * MIN_END_REF_RATIO)
    .ok_or(TimingError::RefNotFound)?;
    analyze_from(capture, plan, sweep, reference, cfg, start, None)
}

/// The rest of [`analyze`] once `(start, start_sign)` is found. When `known_ppm` is
/// `Some(ppm)`, that shared clock drift is used directly without searching the end ref.
fn analyze_from(
    capture: &[f64],
    plan: &StimulusPlan,
    sweep: &Sweep,
    reference: &[f64],
    cfg: &TimingConfig,
    (start, start_sign): (RefPeak, f64),
    known_ppm: Option<f64>,
) -> Result<ChannelMeasurement, TimingError> {
    let fs = sweep.params.fs;
    let a0 = start.at;
    let spacing = plan.ref_spacing() as f64;
    let (a1, ppm) = match known_ppm {
        Some(ppm) => (a0 + spacing * (1.0 + ppm * 1e-6), ppm),
        None => {
            let a1 = find_end(capture, plan, reference, cfg, start, start_sign)?;
            (a1, drift_ppm(a0, a1, plan.ref_spacing()))
        }
    };

    // Resample every real clock drift (no 10 ppm threshold branch); skip only sub-0.05 ppm
    // noise below the ~0.03 ppm matched-filter floor (< 0.02 samples over a sweep).
    let corrected = ppm.abs() > 0.05;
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
    let peak = ir.samples.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    if !ir.samples.iter().all(|v| v.is_finite()) || peak == 0.0 {
        return Err(TimingError::NoSound);
    }
    let ref_energy: f64 = reference.iter().map(|v| v * v).sum();
    let ir_energy: f64 = ir.samples.iter().map(|v| v * v).sum();
    if ref_energy > 0.0 {
        let est_gain = start.peak / ref_energy;
        if est_gain > 0.0 && ir_energy < 1e-4 * est_gain * est_gain {
            return Err(TimingError::NoSound);
        }
    }
    let onset = crate::onset::onset_index(&ir.samples, crate::onset::DEFAULT_THRESHOLD_DB);
    if !onset.is_finite()
        || crate::repeats::noise_db(&ir, onset, &crate::repeats::CombineConfig::default()) > -20.0
    {
        return Err(TimingError::NoSound);
    }
    Ok(ChannelMeasurement {
        drift_ppm: ppm,
        drift_corrected: corrected,
        ref_arrivals: (a0, a1),
        ref_peak: start.peak,
        latency_s: offset / fs,
        full,
        ir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sweep::SweepParams;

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

    #[test]
    fn silent_sweep_body_and_nan_return_no_sound() {
        let fs = 48_000.0;
        let sw = Sweep::new(SweepParams::laptop(fs));
        let r = RefParams::default_at(fs);
        let plan = StimulusPlan::new(1, 0, 0, &sw, &r, 1.0);
        let mut cap = plan.render(&sw, &r.signal())[0].clone();
        // Keep chirps intact, silence only the sweep body.
        cap[plan.sweep_pos..plan.sweep_pos + sw.signal.len()].fill(0.0);
        let err = analyze(&cap, &plan, &sw, &r.signal(), &TimingConfig::default()).unwrap_err();
        assert_eq!(err, TimingError::NoSound);

        let mut cap_nan = plan.render(&sw, &r.signal())[0].clone();
        cap_nan[plan.sweep_pos + 100] = f64::NAN;
        let err_nan =
            analyze(&cap_nan, &plan, &sw, &r.signal(), &TimingConfig::default()).unwrap_err();
        assert_eq!(err_nan, TimingError::NoSound);
    }
}
