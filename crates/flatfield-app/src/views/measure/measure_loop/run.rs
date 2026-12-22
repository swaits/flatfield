//! One spot's measuring loop: sweep, solve, and sweep again through the correction.

use super::*;

/// Measure one spot until it is steady. Runs on a worker thread; `view` is what the
/// screen draws, `events` the live sweep status. Save each finished sweep immediately,
/// including a partial last round. Only whole rounds enter the estimate.
///
/// # Errors
///
/// A measuring error, [`MeasureError::Stopped`] when Stop was pressed, or
/// [`MeasureError::SolveFailed`]. A sweep whose timing chirp a noise keeps hiding ends
/// the spot with the rounds already complete (an error only in round 1).
#[allow(clippy::too_many_lines)]
pub fn run_spot(
    backend: &dyn Backend,
    req: &LoopRequest,
    view: &Mutex<LoopView>,
    events: &Sender<SpotEvent>,
    ctx: &egui::Context,
) -> Result<SpotMeasurement, MeasureError> {
    let centres = push::centres();
    let base = &req.base;
    let level_dbfs = flatfield_audio::safety::playback_dbfs(base.level_dbfs, base.ceiling_dbfs);
    let valid = |c: &[Ceiling]| valid_ceilings(c, &req.channels, &centres);
    if !level_dbfs.is_finite() || !req.ceiling.as_deref().is_none_or(valid) {
        let msg = "Check the volume on the Level page again.";
        return Err(AudioError::NotDirect(msg.into()).into());
    }
    let sh = Shared { view, ctx };
    let cal = req.cal.as_ref();
    let stopped = || req.base.stop.is_stopped();
    let mut labels: Vec<String> = req.channels.iter().map(|c| c.label.clone()).collect();
    let both = req.channels.len() > 1;
    if both {
        labels.push(TOGETHER_LABEL.to_string());
    }
    // Each chart's reading, as Review reads it (room-free for a laptop).
    let readers: Vec<Box<Read>> = labels
        .iter()
        .map(|l| {
            let l = l.clone();
            Box::new(move |ir: &Ir| {
                if req.ungated_nearfield() {
                    MeasuredCurve::from_ir(ir, None)
                } else {
                    setup_curve(ir, &l, NEARFIELD_F1_HZ, req.room_free, &req.close_mic, None)
                }
            }) as Box<Read>
        })
        .collect();
    let read_cal = |li: usize, ir: &Ir| calibrated(&readers[li](ir), cal);
    let sweep_s = sweep_seconds(&req.base);
    let mut takes: Vec<Vec<Take>> = labels.iter().map(|_| Vec::new()).collect();
    let mut correction: Option<Correction> = None;
    let mut bands: Vec<f64> = Vec::new();
    // Each chart's target at this spot, as the last solve set it.
    let mut targets: Vec<(Vec<PlotPoint>, Option<Limits>)> =
        labels.iter().map(|_| (Vec::new(), None)).collect();
    let mut last: Option<SpotMeasurement> = None;
    let mut session_captures: Vec<SessionCapture> = Vec::new();
    let fs = f64::from(req.base.sample_rate);
    let thd_sweep = Sweep::new(req.base.preset.params(fs, 0.5));
    // Every sweep is checked against the first and last of its speaker and what Level
    // heard; Level read the room where the first spot (the one probed) is measured.
    let guard =
        crate::sweep_guard::Guard::new(req.reading.as_ref(), cal, level_dbfs, req.channels.len());
    let guard = Mutex::new(if req.ceiling.is_some() {
        guard.moved()
    } else {
        guard
    });
    // As played: the level, less the clip-safety scale a boosting correction takes.
    let at = |r: &MeasureRequest, f: Option<&SweepFilter>| {
        r.level_dbfs.min(r.ceiling_dbfs) + f.map_or(0.0, |f| 20.0 * clip_scale(r, f).log10())
    };
    let lock = || {
        guard
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    let guarded = |label: &str, m: MeasureResult, f: Option<&SweepFilter>, r: &MeasureRequest| {
        lock().check(label, &m, f, at(r, f)).map(|()| m)
    };
    // A sweep the microphone clipped is judged, so a volume jump stops before it is
    // taken again, but not kept: it reads too low.
    let unclipped = |label: &str, m: MeasureResult, f: Option<&SweepFilter>, r: &MeasureRequest| {
        if !m.clipping {
            return Ok(m);
        }
        lock().clone().check(label, &m, f, at(r, f))?;
        Err(MeasureError::Clipped)
    };
    // The safe ceiling: probed before the first spot's rounds, or the session's.
    let mut play_level = req.base.level_dbfs;
    let mut spot_base_level: Vec<Option<f64>> = vec![None; labels.len()];
    let probed = req.ceiling.is_none();
    let ceiling: Vec<Ceiling> = if let Some(c) = &req.ceiling {
        c.clone()
    } else {
        let (pre, pre_by) = safe_level::pre_ceiling(req.reading.as_ref(), &req.base);
        let mut out = Vec::new();
        for (i, ch) in req.channels.iter().enumerate() {
            let mut base_p = req.base.clone();
            base_p.level_dbfs = base_p.level_dbfs.min(play_level);
            let mut first = i == 0;
            let mut play = |r: &MeasureRequest, f: Option<&SweepFilter>| {
                let beeps = std::mem::take(&mut first);
                let mut r_try = r.clone();
                if f.is_none() {
                    r_try.level_dbfs = r_try.level_dbfs.min(play_level);
                }
                let m =
                    with_spoiled_retakes(req, &sh, &mut r_try, f.is_none(), |req_try, attempt| {
                        let lead = beeps && attempt == 0;
                        let delay = if lead { req.countdown_s } else { 0.0 };
                        if let Some(sf) = f {
                            let mut rp = req_try.clone();
                            rp.output_channel = ch.index;
                            rp.ref_channel = ch.index;
                            rp.sweep_filter = Some(sf.clone());
                            return play_one(backend, &rp, &[], &ch.label, 1, events);
                        }
                        let m = play_channel(backend, req_try, ch, f, delay, lead, 0.0, events)?;
                        unclipped(&ch.label, m, f, req_try)
                    })?;
                if f.is_none() {
                    play_level = play_level.min(m.effective_level_dbfs);
                }
                guarded(&ch.label, m, f, &r_try)
            };
            out.push(safe_level::probe(
                &ch.label, &base_p, &pre, &pre_by, &mut play,
            )?);
            if stopped() {
                return Err(MeasureError::Stopped);
            }
        }
        out
    };
    // How much harder than the plain sweep each band may be driven: the ceiling, and
    // where the probe saw the speaker strain, the last level it played clean.
    let ceiling_of = |label: &str| -> Vec<f64> {
        ceiling.iter().find(|c| c.label == label).map_or_else(
            || vec![0.0; push::centres().len()],
            |c| {
                c.db.iter()
                    .zip(&c.probe.bands)
                    .map(|(&db, p)| {
                        if p.bad_db.is_some() {
                            db.min(p.clean_db)
                        } else {
                            db
                        }
                    })
                    .collect()
            },
        )
    };
    // The lowest of every speaker's ceilings, for the sweep they all play.
    let together_ceiling: Vec<f64> = (0..push::centres().len())
        .map(|b| {
            req.channels
                .iter()
                .map(|c| ceiling_of(&c.label)[b])
                .fold(f64::INFINITY, f64::min)
        })
        .collect();
    let mut proven: Vec<(String, BandLimits)> = req
        .channels
        .iter()
        .map(|c| {
            let l = match ceiling.iter().find(|x| x.label == c.label) {
                Some(x) if probed => boosts_from_probe(&x.probe),
                _ => req.decisions.limits_for(&c.label),
            };
            (c.label.clone(), l)
        })
        .collect();
    let mut thd_plain: Vec<Vec<f64>> = vec![vec![f64::NAN; centres.len()]; req.channels.len()];
    // The solve whose correction the round being measured plays.
    let mut solved: Option<crate::review::SolvedReview> = None;
    let mut off: Vec<Vec<f64>> = labels.iter().map(|_| Vec::new()).collect();
    let mut pending = true;
    // Each speaker's model under its correction (from its first round through one),
    // and its measured distance from the curve, round by round.
    let mut models: Vec<Option<Model>> = req.channels.iter().map(|_| None).collect();
    let mut measured_off: Vec<Vec<f64>> = req.channels.iter().map(|_| Vec::new()).collect();
    // Per speaker: the gain the model wants each band to play next, and the bands the
    // solve aims at (kept from the last round that measured the speaker).
    let mut wants: Vec<Option<(Vec<f64>, Vec<bool>)>> = req.channels.iter().map(|_| None).collect();
    let level_bands: Vec<bool> = centres
        .iter()
        .map(|c| (100.0..=10_000.0).contains(c))
        .collect();
    let band_index = BandLimits::new();
    sh.update(|v| {
        *v = LoopView {
            charts: labels
                .iter()
                .map(|l| Chart {
                    label: l.clone(),
                    ..Chart::default()
                })
                .collect(),
            work: Work::Sweeping,
            ceiling: ceiling.clone(),
            proven: proven.clone(),
            ..LoopView::default()
        };
    });
    let mut round = 0;
    loop {
        round += 1;
        if stopped() {
            return Err(MeasureError::Stopped);
        }
        sh.update(|v| v.work = Work::Sweeping);
        let filters = correction.as_ref().map(|c| sweep_filters(c, &req.channels));
        let together = correction.as_ref().map(together_filter);
        // Per speaker this round: the boost played per band and how much harder than
        // the plain sweep each band was driven (from round 2), and the distortion
        // measured per band.
        let mut tests: Vec<RoundTest> = Vec::new();

        // Every sweep of the round: each speaker, then all together.
        let mut pending_takes: Vec<Pending> = Vec::new();
        let mut new: Vec<Take> = Vec::new();
        let n_targets = labels.len();
        let mut swept = || -> Result<(), MeasureError> {
            for (i, ch) in req.channels.iter().enumerate() {
                let f = filters.as_ref().map(|f| &f[i]);
                let extra = (n_targets - i - 1) as f64 * sweep_s;
                let mut base = req.base.clone();
                base.level_dbfs = base.level_dbfs.min(play_level);
                let mut played_base = match f {
                    Some(f) => {
                        let mut b = base.clone();
                        b.level_dbfs = base.level_dbfs.min(base.ceiling_dbfs)
                            + safe_level::lift_db(&base, f, &ceiling_of(&ch.label));
                        b
                    }
                    None => base.clone(),
                };
                let before_play = played_base.level_dbfs.min(played_base.ceiling_dbfs);
                let m =
                    with_spoiled_retakes(req, &sh, &mut played_base, true, |req_try, attempt| {
                        let first = !probed && round == 1 && i == 0 && attempt == 0;
                        let delay = if first { req.countdown_s } else { 0.0 };
                        let m = play_channel(backend, req_try, ch, f, delay, first, extra, events)?;
                        unclipped(&ch.label, m, f, req_try)
                    })?;
                let m = guarded(&ch.label, m, f, &played_base)?;
                if m.effective_level_dbfs - before_play < -1e-6 {
                    play_level = play_level.min(m.effective_level_dbfs);
                    if f.is_none() {
                        base.level_dbfs = play_level;
                    }
                }
                let base_lvl = *spot_base_level[i].get_or_insert(m.effective_level_dbfs);
                let through = f.map(|f| played(&base, f));
                if let Some((rec, _)) = &req.record {
                    rec(&ch.label, &[ch.index], round, &m, through.clone());
                }
                pending_takes.push((ch.label.clone(), vec![ch.index], m.clone(), through));
                // The boost is tried in full however loud the sweep played; when the
                // ceiling holds the sweep under the louder test level, each band is
                // driven that much less hard.
                let under = f.map_or(0.0, |f| {
                    played_base.level_dbfs - base.level_dbfs.min(base.ceiling_dbfs) + f.gain_db
                });
                tests.push((
                    f.map(|f| {
                        let boost = played_db(&played_base, f, &centres);
                        let drive = boost.iter().map(|d| d + under.min(0.0)).collect();
                        (boost, drive)
                    }),
                    push::band_thd(&m.ir, &m.full, &thd_sweep, &centres),
                ));
                let lift = m.effective_level_dbfs - base_lvl;
                new.push(take_of(&base, &m, f, lift));
                if stopped() {
                    return Err(MeasureError::Stopped);
                }
            }
            if both {
                let mut base_r = req.base.clone();
                base_r.level_dbfs = base_r.level_dbfs.min(play_level);
                let mut base = match &together {
                    Some(f) => {
                        let mut b = base_r.clone();
                        b.level_dbfs = base_r.level_dbfs.min(base_r.ceiling_dbfs)
                            + safe_level::lift_db(&base_r, f, &together_ceiling);
                        b
                    }
                    None => base_r.clone(),
                };
                let before_play = base.level_dbfs.min(base.ceiling_dbfs);
                let m = with_spoiled_retakes(req, &sh, &mut base, true, |req_try, _| {
                    let m = play_together(backend, req, req_try, together.as_ref(), round, events)?;
                    unclipped(TOGETHER_LABEL, m, together.as_ref(), req_try)
                })?;
                let m = guarded(TOGETHER_LABEL, m, together.as_ref(), &base)?;
                if m.effective_level_dbfs - before_play < -1e-6 {
                    play_level = play_level.min(m.effective_level_dbfs);
                    if together.is_none() {
                        base_r.level_dbfs = play_level;
                    }
                }
                let base_lvl =
                    *spot_base_level[labels.len() - 1].get_or_insert(m.effective_level_dbfs);
                let outputs: Vec<_> = req.channels.iter().map(|c| c.index).collect();
                let through = together.as_ref().map(|f| played(&base_r, f));
                if let Some((rec, _)) = &req.record {
                    rec(TOGETHER_LABEL, &outputs, round, &m, through.clone());
                }
                pending_takes.push((TOGETHER_LABEL.to_string(), outputs, m.clone(), through));
                let lift = m.effective_level_dbfs - base_lvl;
                new.push(take_of(&base_r, &m, together.as_ref(), lift));
            }
            Ok(())
        };
        match swept() {
            Ok(()) => {}
            // A noise kept hiding a timing chirp: the rounds already complete stand.
            Err(e) if is_timing(&e) => {
                let Some(mut m) = last.take() else {
                    return Err(e);
                };
                rebuild_like_reopen(req, &session_captures, &mut m, None);
                let done = round - 1;
                let s = solve_spot(req, &sh, &proven, &m, false, None, REPEAT_FLOOR_DB)?;
                for (li, ch) in req.channels.iter().enumerate() {
                    if let (Some((_, after)), Some(shown)) =
                        (review_miss(&s, &ch.label), off[li].last_mut())
                    {
                        *shown = after;
                    }
                }
                let prior = req.spots[..req.spot].iter().filter(|m| m.is_some()).count();
                let shown = Arc::new(s);
                sh.update(|v| {
                    set_targets(&mut v.charts, &shown, prior, cal);
                    for chart in &mut v.charts {
                        if let Some(li) = labels.iter().position(|l| *l == chart.label) {
                            chart.errors.clone_from(&off[li]);
                        }
                    }
                    v.solve = Some(Arc::clone(&shown));
                    v.work = Work::Idle;
                    v.notes.push(format!(
                        "Stopped after {done} round{}: a noise kept covering the timing chirp \
                         of round {round}, so the spot is measured from the rounds before it.",
                        if done == 1 { "" } else { "s" }
                    ));
                });
                return Ok(m);
            }
            Err(e) => return Err(e),
        }
        for (slot, t) in new.into_iter().enumerate() {
            takes[slot].push(t);
        }
        for (label, out, m, p) in &pending_takes {
            session_captures.push(session_capture_of(
                req.spot + 1,
                label,
                out,
                round,
                &req.base,
                m,
                p.clone(),
            ));
        }
        if stopped() {
            return Err(MeasureError::Stopped);
        }
        // 3.1: every take in the live loop uses the same shared session median clock
        // (matching reopen's `SpotMeasurement::from_captures`).
        let round_cap_base = session_captures.len().saturating_sub(takes.len());
        for (slot, s) in takes.iter_mut().enumerate() {
            if let Some(t) = s.last_mut() {
                t.capture_idx = round_cap_base + slot;
            }
        }
        let shared_ppm = timing::median_drift(takes.iter().flatten().map(|t| t.drift_ppm));
        retime_takes(&mut takes, &session_captures, shared_ppm);

        // Combine every round, judge each round, check the bands.
        sh.update(|v| v.work = Work::Combining { rounds: round });
        let cfg = CombineConfig {
            want: 1,
            ..CombineConfig::default()
        };
        let mut curves = Vec::new();
        let mut dots = Vec::new();
        // Each speaker's kept rounds' raw readings, for the repeatability floor.
        let mut repeat_spots: Vec<Vec<Vec<f64>>> = Vec::new();
        let mut repeat_freqs: Vec<f64> = Vec::new();
        // Per speaker, how well its rounds repeat in each band (NaN before two rounds).
        let mut band_repeat: Vec<Vec<f64>> = vec![Vec::new(); req.channels.len()];
        let mut band_rounds: Vec<Vec<Vec<f64>>> = Vec::new();
        let mut charts = Vec::new();
        let mut spoiled_notes = Vec::new();
        let mut notes = Vec::new();
        let mut last_kept = Vec::new();
        for (li, label) in labels.iter().enumerate() {
            if stopped() {
                return Err(MeasureError::Stopped);
            }
            let t = &takes[li];
            if t.is_empty() {
                continue;
            }
            let irs: Vec<Ir> = t.iter().map(|k| k.raw.clone()).collect();
            let levels: Vec<f64> = t.iter().map(|k| k.level_db).collect();
            let comb = combine_played(&irs, &levels, &cfg);
            if let Some((_, rv)) = &req.record {
                rv(label, &comb.takes);
            }
            last_kept.push(
                comb.takes
                    .last()
                    .is_some_and(|k| k.verdict == Verdict::Kept),
            );
            for (r, k) in comb.takes.iter().enumerate() {
                if matches!(k.verdict, Verdict::Spoiled { .. }) {
                    spoiled_notes.push((speaker_name(label), r + 1));
                }
            }
            dots.push(TargetDots {
                label: label.clone(),
                dots: comb
                    .takes
                    .iter()
                    .map(|k| match k.verdict {
                        Verdict::Kept => Dot::Kept,
                        Verdict::Spoiled { .. } => Dot::Retaken,
                    })
                    .collect(),
            });
            let read = &*readers[li];
            let per_round: Vec<MeasuredCurve> = t.iter().map(|k| k.raw_curve(read, None)).collect();
            // Each round's sample of the speaker, band by band. Dividing a correction
            // out assumes its gain was delivered in full; where the model has learned a
            // band delivers less, the sample is what the model reads from that round.
            let model = models.get(li).and_then(Option::as_ref);
            band_rounds.push(
                per_round
                    .iter()
                    .zip(&comb.takes)
                    .zip(t)
                    .filter(|((_, k), _)| k.verdict == Verdict::Kept)
                    .map(|((c, _), take)| {
                        let mut lv = stopping::band_levels(&c.freqs_hz, &c.uncalibrated_db, &bands);
                        if let (Some(m), Some((_, f))) = (model, &take.through) {
                            let g = band_gain(&f.filters, fs, &c.freqs_hz, &bands);
                            for (i, v) in lv.iter_mut().enumerate() {
                                *v += (1.0 - m.e[band_index.band_of(bands[i])]) * g[i];
                            }
                        }
                        lv
                    })
                    .collect(),
            );
            if li < req.channels.len() {
                if repeat_freqs.is_empty()
                    && let Some(c) = per_round.first()
                {
                    repeat_freqs.clone_from(&c.freqs_hz);
                }
                let kept: Vec<Vec<f64>> = per_round
                    .iter()
                    .zip(&comb.takes)
                    .filter(|(_, k)| k.verdict == Verdict::Kept)
                    .map(|(c, _)| c.uncalibrated_db.clone())
                    .collect();
                band_repeat[li] = band_repeat_of(&repeat_freqs, &kept, &centres);
                repeat_spots.push(kept);
            }
            let steady = read_cal(li, &comb.ir);
            let mut chart = Chart {
                label: label.clone(),
                // With one round the latest sweep is the estimate: drawn once, not twice.
                latest: (irs.len() > 1)
                    .then(|| t.last().map(|k| k.raw_curve(read, cal)))
                    .flatten(),
                steady: Some(steady.clone()),
                target: targets[li].0.clone(),
                limits: targets[li].1,
                ..Chart::default()
            };
            // The latest round a noise did not spoil, through the correction it played.
            let latest_good = t
                .iter()
                .zip(&comb.takes)
                .rev()
                .find(|(k, r)| r.verdict == Verdict::Kept && k.through.is_some())
                .and_then(|(k, _)| Some((&k.through.as_ref()?.1, k.through_curve(read, cal)?)));
            // A together sweep whose correction has no part shared by every speaker
            // played uncorrected: its "predicted" and "measured with correction" lines
            // would lie on the estimate and hide it.
            let corrected = |f: &SweepFilter| label != TOGETHER_LABEL || !f.filters.is_empty();
            if let Some((f, meas)) = latest_good {
                // Shapes, not levels: the correction's overall level (preamp and trim)
                // is left out of both lines, as Review's plot does, so they compare
                // with the target.
                let pred = through_filters(&read_cal(li, &comb.ir), f, fs);
                let mb = stopping::band_levels(&meas.freqs_hz, &meas.uncalibrated_db, &bands);
                let pb = stopping::band_levels(&pred.freqs_hz, &pred.uncalibrated_db, &bands);
                if let Some((hz, d)) = bands
                    .iter()
                    .zip(mb.iter().zip(&pb))
                    .map(|(&hz, (m, p))| (hz, m - p))
                    .filter(|(_, d)| d.abs() > MISMATCH_DB)
                    .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                {
                    notes.push(mismatch_note(&speaker_name(label), hz, d));
                }
                if corrected(f) {
                    chart.predicted = Some(pred);
                    chart.through = Some(meas);
                }
            }
            curves.push(SpeakerCurve {
                label: label.clone(),
                curve: steady,
                ir: Some(Arc::new(comb.ir)),
            });
            charts.push(chart);
        }
        let mut measurement = SpotMeasurement {
            curves,
            targets: dots.clone(),
        };
        // What this round shows about each speaker's boost limits, and how far off the
        // curve it measured through the correction it played.
        let mut now_pending: Option<bool> = None;
        let mut model_open = false;
        // Speakers whose bands the model judged this round.
        let mut judged = vec![false; req.channels.len()];
        for (li, ch) in req.channels.iter().enumerate() {
            let (Some((played_b, thd)), Some(t)) = (tests.get(li), takes.get(li)) else {
                continue;
            };
            if !last_kept.get(li).copied().unwrap_or(false) {
                continue;
            }
            if round == 1 {
                thd_plain[li].clone_from(thd);
                continue;
            }
            let (Some(sv), Some(first), Some((f, meas)), Some((played_b, drive_b))) = (
                &solved,
                t.first(),
                t.last().and_then(|k| {
                    Some((&k.through.as_ref()?.1, k.through_curve(&*readers[li], cal)?))
                }),
                played_b,
            ) else {
                continue;
            };
            let plain = first.raw_curve(&*readers[li], cal);
            let short = short_db(&plain, &meas, &f.filters, fs, &centres);
            let before = proven[li].1.clone();
            proven[li]
                .1
                .learn_at(played_b, drive_b, &short, thd, &thd_plain[li]);
            notes.extend(limit_notes(
                &speaker_name(&ch.label),
                &before,
                &proven[li].1,
            ));
            // Predicted against measured: the model takes the difference in.
            let model = models[li].get_or_insert_with(|| Model::new(&band_read(&plain, &centres)));
            let gain = band_gain(&f.filters, fs, &meas.freqs_hz, &centres);
            // The correction's shape on the solve's grid, for the solve's level.
            let cascade = Cascade::from_specs(&f.filters, fs);
            let played_shape: Vec<f64> = sv
                .freqs
                .iter()
                .map(|&hz| {
                    20.0 * cascade
                        .response(hz.min(0.45 * fs))
                        .norm()
                        .max(1e-12)
                        .log10()
                })
                .collect();
            model.observe(&gain, &band_read(&meas, &centres), &level_bands);
            if let Some((rms, shortfall)) =
                off_curve(sv, &ch.label, &meas, Some(&played_shape), cal)
            {
                measured_off[li].push(rms);
                let chased = chased_bands(sv, &ch.label, &centres);
                let err: Vec<f64> = shortfall
                    .iter()
                    .zip(&chased)
                    .map(|(s, c)| if *c { -s } else { f64::NAN })
                    .collect();
                let cap: Vec<f64> = (0..centres.len()).map(|b| before.try_db(b)).collect();
                // What even the ideal per-band solve would leave: the estimate it was
                // given, plus the ideal's own correction curve for this speaker (on
                // the same grid). A band that measured just that leftover is where the
                // target's own rules put it, and is not judged.
                let ideal_db = sv
                    .regions
                    .iter()
                    .position(|r| r.name == ch.label)
                    .and_then(|ci| sv.ideal.curves_db.get(ci));
                let predicted: Vec<f64> = match (ideal_db, last.as_ref()) {
                    (Some(ideal_db), Some(l)) => l
                        .curves
                        .iter()
                        .find(|c| c.label == ch.label)
                        .and_then(|c| {
                            if ideal_db.len() != c.curve.uncalibrated_db.len() {
                                return None;
                            }
                            let mut p = c.curve.for_solver(cal);
                            p.add_db(ideal_db);
                            off_curve(sv, &ch.label, &p, Some(ideal_db), cal)
                        })
                        .map_or_else(
                            || vec![f64::NAN; centres.len()],
                            |(_, short)| short.iter().map(|s| -s).collect(),
                        ),
                    _ => vec![f64::NAN; centres.len()],
                };
                model_open |=
                    !model.judge(&err, &predicted, played_b, &cap, &chased, &band_repeat[li]);
                judged[li] = true;
                // A band that does not follow, or has stopped coming closer, has no
                // boost worth another round, whatever its limit still allows.
                let push: Vec<f64> = shortfall
                    .iter()
                    .zip(&model.state)
                    .map(|(&d, s)| {
                        if matches!(s, State::Unfollowable | State::Stalled) {
                            0.0
                        } else {
                            d
                        }
                    })
                    .collect();
                let p = proven[li].1.pending(&push);
                now_pending = Some(now_pending.unwrap_or(false) || p);
                let mut want = vec![0.0; centres.len()];
                model.plan(&err, &mut want);
                // A band at its limit, or one the target's own rules leave where it
                // is, is the solve's own doing: the estimate stays as measured there.
                // (A band that does not follow keeps the gain the plan holds it at.)
                for (w, s) in want.iter_mut().zip(&model.state) {
                    if matches!(s, State::AtLimit | State::Out) {
                        *w = f64::NAN;
                    }
                }
                wants[li] = Some((want, chased));
            }
        }
        // The solve is given each speaker's estimate reshaped so that its correction
        // is the gain the model wants next.
        let mut plain_curves = measurement.curves.clone();
        if let Some(sv) = &solved {
            reshape(
                sv,
                &req.channels,
                &wants,
                &plain_curves,
                &mut measurement.curves,
                &mut charts,
                cal,
            );
        }
        // A solve that refused a band the gain the model wanted (under both that and
        // what the band plays now: [`refused`]) is solved once more with the band kept
        // at the gain it plays.
        let honour = |s: &crate::review::SolvedReview,
                      wants: &mut [Option<(Vec<f64>, Vec<bool>)>],
                      curves: &[SpeakerCurve]|
         -> bool {
            let sweep = sweep_filters(&s.primary.correction, &req.channels);
            let mut any = false;
            for (li, ch) in req.channels.iter().enumerate() {
                let (Some((want, _)), Some(Some(model)), Some(f), Some(curve)) = (
                    wants[li].as_mut(),
                    models.get(li),
                    sweep.get(li),
                    curves.iter().find(|c| c.label == ch.label),
                ) else {
                    continue;
                };
                let no = refused(
                    &f.filters,
                    fs,
                    &curve.curve.freqs_hz,
                    &level_bands,
                    want,
                    &model.c,
                    model.tolerance_db(),
                );
                for (w, (n, c)) in want.iter_mut().zip(no.iter().zip(&model.c)) {
                    // (A band already asked for the gain it plays: solving
                    // again would change nothing.)
                    if *n && *w != *c {
                        *w = *c;
                        any = true;
                    }
                }
            }
            any
        };
        let fallback: Vec<(String, f64)> = req
            .channels
            .iter()
            .zip(&models)
            .filter_map(|(ch, m)| Some((ch, m.as_ref()?)))
            .flat_map(|(ch, m)| {
                centres
                    .iter()
                    .zip(&m.fallback)
                    .filter(|(_, f)| **f)
                    .map(|(&hz, _)| (ch.label.clone(), hz))
                    .collect::<Vec<_>>()
            })
            .collect();
        let repeat_db = models
            .iter()
            .flatten()
            .map(|m| m.repeat_db)
            .filter(|r| r.is_finite())
            .fold(None, |a: Option<f64>, r| Some(a.map_or(r, |a| a.max(r))));
        // The repeatability floor this round's solve starts from the last
        // correction with, and under which a blocked band counts as on the curve.
        let floor = repeat_floor(&repeat_freqs, &repeat_spots);
        if let Some(p) = now_pending {
            pending = p;
        }
        for chart in &mut charts {
            if let Some(li) = labels.iter().position(|l| *l == chart.label) {
                chart.errors.clone_from(&off[li]);
                if let Some(m) = measured_off.get(li) {
                    chart.measured.clone_from(m);
                }
            }
        }
        // Steadiness: every speaker's bands (empty before the first solve).
        let errors: Vec<Vec<f64>> = band_rounds
            .iter()
            .map(|r| stopping::band_errors(r))
            .collect();
        let steady: Vec<bool> = (0..bands.len())
            .map(|b| {
                errors
                    .iter()
                    .all(|e| e.get(b).is_some_and(|x| *x <= STEADY_DB))
            })
            .collect();
        let kept_rounds = band_rounds.iter().map(Vec::len).min().unwrap_or(0);
        let all: Vec<f64> = errors.iter().flatten().copied().collect();
        let decision = if bands.is_empty() {
            if round >= stopping::MAX_ROUNDS {
                Next::GaveUp
            } else {
                Next::Continue
            }
        } else {
            match stopping::next(kept_rounds, &all) {
                Next::Continue if round >= stopping::MAX_ROUNDS => Next::GaveUp,
                n => n,
            }
        };
        // Another round while a band is still being pushed, or is off the curve and
        // neither done nor blocked. The round in which every chased band of every
        // speaker is done or blocked is the last: steadiness alone does not add a
        // confirmation round after it (a band at its last try limit with a bigger
        // try now open is still pending, so pushes still run).
        let model_done = round >= 2 && judged.iter().all(|j| *j) && !model_open;
        let push_more = (pending || model_open) && round < push::MAX_ROUNDS;
        let more = (decision == Next::Continue && !model_done) || push_more;
        for (name, r) in spoiled_notes {
            notes.insert(
                0,
                format!(
                    "{name}, round {r}: a noise spoiled the sweep, so it is left out{}.",
                    if more {
                        " and another round is measured"
                    } else {
                        ""
                    }
                ),
            );
        }
        if !more {
            let unsteady: Vec<f64> = bands
                .iter()
                .zip(&steady)
                .filter(|(_, s)| !**s)
                .map(|(&b, _)| b)
                .collect();
            notes.push(match decision {
                Next::GaveUp if !unsteady.is_empty() => gave_up_note(round, &unsteady),
                Next::Continue => format!(
                    "Done after {round} rounds: every band is on the curve or can come no closer."
                ),
                _ => format!(
                    "Steady after {round} rounds: every band agrees to within {STEADY_DB} dB."
                ),
            });
            notes.push(if pending {
                format!(
                    "Stopped at the {} round limit: some bands might still come closer to the curve.",
                    push::MAX_ROUNDS
                )
            } else {
                format!(
                    "As close to the curve as these speakers go: no band can come more than {} dB closer.",
                    push::CLOSER_DB
                )
            });
        }
        let pushing = pushing_bands(&proven, pending);
        sh.update(|v| {
            v.rounds = round;
            v.proven.clone_from(&proven);
            v.pushing = pushing;
            v.charts.clone_from(&charts);
            v.bands.clone_from(&bands);
            v.steady = steady;
            v.dots = dots;
            v.notes = notes;
            v.fallback = fallback;
            v.repeat_db = repeat_db;
            v.floor_db = Some(floor);
            // Only bands off the curve by more than the repeatability floor: a
            // blocked band within the floor is as good as on the curve.
            v.blocked = req
                .channels
                .iter()
                .zip(&models)
                .filter_map(|(ch, m)| Some((ch, m.as_ref()?)))
                .flat_map(|(ch, m)| {
                    centres
                        .iter()
                        .enumerate()
                        .zip(&m.state)
                        .filter(|((b, _), s)| {
                            s.blocked()
                                && m.err
                                    .get(*b)
                                    .is_some_and(|e| e.is_finite() && e.abs() > floor)
                        })
                        .map(|((_, &hz), s)| (ch.label.clone(), hz, *s))
                        .collect::<Vec<_>>()
                })
                .collect();
            v.models = req
                .channels
                .iter()
                .zip(&models)
                .filter_map(|(ch, m)| Some((ch.label.clone(), m.clone()?)))
                .collect();
        });
        // Each speaker's error is Review's, from Review's solve.
        let review_errors = |s: &crate::review::SolvedReview, off: &mut [Vec<f64>]| {
            for (li, ch) in req.channels.iter().enumerate() {
                if let Some((before, after)) = review_miss(s, &ch.label) {
                    if off[li].is_empty() {
                        off[li].push(before);
                    }
                    off[li].push(after);
                }
            }
        };
        if !more {
            // Re-analyse through the exact 24-bit capture path that reopen uses so live
            // and reopened curves (and the solves from them) are bit-identical.
            rebuild_like_reopen(
                req,
                &session_captures,
                &mut measurement,
                Some((&mut plain_curves, &mut charts)),
            );
            // The spot as Review will show it: its error with the correction it solves
            // from these measurements.
            // Solved exactly as Review solves it, from nothing: a start from the last
            // round's correction would keep that one within the floor, and Review
            // (which never has it) would show and export another.
            let mut s = solve_spot(
                req,
                &sh,
                &proven,
                &measurement,
                false,
                None,
                REPEAT_FLOOR_DB,
            )?;
            if let Some(sv) = &solved
                && honour(&s, &mut wants, &measurement.curves)
            {
                reshape(
                    sv,
                    &req.channels,
                    &wants,
                    &plain_curves,
                    &mut measurement.curves,
                    &mut charts,
                    cal,
                );
                s = solve_spot(
                    req,
                    &sh,
                    &proven,
                    &measurement,
                    false,
                    None,
                    REPEAT_FLOOR_DB,
                )?;
            }
            review_errors(&s, &mut off);
            let prior = req.spots[..req.spot].iter().filter(|m| m.is_some()).count();
            set_targets(&mut charts, &s, prior, cal);
            for chart in &mut charts {
                if let Some(li) = labels.iter().position(|l| *l == chart.label) {
                    chart.errors.clone_from(&off[li]);
                }
            }
            let shown = Arc::new(s);
            sh.update(|v| {
                v.charts.clone_from(&charts);
                v.solve = Some(Arc::clone(&shown));
            });
            sh.update(|v| v.work = Work::Idle);
            return Ok(measurement);
        }
        if stopped() {
            return Err(MeasureError::Stopped);
        }

        // Solve again with everything measured so far.
        let estimates: Vec<Option<Arc<Ir>>> =
            measurement.curves.iter().map(|c| c.ir.clone()).collect();
        // From the second solve it starts from the last round's correction, kept
        // unless beaten by more than the floor.
        let previous = solved.as_ref().map(|s| s.primary.clone());
        let mut s = solve_spot(
            req,
            &sh,
            &proven,
            &measurement,
            true,
            previous.clone(),
            floor,
        )?;
        if let Some(sv) = &solved
            && honour(&s, &mut wants, &measurement.curves)
        {
            reshape(
                sv,
                &req.channels,
                &wants,
                &plain_curves,
                &mut measurement.curves,
                &mut charts,
                cal,
            );
            s = solve_spot(req, &sh, &proven, &measurement, true, previous, floor)?;
        }
        last = Some(measurement);
        if round == 1 {
            // The plain sweep's distance from the curve, now that a solve says where the
            // curve sits; and whether any band can come closer.
            let mut any = false;
            for (li, ch) in req.channels.iter().enumerate() {
                let est = charts
                    .iter()
                    .find(|c| c.label == ch.label)
                    .and_then(|c| c.steady.as_ref());
                if let Some((_, shortfall)) =
                    est.and_then(|e| off_curve(&s, &ch.label, e, None, cal))
                {
                    any |= proven[li].1.pending(&shortfall);
                }
            }
            pending = any;
        }
        review_errors(&s, &mut off);
        for chart in &mut charts {
            if let Some(li) = labels.iter().position(|l| *l == chart.label) {
                chart.errors.clone_from(&off[li]);
            }
        }
        let corr = s.primary.correction.clone();
        bands = bands_in_range(&s, req.base.preset);
        let filters =
            corr.shared.len() + corr.channels.iter().map(|c| c.filters.len()).sum::<usize>();
        // The charts show the next round's correction: the target from this solve and
        // each estimate played through the correction the next round plays. The last
        // capture through the old correction no longer pairs with that line, so it goes
        // until the next round brings one through the new correction.
        let prior = req.spots[..req.spot].iter().filter(|m| m.is_some()).count();
        set_targets(&mut charts, &s, prior, cal);
        for (slot, chart) in targets.iter_mut().zip(&charts) {
            slot.0.clone_from(&chart.target);
            slot.1 = chart.limits;
        }
        let sweep = sweep_filters(&corr, &req.channels);
        for (chart, ir) in charts.iter_mut().zip(&estimates) {
            let Some(ir) = ir else { continue };
            let f = if chart.label == TOGETHER_LABEL {
                together_filter(&corr)
            } else {
                let li = labels.iter().position(|l| *l == chart.label).unwrap_or(0);
                sweep[li.min(sweep.len().saturating_sub(1))].clone()
            };
            let shows = chart.label != TOGETHER_LABEL || !f.filters.is_empty();
            let li = labels.iter().position(|l| *l == chart.label).unwrap_or(0);
            chart.predicted = shows.then(|| through_filters(&read_cal(li, ir), &f, fs));
            // A speaker with a model: the solve was given the model's estimate.
            if let (Some(Some(_)), Some(p), Some(est)) = (
                models.get(li),
                chart.predicted.as_mut(),
                chart.steady.as_ref(),
            ) {
                *p = through_filters(est, &f, fs);
            }
            chart.through = None;
        }
        let pushing = pushing_bands(&proven, pending);
        let shown = Arc::new(s.clone());
        sh.update(|v| {
            v.pushing = pushing;
            v.charts.clone_from(&charts);
            v.solve = Some(Arc::clone(&shown));
            v.correction = Some(corr.clone());
            v.filters = filters;
            v.bands.clone_from(&bands);
            if v.steady.len() != bands.len() {
                v.steady = vec![false; bands.len()];
            }
        });
        correction = Some(corr);
        solved = Some(s);
    }
}
