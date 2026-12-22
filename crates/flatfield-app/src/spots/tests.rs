use super::*;
use flatfield_dsp::repeats::TakeReport;

fn ev(target: &str, repeat: usize, of: usize, phase: Phase) -> SpotEvent {
    SpotEvent {
        target: target.into(),
        repeat,
        of,
        phase,
        input_peak_dbfs: Some(-20.0),
        overall: 0.5,
        total_remaining_s: 30.0,
    }
}

fn take(spoiled: bool) -> TakeReport {
    TakeReport {
        noise_db: -60.0,
        arrival: 0.0,
        deviation_db: 0.0,
        verdict: if spoiled {
            Verdict::Spoiled { excess_db: 20.0 }
        } else {
            Verdict::Kept
        },
    }
}

#[test]
fn events_drive_countdown_labels_and_dots() {
    let labels = vec!["Left".to_string(), "Right".to_string()];
    let mut s = SpotStatus::new(&labels, 3, 3.0);
    s.apply(&ev("Left", 1, 3, Phase::StartDelay { remaining_s: 2.4 }));
    assert_eq!(s.headline, "Starting in 3…");
    s.apply(&ev(
        "Left",
        2,
        3,
        Phase::Sweep {
            freq_hz: 1000.0,
            progress: 0.4,
            elapsed_s: 2.0,
            remaining_s: 3.0,
        },
    ));
    assert_eq!(s.headline, "Left speaker · sweep 2 of 3");
    assert_eq!(s.targets[0].dots[1], Dot::Playing);
    s.apply(&ev(
        "Left",
        3,
        3,
        Phase::Verdicts(vec![take(false), take(true), take(false)]),
    ));
    assert_eq!(s.targets[0].dots[1], Dot::Retaken);
    s.apply(&ev(
        "Left",
        3,
        4,
        Phase::Retake {
            reason: String::new(),
        },
    ));
    assert_eq!(s.targets[0].dots.len(), 4);
    assert_eq!(
        s.note.as_deref(),
        Some("A noise spoiled sweep 2 — measuring again")
    );
}

#[test]
fn spot_words() {
    assert_eq!(LAPTOP_SPOTS[0].describe(), "mic at your left ear");
    assert_eq!(LAPTOP_SPOTS[1].describe(), "mic at your right ear");
    assert_eq!(
        LAPTOP_SPOTS[2].describe(),
        "mic where the middle of your head is, facing the screen"
    );
}

/// Owner 2026-12-02: correct for the ears first. Each ear spot outweighs
/// the centre spot (the ears are the standard listener positions; the
/// centre only guards against narrow one-point peaks), and the solve
/// input Review builds carries each measured spot's weight, with a missing
/// spot left out.
#[test]
fn ear_spots_dominate_the_solve() {
    let _pool_guard = crate::review::pool_test_read();
    let (left, right, centre) = (
        LAPTOP_SPOTS[0].weight,
        LAPTOP_SPOTS[1].weight,
        LAPTOP_SPOTS[2].weight,
    );
    assert!(left > centre, "left ear outweighs the centre spot");
    assert!(right > centre, "right ear outweighs the centre spot");
    assert!(
        left + right > centre * 2.0,
        "the ears together dominate the solve"
    );
    let freqs = flatfield_dsp::target::grid();
    let curve = crate::plot::MeasuredCurve {
        uncalibrated_db: vec![0.0; freqs.len()],
        freqs_hz: freqs,
        points: Vec::new(),
        calibrated: false,
        f_lo: crate::plot::NEARFIELD_F1_HZ,
        quiet: Vec::new(),
        room_free_from_hz: None,
        adjust_db: Vec::new(),
    };
    let mut spots: Vec<Option<SpotMeasurement>> = (0..LAPTOP_SPOTS.len())
        .map(|_| {
            Some(SpotMeasurement {
                curves: vec![SpeakerCurve {
                    label: "Left".into(),
                    curve: curve.clone(),
                    ir: None,
                }],
                targets: Vec::new(),
            })
        })
        .collect();
    spots[1] = None;
    let table_weights = spot_weights(&LAPTOP_SPOTS, spots.len());
    let ch = crate::review::build_channel_measurements(&spots, &table_weights, None);
    let want: Vec<f64> = LAPTOP_SPOTS
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != 1)
        .map(|(_, s)| s.weight)
        .collect();
    assert_eq!(ch[0].weights, want);
}

