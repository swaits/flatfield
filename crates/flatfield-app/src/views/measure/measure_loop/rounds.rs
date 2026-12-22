//! What each round of the loop reads from its sweeps and sets for the next.

use super::*;

/// Each speaker's estimate in `plain` (as measured) reshaped into `curves` so that the
/// solve's correction is the gain the model wants next ([`adjust_for`], against the
/// last solve `sv`); its chart shows the estimate the solve is given.
pub(crate) fn reshape(
    sv: &crate::review::SolvedReview,
    channels: &[SpotChannel],
    wants: &[Option<(Vec<f64>, Vec<bool>)>],
    plain: &[SpeakerCurve],
    curves: &mut [SpeakerCurve],
    charts: &mut [Chart],
    cal: Option<&Calibration>,
) {
    let centres = push::centres();
    for (li, ch) in channels.iter().enumerate() {
        let (Some((want, chased)), Some(p), Some(curve), Some(chart)) = (
            &wants[li],
            plain.iter().find(|c| c.label == ch.label),
            curves.iter_mut().find(|c| c.label == ch.label),
            charts.iter_mut().find(|c| c.label == ch.label),
        ) else {
            continue;
        };
        let Some((_, shortfall)) = off_curve(sv, &ch.label, &p.curve, None, cal) else {
            continue;
        };
        curve.curve = p.curve.clone();
        curve
            .curve
            .adjust(&adjust_for(want, &shortfall, chased, &centres));
        chart.steady = Some(curve.curve.clone());
    }
}

/// Per band around [`push::centres`]: whether a solve refused the gain the model
/// wanted. The gain `filters` give the band (over the median gain of the `level`
/// bands, as [`Model::c`] counts gains) came out under both `want` and the gain the
/// band plays now (`played`) by more than `tol`: the solve's own rules turned the
/// request down (a narrow dip in the reshaped estimate is not filled:
/// [`flatfield_dsp::target::prepare`]), and playing it would give up what the band
/// already delivers.
pub(crate) fn refused(
    filters: &[flatfield_dsp::biquad::FilterSpec],
    fs: f64,
    freqs: &[f64],
    level: &[bool],
    want: &[f64],
    played: &[f64],
    tol: f64,
) -> Vec<bool> {
    let centres = push::centres();
    let g = band_gain(filters, fs, freqs, &centres);
    let mut scratch = vec![0.0; g.len()];
    let mid = flatfield_dsp::loop_model::median_of(&g, level, &mut scratch);
    (0..centres.len())
        .map(|b| {
            want[b].is_finite()
                && played[b].is_finite()
                && g[b].is_finite()
                && g[b] - mid < want[b].min(played[b]) - tol
        })
        .collect()
}

/// `curve`'s level in each 1/3-octave band around `centres`, dB (`NaN` for a band with a
/// point too quiet to measure, or with no point).
pub(crate) fn band_read(curve: &MeasuredCurve, centres: &[f64]) -> Vec<f64> {
    let edge = 2f64.powf(1.0 / 6.0);
    centres
        .iter()
        .map(|&c| {
            let (mut s, mut n) = (0.0, 0usize);
            for (i, &f) in curve.freqs_hz.iter().enumerate() {
                if f >= c / edge && f < c * edge {
                    if curve.is_quiet(i) {
                        return f64::NAN;
                    }
                    s += curve.uncalibrated_db[i];
                    n += 1;
                }
            }
            if n == 0 { f64::NAN } else { s / n as f64 }
        })
        .collect()
}

/// The gain `filters` give each 1/3-octave band around `centres` (its mean over the
/// points of `freqs` in the band), dB: the correction's shape, without its level.
pub(crate) fn band_gain(
    filters: &[flatfield_dsp::biquad::FilterSpec],
    fs: f64,
    freqs: &[f64],
    centres: &[f64],
) -> Vec<f64> {
    let c = Cascade::from_specs(filters, fs);
    let g: Vec<f64> = freqs
        .iter()
        .map(|&f| 20.0 * c.response(f.min(0.45 * fs)).norm().max(1e-12).log10())
        .collect();
    stopping::band_levels(freqs, &g, centres)
}

