//! Solving the correction from the measurements, and fitting it to each app.

use super::*;

/// Build plain `ChannelMeasurements` from the measured spots for each individual speaker
/// channel (excluding `TOGETHER_LABEL`), weighting each spot by `spot_weights` (1.0 past
/// its end). Never includes `model_adjust_db`: used for display ("before").
pub fn build_channel_measurements(
    spots: &[Option<SpotMeasurement>],
    spot_weights: &[f64],
    cal: Option<&Calibration>,
) -> Vec<ChannelMeasurements> {
    build_channels_inner(spots, spot_weights, cal, false)
}

/// As [`build_channel_measurements`], applying each spot's saved `model_adjust_db` for
/// the correction solver only so reopening a session gives the same correction while
/// Review and Measure draw the plain measurement.
pub fn build_solver_channel_measurements(
    spots: &[Option<SpotMeasurement>],
    spot_weights: &[f64],
    cal: Option<&Calibration>,
) -> Vec<ChannelMeasurements> {
    build_channels_inner(spots, spot_weights, cal, true)
}

pub(crate) fn build_channels_inner(
    spots: &[Option<SpotMeasurement>],
    spot_weights: &[f64],
    cal: Option<&Calibration>,
    include_model_adjust: bool,
) -> Vec<ChannelMeasurements> {
    let freqs = grid();
    let mut labels: Vec<String> = Vec::new();
    for m in spots.iter().flatten() {
        for c in &m.curves {
            if c.label != TOGETHER_LABEL && !labels.contains(&c.label) {
                labels.push(c.label.clone());
            }
        }
    }

    labels
        .into_iter()
        .filter_map(|label| {
            let mut positions = Vec::new();
            let mut weights = Vec::new();
            for (i, m) in spots
                .iter()
                .enumerate()
                .filter_map(|(i, m)| m.as_ref().map(|m| (i, m)))
            {
                if let Some(sc) = m.curves.iter().find(|c| c.label == label)
                    && sc.curve.uncalibrated_db.len() == freqs.len()
                {
                    let raw_db = if include_model_adjust {
                        sc.curve.solver_uncalibrated_db()
                    } else {
                        sc.curve.uncalibrated_db.clone()
                    };
                    // Too quiet to measure: NaN, which the solve neither aims at nor
                    // corrects (flatfield_dsp::target::prepare).
                    let calibrated: Vec<f64> = freqs
                        .iter()
                        .zip(&raw_db)
                        .enumerate()
                        .map(|(i, (&f, &raw))| match cal {
                            _ if sc.curve.is_quiet(i) => f64::NAN,
                            Some(c) => c.apply_db(f, raw),
                            None => raw,
                        })
                        .collect();
                    positions.push(calibrated);
                    weights.push(spot_weights.get(i).copied().unwrap_or(1.0));
                }
            }
            if positions.is_empty() {
                return None;
            }
            Some(ChannelMeasurements {
                name: label,
                positions,
                weights,
            })
        })
        .collect()
}

/// Build the solve fingerprint: every input [`compute_solve`] reads besides the
/// decisions — per channel, its name, which spots are present, the position
/// weights, and every grid point of every spot's curve (exact `f64` bits via
/// [`f64::to_bits`], so identical data always gives the identical key and any
/// re-measure, at any frequency, changes it) — plus every row of the
/// calibration table (frequency, dB, phase). The calibration is hashed as
/// loaded rather than sampled, so a file that differs anywhere re-solves
/// instead of trusting a fingerprint that may have missed the difference.
///
/// Cheap on purpose: `poll` rebuilds this on the UI thread. One FNV-1a word per
/// value; a two-spot stereo session is ~2k words and builds in microseconds
/// (measured in the `solve_key_cost` test).
pub(crate) fn make_solve_key(
    decisions: &Decisions,
    channels: &[ChannelMeasurements],
    cal: Option<&Calibration>,
) -> SolveKey {
    let spot_count = channels.first().map_or(0, |c| c.positions.len());
    let mut inputs = FNV_OFFSET_BASIS;
    mix_word(&mut inputs, channels.len() as u64);
    for ch in channels {
        mix_word(&mut inputs, ch.positions.len() as u64);
        mix_word(&mut inputs, ch.weights.len() as u64);
        for position in &ch.positions {
            mix_word(&mut inputs, position.len() as u64);
            for &db in position {
                mix_word(&mut inputs, db.to_bits());
            }
        }
        for &w in &ch.weights {
            mix_word(&mut inputs, w.to_bits());
        }
        for &b in ch.name.as_bytes() {
            mix_word(&mut inputs, b as u64);
        }
    }
    if let Some(c) = cal {
        mix_word(&mut inputs, c.points.len() as u64);
        for p in &c.points {
            mix_word(&mut inputs, p.freq_hz.to_bits());
            mix_word(&mut inputs, p.db.to_bits());
            mix_word(&mut inputs, p.phase_deg.map_or(0, f64::to_bits));
        }
    }
    SolveKey {
        decisions: decisions.clone(),
        spot_count,
        cal_present: cal.is_some(),
        inputs,
    }
}

/// FNV-1a 64-bit offset basis and prime: a cheap, exact word mix (one
/// xor-multiply per value) with good avalanche over the key's few thousand words.
pub(crate) const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;

pub(crate) const FNV_PRIME: u64 = 0x100_0000_01b3;

/// Fold one `u64` word into the running hash.
#[inline]
pub(crate) fn mix_word(h: &mut u64, word: u64) {
    *h = (*h ^ word).wrapping_mul(FNV_PRIME);
}