#[test]
fn spot_table_lookup_matches_current_legacy_or_neither() {
    let current: Vec<String> = LAPTOP_SPOTS.iter().map(Spot::describe).collect();
    assert_eq!(spot_table_for(&current), Some(&LAPTOP_SPOTS[..]));
    assert_eq!(spot_weights(&LAPTOP_SPOTS, 3), vec![1.0, 1.0, 0.5]);

    let legacy: Vec<String> = LEGACY_LAPTOP_SPOTS.iter().map(Spot::describe).collect();
    assert_eq!(spot_table_for(&legacy), Some(&LEGACY_LAPTOP_SPOTS[..]));
    assert_eq!(
        spot_weights(&LEGACY_LAPTOP_SPOTS, 8),
        vec![1.0, 0.25, 0.25, 0.25, 1.0, 0.25, 0.25, 0.25]
    );

    let custom = vec!["driver seat".to_string(), "passenger seat".to_string()];
    assert_eq!(spot_table_for(&custom), None);
    assert_eq!(spot_weights(&[], custom.len()), vec![1.0, 1.0]);
    assert_eq!(spot_label(&[], &custom, 0), "driver seat");
    assert_eq!(spot_label(&[], &custom, 1), "passenger seat");
}

/// Writes a saved session's optimizer input (spots in order, calibration applied,
/// exactly as Review builds it) for the `optimize::tests::session_analysis` studies:
/// `FLATFIELD_SESSION=<copy of a .flatfield> FLATFIELD_SESSION_DUMP=<out>`.
#[test]
#[ignore = "needs a session (FLATFIELD_SESSION, FLATFIELD_SESSION_DUMP)"]
fn dump_session_for_analysis() {
    use std::fmt::Write as _;
    let path = std::env::var("FLATFIELD_SESSION").expect("set FLATFIELD_SESSION");
    let out = std::env::var("FLATFIELD_SESSION_DUMP").expect("set FLATFIELD_SESSION_DUMP");
    let opened = flatfield_session::Session::open(&path).expect("open session");
    let cal = opened
        .session
        .calibration
        .as_ref()
        .and_then(|c| c.active_calibration().ok().flatten());
    let labels: Vec<String> = opened
        .session
        .manifest
        .spots
        .iter()
        .map(|s| s.label.clone())
        .collect();
    let table = spot_table_for(&labels).unwrap_or(&[]);
    let n_spots = opened.session.manifest.spots.len().max(LAPTOP_SPOTS.len());
    let spots: Vec<Option<SpotMeasurement>> = (1..=n_spots)
        .map(|i| SpotMeasurement::from_captures(i, &opened.session.captures, cal.as_ref()))
        .collect();
    assert!(spots.iter().all(Option::is_some), "every spot measured");
    let weights = spot_weights(table, spots.len());
    let mut text = String::new();
    for ch in crate::review::build_channel_measurements(&spots, &weights, cal.as_ref()) {
        writeln!(text, "channel {} {}", ch.name, ch.positions.len()).unwrap();
        for p in &ch.positions {
            let cells: Vec<String> = p.iter().map(|x| format!("{x:e}")).collect();
            writeln!(text, "{}", cells.join(" ")).unwrap();
        }
    }
    std::fs::write(out, text).expect("write dump");
}