/// Per band around `centres`: whether solve `s` aims its correction at any point of it
/// for speaker `label` (as [`off_curve`] counts them).
pub(crate) fn chased_bands(
    s: &crate::review::SolvedReview,
    label: &str,
    centres: &[f64],
) -> Vec<bool> {
    let edge = 2f64.powf(1.0 / 6.0);
    let reg = s.regions.iter().find(|r| r.name == label);
    centres
        .iter()
        .map(|&c| {
            reg.is_some_and(|reg| {
                (0..s.freqs.len()).any(|i| {
                    s.freqs[i] >= c / edge
                        && s.freqs[i] < c * edge
                        && reg.in_range[i]
                        && reg.weight[i] > 0.0
                        && s.freqs[i] > reg.playable_low_hz
                })
            })
        })
        .collect()
}

/// What the next solve is told about a speaker, per band: `want` is the gain the
/// model wants each band to play next, and `shortfall` how far under the target the
/// estimate sits in each band ([`off_curve`]); the result, added to the estimate
/// ([`MeasuredCurve::adjust`]), makes its distance from the target the gain wanted, so
/// the solve's correction is that gain. Bands the solve does not aim at stay as they
/// are, and the mid band (500 Hz to 2 kHz), which sets the level, keeps its mean.
pub(crate) fn adjust_for(
    want: &[f64],
    shortfall: &[f64],
    chased: &[bool],
    centres: &[f64],
) -> Vec<f64> {
    let mut d: Vec<f64> = (0..centres.len())
        .map(|b| {
            if chased[b] && want[b].is_finite() {
                shortfall[b] - want[b]
            } else {
                f64::NAN
            }
        })
        .collect();
    let mid: Vec<f64> = centres
        .iter()
        .zip(&d)
        .filter(|(c, v)| (500.0..=2_000.0).contains(*c) && v.is_finite())
        .map(|(_, v)| *v)
        .collect();
    let off = if mid.is_empty() {
        0.0
    } else {
        mid.iter().sum::<f64>() / mid.len() as f64
    };
    for v in &mut d {
        *v = if v.is_finite() { *v - off } else { 0.0 };
    }
    d
}

/// `estimate` through `f`'s filters, every gain delivered in full: what the solve that
/// was given `estimate` expects the next round to measure.
pub(crate) fn through_filters(estimate: &MeasuredCurve, f: &SweepFilter, fs: f64) -> MeasuredCurve {
    let mut p = estimate.clone();
    let c = Cascade::from_specs(&f.filters, fs);
    let g: Vec<f64> = p
        .freqs_hz
        .iter()
        .map(|&hz| 20.0 * c.response(hz.min(0.45 * fs)).norm().max(1e-12).log10())
        .collect();
    p.add_db(&g);
    p
}

/// Each band's starting boost limits from the safe-level probe `p`: a level the probe
/// played clean is a boost proven clean (the band driven that much harder than the plain
/// sweep). Where the probe saw strain it was the level that failed, not a boost: a boost
/// over the rest is played with the band at or under its last clean level
/// ([`safe_level::lift_db`]), so nothing is held against it.
pub(crate) fn boosts_from_probe(p: &BandLimits) -> BandLimits {
    let mut l = BandLimits::new();
    for (x, from) in l.bands.iter_mut().zip(&p.bands) {
        x.clean_db = from.clean_db.clamp(0.0, push::CEILING_DB);
        if x.clean_db >= push::CEILING_DB - 0.25 {
            x.why = push::Why::Ceiling;
        }
    }
    l
}