/// Run the optimizer for `decisions` and `channels`: the ideal correction, then its
/// realization under the PipeWire profile's limits, which is what Review shows.
/// (Other apps' limits are realized on demand by [`realize_profiles`].)
#[must_use]
/// Whose filter arithmetic `profile`'s fit predicts with: EasyEffects' own for its
/// presets, the textbook sections for every other format.
pub(crate) fn engine_of(profile: &Profile) -> Engine {
    if profile.format == flatfield_export::FormatId::Easyeffects {
        Engine::EasyEffects
    } else {
        Engine::Textbook
    }
}

pub fn compute_solve(decisions: &Decisions, channels: &[ChannelMeasurements]) -> SolvedReview {
    compute_solve_until(decisions, channels, &never).expect("a solve that never stops ends")
}

/// [`compute_solve`] that gives up as soon as `stop` returns true (checked inside the
/// solver's iteration loops, so a solve nobody waits for ends within milliseconds);
/// `None` when it gave up.
#[must_use]
pub fn compute_solve_until(
    decisions: &Decisions,
    channels: &[ChannelMeasurements],
    stop: Stop<'_>,
) -> Option<SolvedReview> {
    compute_solve_from_until(decisions, channels, None, REPEAT_FLOOR_DB, stop)
}

/// [`compute_solve_until`] starting from `previous`, the last round's correction for
/// these speakers and this output (the Measure loop's solves): it is kept exactly
/// unless it now passes a limit or the new fit is closer to the curve by more than
/// `floor_db`, the measured repeatability ([`flatfield_dsp::repeats::floor_db`]; see
/// [`flatfield_dsp::optimize::solve_from`]). A `previous` for other speakers is
/// ignored and the solve is cold.
#[must_use]
pub fn compute_solve_from_until(
    decisions: &Decisions,
    channels: &[ChannelMeasurements],
    previous: Option<&Realized>,
    floor_db: f64,
    stop: Stop<'_>,
) -> Option<SolvedReview> {
    compute_solve_with_solver_until(decisions, channels, channels, previous, floor_db, stop)
}

/// Like [`compute_solve_from_until`], solving from `solver_channels` (which may carry
/// `model_adjust_db` from the Measure loop) while drawing the "before" plots and scores
/// from `display_channels` (the plain measurement).
#[must_use]
pub fn compute_solve_with_solver_until(
    decisions: &Decisions,
    display_channels: &[ChannelMeasurements],
    solver_channels: &[ChannelMeasurements],
    previous: Option<&Realized>,
    floor_db: f64,
    stop: Stop<'_>,
) -> Option<SolvedReview> {
    let freqs = grid();
    let target = decisions.to_target();
    let rules = decisions.rules_for(solver_channels);
    let mut regions = prepare(&freqs, solver_channels, &target, &rules);
    if stop() {
        return None;
    }
    let mut id = ideal_until(&freqs, &regions, stop)?;

    let mode = decisions.channel_mode.to_dsp(regions.len());
    let profiles =
        flatfield_export::list_profiles().unwrap_or_else(|_| flatfield_export::builtin_profiles());
    let primary_profile = profiles
        .iter()
        .find(|p| p.id == PRIMARY_PROFILE_ID)
        .or(profiles.first())
        .cloned()
        .unwrap_or_else(|| flatfield_export::builtin_profiles().remove(0));
    let bank = &primary_profile.constraints;
    let eff_mode = effective_mode(bank, mode);
    let balance = !decisions.pushing && eff_mode != ChannelMode::Global && regions.len() >= 2;
    let unpaired = balance.then(|| Arc::new((regions.clone(), id.clone())));
    let mut pair_note = None;
    if let Some(base) = &unpaired {
        balance_pairs_until(&freqs, &mut regions, &mut id, eff_mode, stop)?;
        // Matched to each other, a pair must still end no further from the curve than
        // with no correction, on Review's own number. If full matching would, the most
        // matching that does not is used, and Review says so; if none does, the full
        // matching stays and Review names the speaker that holds the pair back.
        let miss = |regs: &[ChannelRegion], curves: Option<&[Vec<f64>]>| {
            pair_miss_db(
                &freqs,
                display_channels,
                regs,
                curves,
                decisions.correct_up_to_hz,
            )
        };
        let before = miss(&regions, None);
        if miss(&regions, Some(&id.curves_db)) > before {
            let weakest = weakest_of_pairs(&freqs, display_channels, &regions, &base.1, decisions);
            let mut partly = None;
            for share in [0.5, 0.0] {
                let (mut r, mut i) = (base.0.clone(), base.1.clone());
                balance_pairs_partly_until(&freqs, &mut r, &mut i, eff_mode, share, stop)?;
                if miss(&r, Some(&i.curves_db)) <= before {
                    partly = Some((r, i));
                    break;
                }
            }
            pair_note = Some(if let Some((r, i)) = partly {
                (regions, id) = (r, i);
                format!(
                    "Your speakers are matched only partly: matching them fully to {weakest} \
                     would leave them further from your target than no correction."
                )
            } else {
                format!(
                    "{} holds the pair back: matched to it, your speakers end further from \
                     your target than with no correction.",
                    capitalized(&weakest)
                )
            });
        }
    }
    let engine = engine_of(&primary_profile);
    let primary = match previous {
        Some(p)
            if p.channels.len() == regions.len()
                && p.correction.channels.len() == regions.len()
                && p.correction.mode == eff_mode =>
        {
            solve_from(
                p, floor_db, &freqs, &regions, &id, bank, eff_mode, engine, stop,
            )?
        }
        _ => realize_for(&freqs, &regions, &id, bank, eff_mode, engine, stop)?,
    };

    let fs = bank.sample_rate;
    let zero_corr = vec![0.0; freqs.len()];
    let mut speaker_plots = Vec::with_capacity(regions.len());
    let (mut before_sq_sum, mut after_sq_sum) = (0.0, 0.0);

    for (ci, reg) in regions.iter().enumerate() {
        if stop() {
            return None;
        }
        let err_before = reg.rms_error_db(&zero_corr);
        let err_after = primary
            .channels
            .get(ci)
            .map_or(err_before, |r| r.error_vs_target_db);
        before_sq_sum += err_before * err_before;
        after_sq_sum += err_after * err_after;
        let own_reg = unpaired.as_ref().and_then(|u| u.0.get(ci)).unwrap_or(reg);
        let sp = build_speaker_plot(
            &freqs,
            &display_channels[ci],
            reg,
            own_reg,
            &primary.correction,
            ci,
            fs,
            decisions.correct_up_to_hz,
            err_before,
            err_after,
        );
        speaker_plots.push(with_proven(
            sp,
            reg,
            &decisions.limits_for(&display_channels[ci].name),
        ));
    }

    let nch = regions.len().max(1) as f64;
    let spot_count = display_channels.first().map_or(0, |c| c.positions.len());
    let mut summary_sentence = verdict_sentence(
        decisions.target.curve(),
        &speaker_plots,
        &regions,
        decisions,
        pair_note.as_deref(),
    );
    if spot_count > 1 {
        summary_sentence.push_str(&format!(" Measured at {spot_count} spots."));
    }
    let mut solved = SolvedReview {
        decisions: decisions.clone(),
        spot_count,
        freqs,
        regions,
        ideal: id,
        unpaired,
        mode,
        generation: 0,
        primary_profile_id: primary_profile.id.clone(),
        primary,
        easyeffects: None,
        exported_gain_db: 0.0,
        exported_gain_restored_db: 0.0,
        speaker_plots,
        before_error_db: (before_sq_sum / nch).sqrt(),
        after_error_db: (after_sq_sum / nch).sqrt(),
        summary_sentence,
    };
    fill_exported_gains(&mut solved, &primary_profile, &profiles, stop)?;
    Some(solved)
}