fn synth_capture(take: usize, spoiled: bool, adjust: Option<Vec<f64>>) -> SessionCapture {
    const FS: f64 = 48_000.0;
    const PRE: usize = 4_096;
    let mut sp = SweepParams::laptop(FS);
    sp.amplitude = 0.28;
    let sweep = Sweep::new(sp);
    let mut rp = RefParams::default_at(FS);
    rp.amplitude = 0.28;
    let reference = rp.signal();
    let tail_s = 1.25;
    let plan = StimulusPlan::new(1, 0, 0, &sweep, &rp, tail_s);
    let stim = plan.render(&sweep, &reference).remove(0);
    let mut sys = flatfield_dsp::sim::SimSystem::laptop(FS);
    sys.latency_s = 0.05;
    sys.snr_db = Some(70.0);
    sys.seed = take as u64;
    let y = sys.run(&stim, plan.len + (0.6 * FS) as usize);
    let mut samples = vec![0.0f32; PRE];
    samples.extend(y.iter().map(|&v| v as f32));
    let mut entry = flatfield_session::CaptureEntry::sweep(
        1,
        "Left",
        vec![0],
        take,
        48_000,
        flatfield_session::StimulusParams::standard(sp, rp, tail_s, -11.0, -10.0),
    );
    entry.playback_start_sample = PRE;
    entry.spoiled = spoiled;
    entry.model_adjust_db = adjust;
    SessionCapture::new(entry, samples)
}

#[test]
fn spoiled_take_model_adjust_is_ignored() {
    let centres = flatfield_dsp::push::centres();
    let mut bogus = vec![0.0; centres.len()];
    for (v, &c) in bogus.iter_mut().zip(&centres) {
        if (100.0..=220.0).contains(&c) {
            *v = 25.0;
        }
    }
    let clean = vec![synth_capture(1, false, None)];
    let with_spoiled = vec![
        synth_capture(1, false, None),
        synth_capture(2, true, Some(bogus)),
    ];
    let base = SpotMeasurement::from_captures(1, &clean, None).expect("clean");
    let got = SpotMeasurement::from_captures(1, &with_spoiled, None).expect("with spoiled");
    assert!(
        got.curves[0].curve.adjust_db.is_empty(),
        "spoiled take's model_adjust_db must be ignored, got {:?}",
        got.curves[0].curve.adjust_db
    );
    for (i, (&a, &b)) in base.curves[0]
        .curve
        .uncalibrated_db
        .iter()
        .zip(&got.curves[0].curve.uncalibrated_db)
        .enumerate()
    {
        assert!(
            (a - b).abs() < 1.0,
            "spoiled take shifted curve at {} Hz: {a:.2} vs {b:.2}",
            base.curves[0].curve.freqs_hz[i]
        );
    }
}

