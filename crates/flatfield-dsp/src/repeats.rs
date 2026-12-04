//! Combining repeated sweeps of one channel at one spot (SPEC §5.1).
//!
//! Each take is scored for noise in the parts of its linear IR that should be silent: the
//! lead-in before the onset and the last part of the window, after the decay. An
//! exponential sweep spreads a short broadband noise (a door, a bark) across the
//! deconvolved result, so such a take's score jumps well above its partners'. A take
//! whose score is more than [`SPOILED_DB`] above the lower median of the others is
//! rejected, and the caller is told to re-take until [`CombineConfig::want`] takes are
//! kept. The kept takes are aligned to a common onset (sub-sample, by a frequency-domain
//! phase shift) and combined per frequency bin by the median (see [`combine_bins`]).
//! See `docs/dsp-rationale.md`, "Repeated sweeps and the per-frequency median".

use crate::biquad::{Cascade, FilterSpec};
use crate::deconv::Ir;
use crate::fft;
use crate::onset;
use num_complex::Complex64;
use std::f64::consts::PI;

/// A take is spoiled when its noise score exceeds the lower median of its partners' by
/// more than this, dB.
pub const SPOILED_DB: f64 = 6.0;

/// Settings for [`combine`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CombineConfig {
    /// Kept takes wanted; fewer asks for a re-take ([`Combined::need_retake`]).
    pub want: usize,
    /// Band (Hz) of the per-take deviation shown to the user.
    pub band_hz: (f64, f64),
    /// Lead-in excluded before the onset when scoring noise, seconds (pre-ringing of
    /// the band-limited IR).
    pub guard_s: f64,
    /// Fraction of the window, at its end, scored as the late (decayed) tail.
    pub tail_fraction: f64,
}

impl Default for CombineConfig {
    fn default() -> Self {
        CombineConfig {
            want: 3,
            band_hz: (100.0, 16_000.0),
            guard_s: 0.05,
            tail_fraction: 0.25,
        }
    }
}

/// What happened to one take.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Verdict {
    Kept,
    /// Noise score `excess_db` above the lower median of the other takes.
    Spoiled {
        excess_db: f64,
    },
}

/// One take's scores and verdict.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TakeReport {
    /// Mean noise power in the silent regions relative to the IR's peak power, dB, at
    /// the level the take played ([`combine_played`]).
    pub noise_db: f64,
    /// Onset relative to the IR's time zero, samples.
    pub arrival: f64,
    /// Largest 1/6-octave smoothed magnitude difference from the combined response in
    /// [`CombineConfig::band_hz`], dB (informational).
    pub deviation_db: f64,
    pub verdict: Verdict,
}

/// Result of [`combine`].
#[derive(Clone, Debug)]
pub struct Combined {
    /// Combined IR, same length and rate as the takes; time zero as in the first take,
    /// onset at the median arrival of the kept takes.
    pub ir: Ir,
    pub takes: Vec<TakeReport>,
    /// Fewer than `want` takes were kept: take another.
    pub need_retake: bool,
}

/// Noise score of `ir` (onset at index `onset`): mean power in `[0, onset − guard)` and
/// in the last `tail_fraction` of the window, relative to the peak power, dB.
pub fn noise_db(ir: &Ir, onset: f64, cfg: &CombineConfig) -> f64 {
    let x = &ir.samples;
    let peak = x.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    let pre_end = (onset - cfg.guard_s * ir.fs).floor().max(0.0) as usize;
    let tail_start = ((x.len() as f64 * (1.0 - cfg.tail_fraction)) as usize).max(pre_end);
    let pre = &x[..pre_end.min(x.len())];
    let tail = &x[tail_start.min(x.len())..];
    let n = (pre.len() + tail.len()).max(1) as f64;
    let e = pre.iter().chain(tail).map(|v| v * v).sum::<f64>() / n;
    10.0 * ((e + 1e-300) / (peak * peak + 1e-300)).log10()
}

fn median(v: &mut [f64]) -> f64 {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        0.5 * (v[n / 2 - 1] + v[n / 2])
    }
}

/// Per-bin combination of aligned spectra: sort the takes by magnitude at that bin and
/// take the middle one's complex value (odd count) or the mean of the middle two (even
/// count). So the magnitude is the per-frequency median and the phase comes from the
/// take holding it; one take (or a minority) that is far off at a frequency cannot move
/// the result there. Two takes give their coherent mean, one take itself.
pub fn combine_bins(spectra: &[Vec<Complex64>]) -> Vec<Complex64> {
    assert!(!spectra.is_empty(), "nothing to combine");
    let n = spectra[0].len();
    let k = spectra.len();
    let mut col: Vec<Complex64> = Vec::with_capacity(k);
    (0..n)
        .map(|b| {
            col.clear();
            col.extend(spectra.iter().map(|s| s[b]));
            col.sort_by(|a, c| a.norm_sqr().total_cmp(&c.norm_sqr()));
            if k % 2 == 1 {
                col[k / 2]
            } else {
                (col[k / 2 - 1] + col[k / 2]) * 0.5
            }
        })
        .collect()
}

/// 1/6-octave power-smoothed level (dB) of an rfft spectrum on a log grid over `band`.
fn smoothed_db(spec: &[Complex64], fs: f64, n: usize, band: (f64, f64)) -> Vec<f64> {
    let grid = crate::response::log_grid(band.0, band.1.min(fs / 2.0 * 0.99), 12);
    let half = 2f64.powf(1.0 / 12.0);
    grid.iter()
        .map(|&f| {
            let lo = ((f / half) * n as f64 / fs).ceil() as usize;
            let hi = (((f * half) * n as f64 / fs).floor() as usize)
                .max(lo)
                .min(spec.len() - 1);
            let p = spec[lo..=hi].iter().map(|c| c.norm_sqr()).sum::<f64>() / (hi - lo + 1) as f64;
            10.0 * (p + 1e-300).log10()
        })
        .collect()
}