/// Review's session number ([`session_miss`]) for `regions` with each speaker corrected
/// by `curves` (dB, preamp and trims left out; `None`: uncorrected), dB.
pub(crate) fn pair_miss_db(
    freqs: &[f64],
    channels: &[ChannelMeasurements],
    regions: &[ChannelRegion],
    curves: Option<&[Vec<f64>]>,
    upper_limit_hz: f64,
) -> f64 {
    let (mut sq, mut n) = (0.0, 0.0);
    for (ci, (reg, ch)) in regions.iter().zip(channels).enumerate() {
        let mut curve = seat_curve_db(freqs, ch, reg);
        if let Some(c) = curves {
            curve.iter_mut().zip(&c[ci]).for_each(|(x, d)| *x += d);
        }
        let m = miss_db(freqs, ch, reg, &curve, upper_limit_hz);
        if m.is_finite() {
            (sq, n) = (sq + m * m, n + 1.0);
        }
    }
    if n == 0.0 { f64::NAN } else { (sq / n).sqrt() }
}

/// The speaker of each matched pair that would end further from the curve on its own
/// (`alone`: the unmatched ideal), as "the right speaker" (several joined by "and").
pub(crate) fn weakest_of_pairs(
    freqs: &[f64],
    channels: &[ChannelMeasurements],
    regions: &[ChannelRegion],
    alone: &Ideal,
    decisions: &Decisions,
) -> String {
    let names: Vec<&str> = regions.iter().map(|r| r.name.as_str()).collect();
    let alone_miss = |k: usize| {
        let (ch, reg) = (&channels[k], &regions[k]);
        let mut curve = seat_curve_db(freqs, ch, reg);
        for (x, d) in curve.iter_mut().zip(&alone.curves_db[k]) {
            *x += d;
        }
        miss_db(freqs, ch, reg, &curve, decisions.correct_up_to_hz)
    };
    flatfield_dsp::target::symmetric_pairs(&names)
        .into_iter()
        .map(|(a, b)| {
            let k = if alone_miss(a) >= alone_miss(b) { a } else { b };
            format!("the {} speaker", names[k].to_lowercase())
        })
        .collect::<Vec<_>>()
        .join(" and ")
}

pub(crate) fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// Make the calling thread (and the threads it spawns) yield to the UI thread: the
/// optimizer uses every core for seconds, and the window must stay smooth meanwhile.
pub(crate) fn lower_thread_priority() {
    #[cfg(target_os = "linux")]
    // SAFETY: `setpriority` only changes the scheduling niceness of the calling
    // thread (who = 0 with PRIO_PROCESS is the calling thread on Linux); it touches
    // no memory. A failure just leaves the priority unchanged.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
    }
}

/// Id of the export profile Review shows (built into Linux, works with every app).
pub const PRIMARY_PROFILE_ID: &str = "pipewire";

/// The mode an output can actually do: a single shared EQ when it has no per-channel filters.
pub(crate) fn effective_mode(c: &Constraints, mode: ChannelMode) -> ChannelMode {
    if c.per_channel {
        mode
    } else {
        ChannelMode::Global
    }
}

/// Realize the solved ideal under each profile's own limits (SPEC §7.5 steps 2–4). Profiles
/// with identical limits share one realization, and the profile Review already shows
/// reuses it, as do the profiles with the same limits. Run off the UI thread.
#[must_use]
pub fn realize_profiles(solved: &SolvedReview, profiles: &[Profile]) -> BTreeMap<String, Realized> {
    realize_profiles_until(solved, profiles, &never).expect("a fit that never stops ends")
}