#[test]
fn close_mic_bass_is_not_corrupted_by_ear_model_adjust() {
    const FS: f64 = 48_000.0;
    let mut sp = SweepParams::laptop(FS);
    sp.amplitude = 0.28;
    let sweep = Sweep::new(sp);
    let rp = RefParams::default_at(FS);
    let reference = rp.signal();
    let plan = StimulusPlan::new(1, 0, 0, &sweep, &rp, 1.25);
    let stim = plan.render(&sweep, &reference).remove(0);

    // Ear sweep with noisy sub-bass (high-passed at 350 Hz + room noise) so join_close_mic engages.
    let mut ear_sys = flatfield_dsp::sim::SimSystem::laptop(FS);
    ear_sys.speaker = flatfield_dsp::biquad::Cascade::from_specs(
        &[flatfield_dsp::biquad::FilterSpec::Highpass {
            f0: 350.0,
            q: 0.707,
        }],
        FS,
    );
    ear_sys.gain *= 0.25;
    ear_sys.snr_db = Some(35.0);
    ear_sys.seed = 11;
    let ear_y = ear_sys.run(&stim, plan.len + (0.6 * FS) as usize);
    let ear_ir = timing::analyze(&ear_y, &plan, &sweep, &reference, &TimingConfig::default())
        .expect("ear ir")
        .ir;

    // Clean close-mic sweep.
    let mut near_sys = flatfield_dsp::sim::SimSystem::laptop(FS);
    near_sys.speaker = ear_sys.speaker.clone();
    near_sys.room_modes = flatfield_dsp::biquad::Cascade::default();
    near_sys.gain *= 6.0;
    near_sys.snr_db = Some(70.0);
    near_sys.seed = 12;
    let near_y = near_sys.run(&stim, plan.len + (0.6 * FS) as usize);
    let near_ir = timing::analyze(&near_y, &plan, &sweep, &reference, &TimingConfig::default())
        .expect("near ir")
        .ir;
    let near_curve = SpeakerCurve {
        label: "Left".into(),
        curve: MeasuredCurve::from_ir_band(&near_ir, None, crate::plot::NEARFIELD_F1_HZ),
        ir: Some(Arc::new(near_ir)),
    };

    let ear_room_free =
        MeasuredCurve::from_ir_room_free(&ear_ir, None, crate::plot::NEARFIELD_F1_HZ);
    let (_, fc) = join_close_mic(&ear_room_free, &near_curve.curve, None)
        .expect("join_close_mic must find a crossover");

    let centres = flatfield_dsp::push::centres();
    let mut adjust = vec![0.0; centres.len()];
    for (v, &c) in adjust.iter_mut().zip(&centres) {
        if c < fc {
            *v = 14.69;
        } else if c < 2.0 * fc {
            *v = 8.06;
        } else if (900.0..=1_100.0).contains(&c) {
            *v = 2.5;
        }
    }

    let base_curve = MeasuredCurve::from_ir_band(&ear_ir, None, crate::plot::NEARFIELD_F1_HZ);
    let mut adj_curve = base_curve.clone();
    adj_curve.adjust(&adjust);

    let spot_base = SpotMeasurement {
        curves: vec![SpeakerCurve {
            label: "Left".into(),
            curve: base_curve,
            ir: Some(Arc::new(ear_ir.clone())),
        }],
        targets: Vec::new(),
    }
    .for_setup(true, std::slice::from_ref(&near_curve), None);

    let spot_adj = SpotMeasurement {
        curves: vec![SpeakerCurve {
            label: "Left".into(),
            curve: adj_curve,
            ir: Some(Arc::new(ear_ir)),
        }],
        targets: Vec::new(),
    }
    .for_setup(true, &[near_curve], None);

    let b = &spot_base.curves[0].curve;
    let a = &spot_adj.curves[0].curve;
    let a_solver = a.solver_uncalibrated_db();
    let b_solver = b.solver_uncalibrated_db();
    for (i, &f) in b.freqs_hz.iter().enumerate() {
        // DSP-8: displayed plain measurement must never be altered by model_adjust_db.
        assert!(
            (a.uncalibrated_db[i] - b.uncalibrated_db[i]).abs() < 1e-6,
            "plain measurement at {f:.1} Hz was altered by model_adjust_db: {:.2} vs {:.2}",
            a.uncalibrated_db[i],
            b.uncalibrated_db[i]
        );
        if f < fc {
            assert!(
                (a_solver[i] - b_solver[i]).abs() < 1e-6,
                "close-mic bass at {f:.1} Hz (< fc={fc:.1}) was corrupted: {:.2} vs {:.2}",
                a_solver[i],
                b_solver[i]
            );
        }
        if f <= 1.5 * fc {
            assert!(
                (a_solver[i] - b_solver[i]).abs() < 1e-6,
                "close-mic blend at {f:.1} Hz (< 2*fc={:.1}) was corrupted: {:.2} vs {:.2}",
                2.0 * fc,
                a_solver[i],
                b_solver[i]
            );
        }
        if (985.0..=1_015.0).contains(&f) && 2.0 * fc < 900.0 {
            assert!(
                (a_solver[i] - b_solver[i] - 2.5).abs() < 0.2,
                "ear-band adjustment above join at {f:.1} Hz should be kept for solver: {:.2} vs {:.2}",
                a_solver[i] - b_solver[i],
                2.5
            );
        }
    }
}