/// The level a sweep played at relative to the plain sweep, dB: `gain_db` plus the mean
/// gain of `filters` over `band` (on a 1/12-octave grid). A take played this much
/// quieter and then divided back to the plain level has its room noise raised by the
/// same amount; [`combine_played`] takes it back off before comparing noise scores.
#[must_use]
pub fn played_level_db(filters: &[FilterSpec], gain_db: f64, fs: f64, band: (f64, f64)) -> f64 {
    if filters.is_empty() {
        return gain_db;
    }
    let c = Cascade::from_specs(filters, fs);
    let grid = crate::response::log_grid(band.0, band.1.min(fs / 2.0 * 0.99), 12);
    let mean = grid
        .iter()
        .map(|&f| 20.0 * c.response(f).norm().max(1e-12).log10())
        .sum::<f64>()
        / grid.len().max(1) as f64;
    gain_db + mean
}

/// Combine repeated takes of the same channel at the same spot.
///
/// # Panics
///
/// Panics if `takes` is empty or the takes differ in length or sample rate.
pub fn combine(takes: &[Ir], cfg: &CombineConfig) -> Combined {
    combine_played(takes, &[], cfg)
}

/// As [`combine`], for takes that played at different levels: `played_db[i]` is the
/// level take `i` played at relative to the plain sweep ([`played_level_db`]; missing
/// entries are 0). Each take has had its correction divided out, which raised its room
/// noise by `-played_db[i]`, so its noise score is compared at the level it played:
/// a quiet room stays quiet whatever correction a sweep played through.
///
/// # Panics
///
/// As [`combine`].
pub fn combine_played(takes: &[Ir], played_db: &[f64], cfg: &CombineConfig) -> Combined {
    assert!(!takes.is_empty(), "no takes to combine");
    let n = takes[0].samples.len();
    let fs = takes[0].fs;
    assert!(
        takes.iter().all(|t| t.samples.len() == n && t.fs == fs),
        "takes must share length and sample rate"
    );

    let onsets: Vec<f64> = takes
        .iter()
        .map(|t| onset::onset_index(&t.samples, onset::DEFAULT_THRESHOLD_DB))
        .collect();
    let noise: Vec<f64> = takes
        .iter()
        .zip(&onsets)
        .enumerate()
        .map(|(i, (t, &o))| noise_db(t, o, cfg) + played_db.get(i).copied().unwrap_or(0.0))
        .collect();

    // Spoiled: noise above the lower median of the others by more than SPOILED_DB.
    let verdicts: Vec<Verdict> = (0..takes.len())
        .map(|i| {
            let mut others: Vec<f64> = (0..takes.len())
                .filter(|&j| j != i)
                .map(|j| noise[j])
                .collect();
            if others.is_empty() {
                return Verdict::Kept;
            }
            others.sort_by(f64::total_cmp);
            let reference = others[(others.len() - 1) / 2];
            let excess = noise[i] - reference;
            if excess > SPOILED_DB {
                Verdict::Spoiled { excess_db: excess }
            } else {
                Verdict::Kept
            }
        })
        .collect();
    let kept: Vec<usize> = (0..takes.len())
        .filter(|&i| verdicts[i] == Verdict::Kept)
        .collect();

    // Align every take so its onset sits at t0 of the first take + median kept arrival.
    let arrivals: Vec<f64> = takes.iter().zip(&onsets).map(|(t, &o)| o - t.t0).collect();
    let mut kept_arr: Vec<f64> = kept.iter().map(|&i| arrivals[i]).collect();
    let target = takes[0].t0 + median(&mut kept_arr);
    let spectra: Vec<Vec<Complex64>> = takes
        .iter()
        .zip(&onsets)
        .map(|(t, &o)| {
            let d = target - o; // delay to apply, samples
            let mut s = fft::rfft(&t.samples, n);
            for (k, c) in s.iter_mut().enumerate() {
                *c *= Complex64::from_polar(1.0, -2.0 * PI * k as f64 * d / n as f64);
            }
            s
        })
        .collect();
    let kept_spectra: Vec<Vec<Complex64>> = kept.iter().map(|&i| spectra[i].clone()).collect();
    let comb = combine_bins(&kept_spectra);

    let comb_db = smoothed_db(&comb, fs, n, cfg.band_hz);
    let reports = (0..takes.len())
        .map(|i| {
            let d = smoothed_db(&spectra[i], fs, n, cfg.band_hz);
            let deviation_db = d
                .iter()
                .zip(&comb_db)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f64, f64::max);
            TakeReport {
                noise_db: noise[i],
                arrival: arrivals[i],
                deviation_db,
                verdict: verdicts[i],
            }
        })
        .collect();

    let mut samples = fft::irfft(&comb, n);
    samples.truncate(n);
    Combined {
        ir: Ir {
            samples,
            fs,
            t0: takes[0].t0,
        },
        takes: reports,
        need_retake: kept.len() < cfg.want,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn median_bin_picks_middle_take() {
        let s = vec![
            vec![Complex64::new(1.0, 0.0)],
            vec![Complex64::new(0.0, 5.0)],
            vec![Complex64::new(0.0, 2.0)],
        ];
        assert_eq!(combine_bins(&s)[0], Complex64::new(0.0, 2.0));
        assert_eq!(
            combine_bins(&s[..2])[0],
            Complex64::new(0.5, 2.5),
            "two takes: coherent mean"
        );
    }
}