/// [`realize_profiles`] that gives up as soon as `stop` returns true (checked before each
/// profile and inside the solver's iteration loops); `None` when it gave up.
#[must_use]
pub(crate) fn realize_profiles_until(
    solved: &SolvedReview,
    profiles: &[Profile],
    stop: Stop<'_>,
) -> Option<BTreeMap<String, Realized>> {
    let mut cache: Vec<_> = profiles
        .iter()
        .filter_map(|p| {
            let m = effective_mode(&p.constraints, solved.mode);
            let r = if p.id == solved.primary_profile_id {
                Some(&solved.primary)
            } else if p.format == flatfield_export::FormatId::Easyeffects {
                solved
                    .easyeffects
                    .as_ref()
                    .filter(|r| r.correction.mode == m)
            } else {
                None
            }?;
            Some((p.constraints.clone(), m, engine_of(p), r.clone()))
        })
        .collect();
    let mut out = BTreeMap::new();
    for prof in profiles {
        if stop() {
            return None;
        }
        let mode = effective_mode(&prof.constraints, solved.mode);
        let engine = engine_of(prof);
        let found = if prof.id == solved.primary_profile_id {
            Some(solved.primary.clone())
        } else {
            cache
                .iter()
                .find(|(c, m, e, _)| c == &prof.constraints && *m == mode && *e == engine)
                .map(|(_, _, _, r)| r.clone())
        };
        let realized = match found {
            Some(r) => r,
            None => {
                let (regs, ideal) = if mode == ChannelMode::Global
                    && let Some(u) = &solved.unpaired
                {
                    (&u.0[..], &u.1)
                } else {
                    (&solved.regions[..], &solved.ideal)
                };
                let r = realize_for(
                    &solved.freqs,
                    regs,
                    ideal,
                    &prof.constraints,
                    mode,
                    engine,
                    stop,
                )?;
                cache.push((prof.constraints.clone(), mode, engine, r.clone()));
                r
            }
        };
        out.insert(prof.id.clone(), realized);
    }
    Some(out)
}

/// One EQ for every speaker, under each profile's own limits (keyed by profile id), for
/// players and apps that have a single EQ for everything: the correction Review shows for
/// "One correction for both speakers" (one filter set fitted jointly to every speaker's
/// measurements, from the same ideal; when `solved` already is that mode, its own possibly
/// realized correction), made into a single EQ by [`one_eq`]. `None` for one speaker.
/// Heavy (one realization per distinct set of limits): run it off the UI thread.
#[must_use]
pub fn realize_one_eq(
    solved: &SolvedReview,
    profiles: &[Profile],
) -> Option<BTreeMap<String, Correction>> {
    realize_one_eq_until(solved, profiles, &never).expect("a fit that never stops ends")
}

/// [`realize_one_eq`] that gives up as soon as `stop` returns true; the outer `None` when
/// it gave up.
#[must_use]
pub(crate) fn realize_one_eq_until(
    solved: &SolvedReview,
    profiles: &[Profile],
    stop: Stop<'_>,
) -> Option<Option<BTreeMap<String, Correction>>> {
    if stop() {
        return None;
    }
    if solved.regions.len() < 2 {
        return Some(None);
    }
    let joint = if solved.mode == ChannelMode::Global {
        solved.clone()
    } else {
        let bank = profiles
            .iter()
            .find(|p| p.id == solved.primary_profile_id)
            .map(|p| p.constraints.clone())
            .or_else(|| {
                flatfield_export::builtin_profiles()
                    .into_iter()
                    .find(|p| p.id == solved.primary_profile_id)
                    .map(|p| p.constraints)
            });
        let Some(bank) = bank else {
            return Some(None);
        };
        let (u_regs, u_ideal) = match &solved.unpaired {
            Some(u) => (u.0.clone(), u.1.clone()),
            None => (solved.regions.clone(), solved.ideal.clone()),
        };
        SolvedReview {
            mode: ChannelMode::Global,
            primary: realize_until(
                &solved.freqs,
                &u_regs,
                &u_ideal,
                &bank,
                ChannelMode::Global,
                stop,
            )?,
            easyeffects: None,
            regions: u_regs,
            ideal: u_ideal,
            ..solved.clone()
        }
    };
    Some(Some(
        realize_profiles_until(&joint, profiles, stop)?
            .into_iter()
            .map(|(id, r)| (id, one_eq(&r.correction)))
            .collect(),
    ))
}

/// `correction`'s shared EQ alone, the same on every channel: no per-channel level or
/// delay (a single EQ cannot carry them), and the preamp lowered by the largest level trim
/// it drops (trims are at most 0 dB), so it never rises above what the loudest-trimmed
/// channel played: never above 0 dB. Per-channel filters (none in a one-EQ solve) are
/// dropped.
#[must_use]
pub fn one_eq(correction: &Correction) -> Correction {
    let top = correction
        .channels
        .iter()
        .map(|c| c.gain_db)
        .fold(f64::NEG_INFINITY, f64::max);
    let mut c = correction.clone();
    c.mode = ChannelMode::Global;
    if top.is_finite() {
        c.preamp_db += top;
    }
    for ch in &mut c.channels {
        ch.gain_db = 0.0;
        ch.delay_ms = 0.0;
        ch.filters.clear();
    }
    c
}