/// The boost a sweep through `f` gave each 1/3-octave band around `centres` over the
/// rest of the sweep, dB: the most the filters' gain reached anywhere in the band (with
/// playback's clip-safety scale). Played louder by the preamp's cut (the test
/// level), no part of the band played more than this louder than the plain sweep. The
/// most, not the centre's: a solve may boost the band up to its limit at any point, and
/// the band's measured rise and distortion ([`push::Limits::learn`]) cover its whole
/// shape, so the limit it proves is the largest boost the band actually played.
#[must_use]
pub fn played_db(base: &MeasureRequest, f: &SweepFilter, centres: &[f64]) -> Vec<f64> {
    /// Points per band the gain is read at.
    const READS: usize = 16;
    let fs = f64::from(base.sample_rate);
    let c = Cascade::from_specs(&f.filters, fs);
    let g = played(base, f).gain_db - f.gain_db;
    let edge = 2f64.powf(1.0 / 6.0);
    centres
        .iter()
        .map(|&hz| {
            (0..=READS)
                .map(|k| {
                    let at = hz / edge * (edge * edge).powf(k as f64 / READS as f64);
                    20.0 * c.response(at.min(0.45 * fs)).norm().max(1e-12).log10()
                })
                .fold(f64::NEG_INFINITY, f64::max)
                + g
        })
        .collect()
}

/// Per band around `centres`: how much less the response measured through `filters`
/// (`meas`, the correction's gain removed) rose over the plain sweep (`plain`) than the
/// filters asked, dB. A level change between rounds (the person moved, the room) is not
/// the speaker: the median difference over 100 Hz–10 kHz is taken out first.
#[must_use]
pub fn short_db(
    plain: &MeasuredCurve,
    meas: &MeasuredCurve,
    filters: &[flatfield_dsp::biquad::FilterSpec],
    fs: f64,
    centres: &[f64],
) -> Vec<f64> {
    let c = Cascade::from_specs(filters, fs);
    let diff: Vec<f64> = plain
        .freqs_hz
        .iter()
        .enumerate()
        .map(|(i, &f)| {
            // Too quiet in either: the level there is not known.
            if plain.is_quiet(i) || meas.is_quiet(i) {
                return f64::NAN;
            }
            plain.uncalibrated_db[i] + 20.0 * c.response(f).norm().max(1e-12).log10()
                - meas.uncalibrated_db.get(i).copied().unwrap_or(f64::NAN)
        })
        .collect();
    let mut mid: Vec<f64> = plain
        .freqs_hz
        .iter()
        .zip(&diff)
        .filter(|(f, d)| (100.0..=10_000.0).contains(*f) && d.is_finite())
        .map(|(_, d)| *d)
        .collect();
    mid.sort_by(f64::total_cmp);
    let m = mid.get(mid.len() / 2).copied().unwrap_or(0.0);
    let d: Vec<f64> = diff.iter().map(|v| v - m).collect();
    stopping::band_levels(&plain.freqs_hz, &d, centres)
}