/// DSP-8: identical audio with vs without `model_adjust_db` must produce the exact
/// same plain `MeasuredCurve` and Review "before" curve, while the solved correction
/// reflects `model_adjust_db` so reopening a session keeps its correction.
#[test]
fn model_adjust_keeps_before_curve_plain_and_steers_solver() {
    let _pool_guard = crate::review::pool_test_read();
    let centres = flatfield_dsp::push::centres();
    let mut adj = vec![0.0; centres.len()];
    for (a, &hz) in adj.iter_mut().zip(&centres) {
        if (3_000.0..=5_500.0).contains(&hz) {
            *a = 4.0;
        }
    }

    let plain_caps = vec![synth_capture(1, false, None)];
    let adj_caps = vec![synth_capture(1, false, Some(adj))];
    let plain_spot = SpotMeasurement::from_captures(1, &plain_caps, None).expect("plain");
    let adj_spot = SpotMeasurement::from_captures(1, &adj_caps, None).expect("adj");

    // 1. Plain MeasuredCurve is bit-identical.
    assert_eq!(
        plain_spot.curves[0].curve.uncalibrated_db,
        adj_spot.curves[0].curve.uncalibrated_db
    );
    assert_eq!(
        plain_spot.curves[0].curve.points,
        adj_spot.curves[0].curve.points
    );

    // 2. Review's "before" curve is identical, while its correction reflects the model.
    let decisions = crate::review::Decisions::for_scenario(ScenarioKind::Laptop);
    let solve = |spot: &SpotMeasurement| {
        let spots = [Some(spot.clone())];
        let display = crate::review::build_channel_measurements(&spots, &[1.0], None);
        let solver = crate::review::build_solver_channel_measurements(&spots, &[1.0], None);
        crate::review::compute_solve_with_solver_until(
            &decisions,
            &display,
            &solver,
            None,
            flatfield_dsp::optimize::REPEAT_FLOOR_DB,
            &|| false,
        )
        .expect("solved")
    };
    let s_plain = solve(&plain_spot);
    let s_adj = solve(&adj_spot);
    let before_diff = s_plain.speaker_plots[0]
        .overall_measured
        .iter()
        .zip(&s_adj.speaker_plots[0].overall_measured)
        .map(|(a, b)| (a.y - b.y).abs())
        .fold(0.0f64, f64::max);
    assert!(
        before_diff < 1e-9,
        "Review before curve changed by {before_diff:.6} dB under model_adjust_db"
    );
    let freqs = flatfield_dsp::target::grid();
    let i4k = freqs.partition_point(|&f| f < 4_000.0);
    let shape_at = |s: &crate::review::SolvedReview| {
        let c = &s.primary.correction;
        c.response_db(0, 48_000.0, &freqs)[i4k] - (c.preamp_db + c.channels[0].gain_db)
    };
    let c_plain = shape_at(&s_plain);
    let c_adj = shape_at(&s_adj);
    assert!(
        c_plain - c_adj > 2.0,
        "solver correction must reflect +4 dB model_adjust_db: plain={c_plain:.2}, adj={c_adj:.2}"
    );
}

/// DSP-18: `spots::average_curve` uses the exact same mid-band-normalized weighted
/// power average as `flatfield_dsp::target::seat_average` and Review.
#[test]
fn average_curve_uses_same_seat_power_average_as_target_and_review() {
    let freqs = flatfield_dsp::target::grid();
    let n = freqs.len();
    let mk = |vals: Vec<f64>| {
        let mut c = MeasuredCurve {
            freqs_hz: freqs.clone(),
            uncalibrated_db: vals,
            points: Vec::new(),
            calibrated: false,
            f_lo: crate::plot::NEARFIELD_F1_HZ,
            quiet: vec![false; n],
            room_free_from_hz: None,
            adjust_db: Vec::new(),
        };
        c.apply_calibration(None);
        c
    };
    let a = mk(freqs
        .iter()
        .map(|&f| if f < 500.0 { -12.0 } else { 0.0 })
        .collect());
    let b = mk(vec![0.0; n]);
    let avg = average_curve(&[(&a, 1.0), (&b, 1.0)], None).expect("avg");
    let i100 = freqs.partition_point(|&f| f < 100.0);
    let i1k = freqs.partition_point(|&f| f < 1_000.0);
    let want100 = 10.0 * ((10f64.powf(-1.2) + 1.0) / 2.0).log10();
    assert!(
        (avg.uncalibrated_db[i100] - want100).abs() < 1e-6,
        "100 Hz: {} vs {want100}",
        avg.uncalibrated_db[i100]
    );
    assert!(avg.uncalibrated_db[i1k].abs() < 1e-6);
}