/// The seat average Review draws ([`flatfield_dsp::target::seat_average`]), in the
/// frame of `reg.target_db`; NaN where any spot was too quiet.
pub(crate) fn seat_curve_db(
    freqs: &[f64],
    ch: &ChannelMeasurements,
    reg: &ChannelRegion,
) -> Vec<f64> {
    let (plain_anchor, _, avg) =
        flatfield_dsp::target::seat_average(freqs, &ch.positions, &reg.position_weights);
    let shift = plain_anchor - reg.anchor_db;
    avg.iter().map(|v| v - shift).collect()
}

/// Where Review starts drawing, Hz: nothing below the measurements' sweep was measured;
/// a point too quiet at any spot is drawn as such (hatched, no line). (`held`, not
/// `in_range`: what is under the playable low edge was measured and is drawn, shaded as
/// what the speaker cannot play.)
pub(crate) fn drawn_from_hz(freqs: &[f64], ch: &ChannelMeasurements, reg: &ChannelRegion) -> f64 {
    (0..freqs.len())
        .find(|&i| reg.held[i] || ch.positions.iter().any(|p| p[i].is_nan()))
        .map_or(NEARFIELD_F1_HZ, |i| freqs[i])
}

/// Review's header number for `curve` (a spot average, plus any correction): the
/// unweighted RMS distance from the target over the corrected range (the playable low
/// edge to `upper_limit_hz`, the points measured at every spot), on the solve's grid, dB.
pub(crate) fn miss_db(
    freqs: &[f64],
    ch: &ChannelMeasurements,
    reg: &ChannelRegion,
    curve: &[f64],
    upper_limit_hz: f64,
) -> f64 {
    let low = reg.playable_low_hz.max(drawn_from_hz(freqs, ch, reg));
    let up = upper_limit_hz.min(reg.hf_cutoff_hz);
    let d: Vec<f64> = (0..freqs.len())
        .filter(|&i| freqs[i] >= low && freqs[i] <= up && !curve[i].is_nan())
        .map(|i| curve[i] - reg.target_db[i])
        .collect();
    if d.is_empty() {
        return f64::NAN;
    }
    (d.iter().map(|v| v * v).sum::<f64>() / d.len() as f64).sqrt()
}