/// How far `curve` (one measurement of speaker `label` at a spot) is off the house curve
/// in solve `s`: the RMS over the range the correction aims at, weighted as Review's own
/// error is, dB; and per push band ([`push::centres`]) how far below the curve it sits on
/// average (positive: short).
///
/// The level is the solve's own: the target is anchored to the speaker's mid-band
/// mean, so `curve` is matched by its mid-band mean with `played` (the shape of the
/// correction it was measured through, dB on the solve's grid; `None`: none) taken
/// out. Matching the corrected curve by its own mid-band mean instead would read a
/// correction that cuts the mid-band peaks and leaves its dips as a level change: on
/// a noiseless linear laptop with two dips there the ideal correction read +0.4 dB
/// in every band, and the loop chased that offset round after round.
#[must_use]
pub fn off_curve(
    s: &crate::review::SolvedReview,
    label: &str,
    curve: &MeasuredCurve,
    played: Option<&[f64]>,
    cal: Option<&Calibration>,
) -> Option<(f64, Vec<f64>)> {
    let reg = s.regions.iter().find(|r| r.name == label)?;
    let n = s.freqs.len().min(curve.uncalibrated_db.len());
    let x: Vec<f64> = (0..n)
        .map(|i| {
            let (f, d) = (s.freqs[i], curve.uncalibrated_db[i]);
            cal.map_or(d, |c| c.apply_db(f, d)) - reg.target_db[i]
        })
        .collect();
    let mid: Vec<f64> = (0..n)
        .filter(|&i| (500.0..=2_000.0).contains(&s.freqs[i]))
        .map(|i| x[i] - played.and_then(|p| p.get(i)).copied().unwrap_or(0.0))
        .collect();
    if mid.is_empty() {
        return None;
    }
    let off = mid.iter().sum::<f64>() / mid.len() as f64;
    let chased =
        |i: usize| reg.in_range[i] && reg.weight[i] > 0.0 && s.freqs[i] > reg.playable_low_hz;
    let (mut num, mut den) = (0.0, 0.0);
    for i in (0..n).filter(|&i| chased(i)) {
        num += reg.weight[i] * (x[i] - off).powi(2);
        den += reg.weight[i];
    }
    if den <= 0.0 {
        return None;
    }
    let centres = push::centres();
    let edge = 2f64.powf(1.0 / 6.0);
    let shortfall = centres
        .iter()
        .map(|&c| {
            let v: Vec<f64> = (0..n)
                .filter(|&i| chased(i) && s.freqs[i] >= c / edge && s.freqs[i] < c * edge)
                .map(|i| off - x[i])
                .collect();
            if v.is_empty() {
                0.0
            } else {
                v.iter().sum::<f64>() / v.len() as f64
            }
        })
        .collect();
    Some(((num / den).sqrt(), shortfall))
}

/// Review's number for speaker `label` in solve `s`: its RMS distance from the house
/// curve over the corrected range, before and after the correction, dB (Review's chart
/// header and loudness line show exactly these).
#[must_use]
pub fn review_miss(s: &crate::review::SolvedReview, label: &str) -> Option<(f64, f64)> {
    s.speaker_plots
        .iter()
        .find(|p| p.name == label)
        .map(|p| (p.miss_before_db, p.miss_after_db))
}

/// How far off the house curve a finished spot measured: Review's session number
/// ([`crate::review::SolvedReview::session_miss`]) of the loop's last solve, dB; `None`
/// before any.
#[must_use]
pub fn session_error_db(view: &LoopView) -> Option<f64> {
    view.solve.as_ref().map(|s| s.session_miss().1)
}

/// Bands still being pushed (an open try), across speakers, while any is pending.
pub(crate) fn pushing_bands(proven: &[(String, BandLimits)], pending: bool) -> usize {
    if !pending {
        return 0;
    }
    proven
        .iter()
        .map(|(_, l)| (0..l.bands.len()).filter(|&b| l.open(b)).count())
        .max()
        .unwrap_or(0)
}

/// Plain words for each band whose boost limit `after` found and `before` did not know.
pub(crate) fn limit_notes(speaker: &str, before: &BandLimits, after: &BandLimits) -> Vec<String> {
    before
        .bands
        .iter()
        .zip(&after.bands)
        .filter(|(b, a)| a.bad_db.is_some() && a.bad_db != b.bad_db)
        .map(|(_, a)| {
            let what = match a.why {
                push::Why::Distorts => "distorts",
                _ => "gets no louder",
            };
            format!(
                "{speaker}, around {}: {what} with {:+.1} dB, so less boost is tried there.",
                hz_words(a.hz),
                a.bad_db.unwrap_or(0.0)
            )
        })
        .collect()
}

/// Re-analyse every take whose clock differs from the shared session median `ppm`.
pub(crate) fn retime_takes(takes: &mut [Vec<Take>], captures: &[SessionCapture], ppm: f64) {
    let cfg = TimingConfig::default();
    for take in takes
        .iter_mut()
        .flatten()
        .filter(|t| (t.used_ppm - ppm).abs() > 0.01)
    {
        let Some((_, sweep, reference, plan, x)) = captures
            .get(take.capture_idx)
            .and_then(crate::spots::capture_setup)
        else {
            continue;
        };
        let Ok(mut analysis) = timing::analyze_with_drift(&x, &plan, &sweep, &reference, &cfg, ppm)
        else {
            continue;
        };
        if take.clip_scale < 1.0 && take.clip_scale > 0.0 {
            analysis
                .ir
                .samples
                .iter_mut()
                .for_each(|v| *v /= take.clip_scale);
        }
        take.raw = match &mut take.through {
            Some((ir, f)) => {
                *ir = analysis.ir.clone();
                remove(&analysis.ir, &f.filters, f.gain_db)
            }
            None => analysis.ir,
        };
        take.used_ppm = ppm;
        take.raw_curve = OnceCell::new();
        take.through_curve = OnceCell::new();
    }
}