/// The one EQ a program that takes one EQ for both speakers is saved with: `raw` itself
/// when it is one EQ already ("One correction for both speakers"), else the joint one-EQ
/// fit `joint` the solver made for the program ([`realize_one_eq`]), else [`one_eq`] of
/// `raw`. Never a new fit, so it always exists and Save never refuses for it.
#[must_use]
pub fn one_eq_for_save(raw: &Correction, joint: Option<&Correction>) -> Correction {
    if flatfield_export::is_one_eq(raw) {
        return raw.clone();
    }
    joint.cloned().unwrap_or_else(|| one_eq(raw))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_speaker_plot(
    freqs: &[f64],
    ch: &ChannelMeasurements,
    reg: &ChannelRegion,
    own_reg: &ChannelRegion,
    corr: &Correction,
    ci: usize,
    fs: f64,
    upper_limit_hz: f64,
    error_before_db: f64,
    error_after_db: f64,
) -> SpeakerReviewPlot {
    let n = freqs.len();
    let requested_upper = upper_limit_hz;
    // The numbers and the range end where the speaker stops playing.
    let upper_limit_hz = requested_upper.min(reg.hf_cutoff_hz);
    // One shared seat average everywhere: mid-band normalized positions and weighted
    // power average (`flatfield_dsp::target::seat_average`).
    let (plain_anchor, norm_positions, avg_db) =
        flatfield_dsp::target::seat_average(freqs, &ch.positions, &reg.position_weights);
    let quiet_at = |i: usize| avg_db[i].is_nan();
    let target_shift = plain_anchor - reg.anchor_db;
    let display_target_db: Vec<f64> = reg.target_db.iter().map(|t| t + target_shift).collect();

    // Correction curve without preamp/trim offset so predicted aligns with target_db.
    let offset = corr.preamp_db + corr.channels[ci].gain_db;
    let corr_db: Vec<f64> = corr
        .response_db(ci, fs, freqs)
        .into_iter()
        .map(|v| v - offset)
        .collect();

    // Above upper_limit_hz, if broad_above_limit is active, the optimizer fit against
    // octave-smoothed data; for display, `avg_db + corr_db` is the true predicted
    // spatially averaged response.
    let pred_db: Vec<f64> = avg_db.iter().zip(&corr_db).map(|(m, c)| m + c).collect();

    let from = drawn_from_hz(freqs, ch, reg);
    let to_pts = |curve: &[f64]| -> Vec<PlotPoint> {
        freqs
            .iter()
            .zip(curve)
            .filter(|&(&f, _)| f >= from)
            .map(|(&f, &db)| PlotPoint::new(f.log10(), db))
            .collect()
    };
    let spot_curves: Vec<Vec<PlotPoint>> = norm_positions.iter().map(|p| to_pts(p)).collect();
    let (spread_min, spread_max) = if norm_positions.len() > 1 {
        let pick = |f: fn(f64, f64) -> f64| -> Vec<f64> {
            (0..n)
                .map(|i| {
                    if quiet_at(i) {
                        return f64::NAN;
                    }
                    norm_positions.iter().map(|p| p[i]).reduce(f).unwrap_or(0.0)
                })
                .collect()
        };
        (to_pts(&pick(f64::min)), to_pts(&pick(f64::max)))
    } else {
        (Vec::new(), Vec::new())
    };

    // The header's numbers and range come from the exact same scored grid points.
    let low = reg.playable_low_hz.max(from);
    let scored_idx: Vec<usize> = (0..n)
        .filter(|&i| freqs[i] >= low && freqs[i] <= upper_limit_hz && !quiet_at(i))
        .collect();
    let scored_range = scored_idx
        .first()
        .zip(scored_idx.last())
        .map(|(&a, &b)| (freqs[a], freqs[b]));
    let (olo, ohi) = (
        own_reg.playable_low_hz.max(from),
        requested_upper.min(own_reg.hf_cutoff_hz),
    );
    let mut oit = (0..n).filter(|&i| freqs[i] >= olo && freqs[i] <= ohi && !quiet_at(i));
    let own_scored_range = oit
        .next()
        .map(|a| (freqs[a], freqs[oit.next_back().unwrap_or(a)]));
    let rms = |curve: &[f64]| -> f64 {
        if scored_idx.is_empty() {
            return f64::NAN;
        }
        let sq: f64 = scored_idx
            .iter()
            .map(|&i| (curve[i] - display_target_db[i]).powi(2))
            .sum();
        (sq / scored_idx.len() as f64).sqrt()
    };

    let overall_measured = to_pts(&avg_db);
    SpeakerReviewPlot {
        name: ch.name.clone(),
        title: speaker_title(&ch.name),
        chart_id: format!("review:{}", ch.name),
        spot_curves,
        quiet: crate::chart::quiet_ranges(&overall_measured),
        overall_measured,
        target_curve: to_pts(&display_target_db),
        predicted_curve: to_pts(&pred_db),
        spread_min,
        spread_max,
        correction: to_pts(&corr_db),
        lf_cutoff_hz: reg.playable_low_hz,
        upper_limit_hz,
        high_edge_hz: reg.hf_cutoff_hz,
        error_before_db,
        error_after_db,
        miss_before_db: rms(&avg_db),
        miss_after_db: rms(&pred_db),
        scored_range,
        own_scored_range,
        loudness: String::new(),
        proven: Vec::new(),
    }
}

fn fill_exported_gains(
    s: &mut SolvedReview,
    pw_p: &Profile,
    profiles: &[Profile],
    stop: Stop<'_>,
) -> Option<()> {
    use crate::export_step::{high_pass_gate, measured_speaker, written_low_ends};
    let g = s.primary.correction.preamp_db;
    let (mut u, mut l) = (g, g);
    if !s.decisions.pushing {
        let ee_p = profiles
            .iter()
            .find(|p| p.format == flatfield_export::FormatId::Easyeffects);
        if let Some(p) = ee_p {
            let m = effective_mode(&p.constraints, s.mode);
            let (r, id) = match (m == ChannelMode::Global, s.unpaired.as_deref()) {
                (true, Some(un)) => (&un.0[..], &un.1),
                _ => (&s.regions[..], &s.ideal),
            };
            let (f, c, eng) = (&s.freqs, &p.constraints, Engine::EasyEffects);
            s.easyeffects = Some(realize_for(f, r, id, c, m, eng, stop)?);
        }
        if stop() {
            return None;
        }
        let spk = measured_speaker(&s.freqs, &s.regions);
        let d = &s.decisions;
        let hp = (!d.has_subwoofer).then(|| {
            s.regions
                .iter()
                .map(|r| high_pass_gate(&s.freqs, r, &d.limits_for(&r.name)))
                .collect()
        });
        let (pw_c, pw_p, ee_p) = (s.primary.correction.clone(), pw_p.clone(), ee_p.cloned());
        let ee_c = s.easyeffects.as_ref().map(|r| r.correction.clone());
        (u, l) = std::thread::spawn(move || {
            let g = |c: &Correction, p: &Profile| {
                let lp = written_low_ends(hp.as_ref(), c, spk.as_ref());
                flatfield_export::with_output_gain(c, p, &lp, spk.as_ref()).preamp_db
            };
            let u = g(&pw_c, &pw_p);
            (u, ee_p.zip(ee_c).map_or(u, |(p, c)| g(&c, &p)))
        })
        .join()
        .ok()?;
    }
    if stop() {
        return None;
    }
    (s.exported_gain_db, s.exported_gain_restored_db) = (u, l);
    let vol = gain_change_words(u, l);
    for sp in &mut s.speaker_plots {
        let (b, a) = (sp.miss_before_db, sp.miss_after_db);
        if sp.scored_range.is_some() && b.is_finite() && a.is_finite() {
            sp.loudness = loudness_line(b, a, &vol);
        }
    }
    Some(())
}

pub(crate) fn loudness_line(before: f64, after: f64, volume: &str) -> String {
    format!("Average distance from target: {before:.1} → {after:.1} dB · {volume}")
}

/// Volume change in the saved presets.
#[must_use]
pub fn gain_change_words(gain_db: f64, restored_gain_db: f64) -> String {
    let one = |g: f64| match g {
        g if g <= -0.05 => format!("{:.1} dB quieter", -g),
        g if g >= 0.05 => format!("{g:.1} dB louder"),
        _ => "same volume".into(),
    };
    let (a, b) = (one(gain_db), one(restored_gain_db));
    if (restored_gain_db - gain_db).abs() >= 0.05 {
        format!("EasyEffects {b} · PipeWire, Equalizer APO and CamillaDSP {a}")
    } else {
        a
    }
}

/// One plain verdict sentence: closeness, exact scored range, and what limits it.
pub(crate) fn verdict_sentence(
    curve: HouseCurve,
    plots: &[SpeakerReviewPlot],
    regions: &[ChannelRegion],
    d: &Decisions,
    pair_note: Option<&str>,
) -> String {
    use crate::chart::hz_edge as hz;
    let (mut scored, mut miss, mut per_r, mut per_e) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut first_e, mut same_e) = (None::<(String, String)>, true);
    let (mut lo, mut hi, mut e_lo, mut e_hi) =
        (0.0f64, f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY);
    let (mut lo_q, mut hi_off, mut hi_q) = (false, false, false);
    for (p, r) in plots.iter().zip(regions) {
        let nm = p.name.to_lowercase();
        let Some((a, b)) = p.scored_range.filter(|_| p.miss_after_db.is_finite()) else {
            miss.push(format!("{nm} speaker"));
            continue;
        };
        let (sa, sb) = (hz(a), hz(b));
        per_r.push(format!("{nm} {sa} to {sb}"));
        per_e.push(format!("{nm} {:.1} dB", p.miss_after_db));
        match &first_e {
            Some(e) => same_e &= e.0 == sa && e.1 == sb,
            None => first_e = Some((sa, sb)),
        }
        (lo, hi) = (lo.max(a), hi.min(b));
        (e_lo, e_hi) = (e_lo.min(p.miss_after_db), e_hi.max(p.miss_after_db));
        lo_q |= a > r.playable_low_hz * 1.05;
        hi_off |= d.correct_up_to_hz < r.hf_cutoff_hz * 0.99;
        hi_q |= b < r.hf_cutoff_hz * 0.95;
        scored.push(p);
    }
    let Some((fa, fb)) = first_e else {
        let tip = if d.correct_up_to_hz < FULL_RANGE_HZ - 1.0 {
            " inside the correction range. Raise \"Correct up to\" in Advanced settings, or measure again with a clearer signal."
        } else {
            ". Turn up the speakers slightly or move closer and measure again."
        };
        return format!(
            "Not enough was measured. No frequencies were heard clearly at every spot{tip}"
        );
    };
    let range = if same_e {
        format!("from {fa} to {fb}")
    } else {
        format!("({})", per_r.join(", "))
    };
    let diff = if scored.len() >= 2 && e_hi - e_lo >= 0.5 {
        format!(" Average by speaker: {}.", per_e.join(", "))
    } else {
        String::new()
    };
    let mut out = format!(
        "On average {:.1} dB from the {} target, {range}.{diff}",
        session_miss(plots).1,
        curve.name()
    );
    if !miss.is_empty() {
        let who = capitalized(&miss.join(" and "));
        out.push_str(&format!(
            " {who} did not have enough measured signal to score."
        ));
    }
    if let Some(note) = pair_note {
        return format!("{out} {note}");
    }
    if scored.len() >= 2 {
        let (mut low1, mut hi1) = (Vec::new(), Vec::new());
        for p in &scored {
            if let Some((a, b)) = p.own_scored_range {
                let nm = p.name.to_lowercase();
                if a < lo * 0.90 {
                    low1.push((nm.clone(), hz(a)));
                }
                if b > hi * 1.10 {
                    hi1.push((nm, hz(b)));
                }
            }
        }
        let (slo, shi) = (hz(lo), hz(hi));
        if let [(w, f)] = low1.as_slice() {
            out.push_str(&format!(
                " Only the {w} speaker was loud enough to measure below {slo} (down to {f})."
            ));
        }
        if let [(w, f)] = hi1.as_slice() {
            out.push_str(&format!(
                " Only the {w} speaker was loud enough to measure above {shi} (up to {f})."
            ));
        }
        if low1.len() == 1 || hi1.len() == 1 {
            return out;
        }
    }
    hi_q &= !hi_off;
    let cant = match (lo > 25.0 && !lo_q, hi < 19_000.0 && !hi_off && !hi_q) {
        (true, true) => " Outside that range they were too quiet to correct.",
        (true, false) => " Below that they were too quiet to correct.",
        (false, true) => " Above that they were too quiet to correct.",
        _ => "",
    };
    out.push_str(cant);
    if lo_q {
        out.push_str(" Below that it was too quiet to measure.");
    }
    if hi_off {
        out.push_str(" Higher frequencies are turned off in Advanced settings.");
    } else if hi_q {
        out.push_str(" Above that it was too quiet to measure.");
    }
    out
}

/// One plain line when close-mic bass extended the counted range or moved the score.
#[must_use]
pub fn close_mic_change_note(
    s: &SolvedReview,
    spots: &[Option<SpotMeasurement>],
    weights: &[f64],
    cal: Option<&Calibration>,
) -> Option<String> {
    let now = s.session_miss().1;
    let mut ear_spots = Vec::with_capacity(spots.len());
    for sp in spots {
        ear_spots.push(sp.as_ref().map(|m| m.clone().for_setup(true, &[], cal)));
    }
    let ear_ch = build_channel_measurements(&ear_spots, weights, cal);
    if !now.is_finite() || ear_ch.is_empty() {
        return None;
    }
    let mut d = s.decisions.clone();
    d.room_free_from_hz = room_free_from_hz(&ear_spots);
    let ear_regs = prepare(&s.freqs, &ear_ch, &d.to_target(), &d.rules_for(&ear_ch));
    let mut lows = Vec::with_capacity(ear_ch.len());
    for (c, r) in ear_ch.iter().zip(&ear_regs) {
        let m = r.playable_low_hz.max(drawn_from_hz(&s.freqs, c, r));
        let f = s.freqs.iter().zip(&r.quiet).find(|&(&f, &q)| f >= m && !q);
        lows.push(f.map_or(m, |(&f, _)| f));
    }
    if s.mode != ChannelMode::Global {
        let names: Vec<&str> = ear_regs.iter().map(|r| r.name.as_str()).collect();
        for (a, b) in flatfield_dsp::target::symmetric_pairs(&names) {
            let sh = lows[a].max(lows[b]);
            (lows[a], lows[b]) = (sh, sh);
        }
    }
    let (mut from_lo, mut to_lo, mut sq_sum, mut n_spk) = (0.0f64, f64::INFINITY, 0.0, 0usize);
    for (sp, &ear_lo) in s.speaker_plots.iter().zip(&lows) {
        let Some((lo, hi)) = sp.scored_range else {
            continue;
        };
        let ear = ear_lo.max(lo);
        if ear > lo * 1.05 {
            (from_lo, to_lo) = (from_lo.max(ear), to_lo.min(lo));
        }
        let (l0, l1, mut sq, mut cnt) = (ear.log10() - 1e-6, hi.log10() + 1e-6, 0.0, 0usize);
        for (p, t) in sp.predicted_curve.iter().zip(&sp.target_curve) {
            if p.x >= l0 && p.x <= l1 && p.y.is_finite() && t.y.is_finite() {
                (sq, cnt) = (sq + (p.y - t.y).powi(2), cnt + 1);
            }
        }
        if cnt > 0 {
            (sq_sum, n_spk) = (sq_sum + sq / cnt as f64, n_spk + 1);
        }
    }
    let e = to_lo
        .is_finite()
        .then(|| (n_spk > 0).then(|| (sq_sum / n_spk as f64).sqrt()))?;
    let (a, b) = (crate::chart::hz_edge(from_lo), crate::chart::hz_edge(to_lo));
    let tail = match e.filter(|e| (now - e).abs() >= 0.05) {
        Some(e) if now > e => format!(
            ", where the speakers were further from the target. That raised the average from {e:.1} to {now:.1} dB."
        ),
        Some(e) => format!(". That lowered the average from {e:.1} to {now:.1} dB."),
        None => ".".into(),
    };
    Some(format!(
        "The average now includes bass down to {b} instead of {a}{tail}"
    ))
}