/// One round's take of a sweep played through `f` (`None`: plain), `lift` dB louder.
pub(crate) fn take_of(
    base: &MeasureRequest,
    m: &MeasureResult,
    f: Option<&SweepFilter>,
    lift: f64,
) -> Take {
    match f {
        Some(f) => Take {
            raw: remove(&m.ir, &f.filters, f.gain_db),
            level_db: lift
                + played_level_db(
                    &f.filters,
                    played(base, f).gain_db,
                    m.ir.fs,
                    CombineConfig::default().band_hz,
                ),
            through: Some((m.ir.clone(), f.clone())),
            capture_idx: 0,
            clip_scale: clip_scale(base, f),
            drift_ppm: m.drift_ppm,
            used_ppm: m.drift_ppm,
            raw_curve: OnceCell::new(),
            through_curve: OnceCell::new(),
        },
        None => Take {
            raw: m.ir.clone(),
            level_db: lift,
            through: None,
            capture_idx: 0,
            clip_scale: 1.0,
            drift_ppm: m.drift_ppm,
            used_ppm: m.drift_ppm,
            raw_curve: OnceCell::new(),
            through_curve: OnceCell::new(),
        },
    }
}

/// Each chart's target at this spot from `s`: the curve as defined (the solve's
/// `target_db`) over the whole axis, at the level the spot's estimate sits at (the
/// estimate minus its deviation from target). The line is set by the spot's first solve
/// and never moves after it (the curve is the curve); later solves change only the
/// limits, so only the "can't play this low" band may move. `prior` is how many spots
/// were measured before.
pub(crate) fn set_targets(
    charts: &mut [Chart],
    s: &crate::review::SolvedReview,
    prior: usize,
    cal: Option<&Calibration>,
) {
    for (ci, (chart, reg)) in charts.iter_mut().zip(&s.regions).enumerate() {
        let (Some(st), Some(dev)) = (&chart.steady, reg.deviation_db.get(prior)) else {
            continue;
        };
        let limits = s.speaker_plots.get(ci).map(|sp| Limits {
            low_hz: sp.lf_cutoff_hz,
            upper_hz: sp.upper_limit_hz,
            miss: (sp.miss_before_db, sp.miss_after_db),
        });
        if !chart.target.is_empty() {
            chart.limits = limits;
            continue;
        }
        // The offset is a constant: averaged over the in-range mid band, so one noisy
        // point cannot move the line.
        let pick: Vec<usize> = (0..s.freqs.len())
            .filter(|&i| reg.in_range[i] && (500.0..=2_000.0).contains(&s.freqs[i]))
            .collect();
        if pick.is_empty() {
            continue;
        }
        let solver_db = st.solver_uncalibrated_db();
        let shift = pick
            .iter()
            .map(|&i| {
                let f = s.freqs[i];
                let k = st
                    .freqs_hz
                    .partition_point(|&g| g < f)
                    .min(st.freqs_hz.len() - 1);
                let at = cal.map_or(solver_db[k], |c| c.apply_db(st.freqs_hz[k], solver_db[k]));
                at - dev[i] - reg.target_db[i]
            })
            .sum::<f64>()
            / pick.len() as f64;
        chart.target = s
            .freqs
            .iter()
            .zip(&reg.target_db)
            .filter(|(f, _)| **f >= st.f_lo)
            .map(|(f, t)| PlotPoint::new(f.log10(), t + shift))
            .collect();
        chart.limits = limits;
    }
}