/// `sp` with its proven-lift line over the speaker's played range (`loudness` set by `fill_exported_gains`).
pub(crate) fn with_proven(
    mut sp: SpeakerReviewPlot,
    reg: &ChannelRegion,
    limits: &Limits,
) -> SpeakerReviewPlot {
    let (lo, hi) = (reg.playable_low_hz, reg.hf_cutoff_hz);
    sp.proven = limits
        .bands
        .iter()
        .filter(|b| b.hz >= lo && b.hz <= hi)
        .map(|b| PlotPoint::new(b.hz.log10(), b.clean_db.max(0.0)))
        .collect();
    if sp.proven.iter().all(|p| p.y <= 0.0) {
        sp.proven.clear();
    }
    sp
}

/// Highest positive filter response gain (excluding preamp and level trim) across all channels, dB.
#[must_use]
pub fn max_filter_boost_db(corr: &Correction, fs: f64) -> f64 {
    let freqs = grid();
    let mut peak = f64::NEG_INFINITY;
    for ch in 0..corr.channels.len() {
        let offset = corr.preamp_db + corr.channels[ch].gain_db;
        for v in corr.response_db(ch, fs, &freqs) {
            peak = peak.max(v - offset);
        }
    }
    peak
}

/// A prediction of each speaker's boost limits from stored sweeps (a reopened session,
/// where no new sweep can be played): per band, the median over that speaker's sweeps
/// of [`push::predicted_clean_db`] from the distortion each measured at the boost it
/// played. A band predicted under [`push::CEILING_DB`] is marked as distorting there.
/// Not a measurement: a new Measure run proves or disproves it.
#[must_use]
pub fn predict_proven(captures: &[flatfield_session::SessionCapture]) -> Vec<ProvenSpeaker> {
    use flatfield_dsp::biquad::Cascade;
    use flatfield_dsp::timing::{self, TimingConfig};
    use flatfield_session::CaptureKind;
    let centres = push::centres();
    let ppm = crate::spots::session_drift_ppm(captures);
    let timing_cfg = TimingConfig::default();
    let mut per: BTreeMap<String, Vec<Vec<f64>>> = BTreeMap::new();
    for cap in captures {
        if cap.entry.kind != CaptureKind::ChannelSweep {
            continue;
        }
        let Some((_, sweep, reference, plan, x)) = crate::spots::capture_setup(cap) else {
            continue;
        };
        let Ok(a) = timing::analyze_with_drift(&x, &plan, &sweep, &reference, &timing_cfg, ppm)
        else {
            continue;
        };
        let thd = push::band_thd(&a.ir, &a.full, &sweep, &centres);
        let played: Vec<f64> = match &cap.entry.played_through {
            Some(p) => {
                let f: Vec<FilterSpec> = p.filters.iter().map(|&x| FilterSpec::from(x)).collect();
                let c = Cascade::from_specs(&f, sweep.params.fs);
                centres
                    .iter()
                    .map(|&hz| 20.0 * c.response(hz).norm().max(1e-12).log10() + p.gain_db)
                    .collect()
            }
            None => vec![0.0; centres.len()],
        };
        per.entry(cap.entry.target_label.clone())
            .or_default()
            .push(push::predicted_clean_db(&centres, &played, &thd));
    }
    per.into_iter()
        .map(|(label, runs)| {
            let mut l = Limits::new();
            for (b, band) in l.bands.iter_mut().enumerate() {
                let mut v: Vec<f64> = runs.iter().map(|r| r[b]).collect();
                v.sort_by(f64::total_cmp);
                let m = v[v.len() / 2];
                band.clean_db = m;
                if m < push::CEILING_DB {
                    band.bad_db = Some(m);
                    band.why = push::Why::Distorts;
                } else {
                    band.why = push::Why::Ceiling;
                }
            }
            ProvenSpeaker::from_limits(&label, &l)
        })
        .collect()
}

#[cfg(test)]
pub(crate) use tests::pool_test_read;
