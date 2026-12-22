use super::*;
use crate::review::{Decisions, compute_solve};
use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode};
use flatfield_dsp::target::ChannelMeasurements;

#[test]
fn explorer_exports_under_userprofile_without_home() {
    let profile = std::env::temp_dir().join("A B");
    let env = |k: &str| (k == "USERPROFILE").then(|| profile.clone().into());
    assert_eq!(
        default_parent_folder(true, env),
        Some(profile.join("Documents/Flatfield"))
    );
    assert_eq!(default_parent_folder(true, |_| None), None);
    assert_eq!(
        default_parent_folder(false, env),
        Some("./Documents/Flatfield".into())
    );
}

fn make_correction(right_gain_db: f64) -> Correction {
    Correction {
        mode: ChannelMode::PerChannel,
        preamp_db: -3.5,
        shared: vec![],
        channels: vec![
            ChannelCorrection {
                name: "Left".into(),
                gain_db: 0.0,
                delay_ms: 0.0,
                filters: vec![FilterSpec::Peaking {
                    f0: 500.0,
                    q: 2.0,
                    gain_db: -2.0,
                }],
            },
            ChannelCorrection {
                name: "Right".into(),
                gain_db: right_gain_db,
                delay_ms: 0.0,
                filters: vec![FilterSpec::Peaking {
                    f0: 500.0,
                    q: 2.0,
                    gain_db: -2.0,
                }],
            },
        ],
    }
}

fn ee_job(root: &Path, device: &str, gain: f64) -> SaveJob {
    let profile = flatfield_export::builtin_profiles()
        .into_iter()
        .find(|p| p.id == "easyeffects")
        .expect("easyeffects profile");
    SaveJob {
        root: root.to_path_buf(),
        device: device.into(),
        readme_intro: format!("# {device}\n"),
        curve: HouseCurve::Laptop,
        high_pass: None,
        speaker: None,
        apps: vec![AppJob {
            profile,
            folder_name: "EasyEffects".into(),
            correction: make_correction(gain),
            one_eq: None,
            closeness: String::new(),
        }],
        delay: Duration::ZERO,
    }
}

#[test]
fn refusal_names_no_file_and_success_names_the_measured_curve() {
    let root = std::env::temp_dir().join(format!("flatfield-b7-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);

    for (gain, saves) in [(40.0, false), (0.0, true)] {
        let outcome = run_save(ee_job(&root, "Test", gain));
        assert_eq!(outcome.results[0].outcome.is_ok(), saves);
        assert_eq!(outcome.readme.contains("Not saved:"), !saves);
        assert_eq!(outcome.readme.contains("names start with"), saves);
        assert_eq!(
            outcome
                .readme
                .contains("The steps below use your measured **Laptop** target curve."),
            saves
        );
        assert_eq!(
            outcome.readme.contains(
                "With EasyEffects, load `Test – Laptop sound.json` from the EasyEffects folder."
            ),
            saves
        );
        let mut ex = ExportState::new(ScenarioKind::Laptop);
        ex.results = outcome.results;
        ex.saved = Some(Saved {
            dir: outcome.root,
            readme_written: outcome.readme_written,
            pages_written: outcome.pages_written,
            problems: outcome.problems,
            took: outcome.took,
        });
        assert_eq!(ex.all_saved_cleanly(), saves);
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn stereo_room_export_is_named_stereo_room() {
    use crate::review::ReviewState;
    use crate::spots::{SpeakerCurve, SpotMeasurement};

    let freqs = flatfield_dsp::target::grid();
    let curve = crate::plot::MeasuredCurve {
        uncalibrated_db: vec![80.0; freqs.len()],
        freqs_hz: freqs,
        points: Vec::new(),
        calibrated: false,
        f_lo: crate::plot::NEARFIELD_F1_HZ,
        quiet: Vec::new(),
        room_free_from_hz: None,
        adjust_db: Vec::new(),
    };
    let speaker = |label: &str| SpeakerCurve {
        label: label.to_string(),
        curve: curve.clone(),
        ir: None,
    };
    let spots = vec![Some(SpotMeasurement {
        curves: vec![speaker("Left"), speaker("Right")],
        targets: Vec::new(),
    })];
    let _pool_guard = crate::review::pool_test_read();
    let ctx = egui::Context::default();
    for (kind, want, never) in [
        (ScenarioKind::Stereo, "Stereo", "Desktop"),
        (ScenarioKind::StereoRoom, "Stereo room", "Desktop"),
        (ScenarioKind::HomeTheater, "Home theater", "Stereo room"),
    ] {
        let mut review = ReviewState::new();
        review.set_scenario(kind);
        let mut ex = ExportState::new(ScenarioKind::Laptop);
        ex.sync_scenario(kind);
        let start = Instant::now();
        while review.solved().is_none() {
            assert!(start.elapsed() < Duration::from_secs(120), "never solved");
            review.poll(&ctx, &spots, &[1.0], None);
            std::thread::sleep(Duration::from_millis(20));
        }
        let solved = review.solved().expect("solved");
        ex.poll(&ctx, solved);
        let name = ex.name().to_string();
        assert!(name.contains(want), "{kind:?}: default name {name:?}");
        assert!(!name.contains(never), "{kind:?}: default name {name:?}");
        let readme = ex.save_job(solved).readme_intro;
        let word = want.to_lowercase();
        assert!(
            readme.contains(&format!("for your {word}")),
            "{kind:?}: {readme}"
        );
        assert!(
            !readme.contains(&never.to_lowercase()),
            "{kind:?}: {readme}"
        );
        // A name the person typed is theirs.
        ex.set_name("My den");
        ex.sync_scenario(ScenarioKind::Stereo);
        ex.poll(&ctx, solved);
        assert_eq!(ex.name(), "My den");
    }
}

#[test]
fn a_panicking_fit_never_publishes_a_partial_map() {
    let _pool_guard = crate::review::pool_test_read();
    let solved = compute_solve(
        &Decisions::for_scenario(ScenarioKind::Laptop),
        &two_speakers(),
    );
    // With no profiles only the one-EQ thread calls stop. If both
    // panic the unjoined second thread would also unwind the scope.
    let caller = std::thread::current().id();
    let result = std::panic::catch_unwind(|| {
        fit_export(&solved, &[], &|| {
            assert_eq!(std::thread::current().id(), caller, "forced fit failure");
            false
        })
    });
    assert!(result.is_err(), "child panic swallowed: {result:?}");
}

/// Leaving, a changed correction or a new measurement stops Export's fitting: the
/// flag its threads look at is set, and a fit told to stop gives nothing back after
/// a few checks, not after the seconds of a whole fit.
#[test]
fn dropping_a_fit_in_flight_stops_it() {
    let _pool_guard = crate::review::pool_test_read();
    use std::sync::atomic::AtomicUsize;
    let cancel = Arc::new(AtomicBool::new(false));
    let mut ex = ExportState::new(ScenarioKind::Laptop);
    ex.pending = Some(Pending {
        generation: 1,
        job: Worker::start(&egui::Context::default(), || None),
        cancel: Arc::clone(&cancel),
    });
    ex.leave();
    assert!(cancel.load(Ordering::Relaxed));
    assert!(!ex.is_preparing());

    let solved = compute_solve(
        &Decisions::for_scenario(ScenarioKind::Laptop),
        &two_speakers(),
    );
    let profiles = flatfield_export::builtin_profiles();
    let checks = AtomicUsize::new(0);
    let stop = || checks.fetch_add(1, Ordering::SeqCst) >= 10;
    assert!(fit_export(&solved, &profiles, &stop).is_none());
    // Two speaker threads plus outer profile fit checks on the way out.
    let after = checks.load(Ordering::SeqCst) - 10;
    assert!(after <= 12, "{after} checks after the stop");
}

/// Owner 2026-12-05, 2026-12-07: the steep high-pass requires clean evidence (not
/// room noise) and either an evidenced out-of-bounds low-frequency range or measured
/// strain under real low-end drive; a clean full-range speaker gets none.
#[test]
fn high_pass_needs_clean_bass_and_a_reason() {
    let freqs = flatfield_dsp::target::grid();
    let roll = |knee_hz: f64, quiet_below: f64| {
        let positions = vec![
            freqs
                .iter()
                .map(|&f| {
                    if f < quiet_below {
                        f64::NAN
                    } else {
                        80.0 - 12.0 * (knee_hz / f).log2().max(0.0)
                    }
                })
                .collect(),
        ];
        let ch = ChannelMeasurements {
            name: "Left".into(),
            positions,
            weights: vec![1.0],
        };
        flatfield_dsp::target::prepare(
            &freqs,
            &[ch],
            &flatfield_dsp::target::Target::nearfield(),
            &flatfield_dsp::target::Rules::nearfield(),
        )
        .remove(0)
    };
    let mut distorts = flatfield_dsp::push::Limits::new();
    for b in &mut distorts.bands {
        if (150.0..=300.0).contains(&b.hz) {
            b.bad_db = Some(0.0);
            b.why = flatfield_dsp::push::Why::Distorts;
        }
    }
    let clean = flatfield_dsp::push::Limits::new();
    let noisy = roll(450.0, 200.0);
    let measured = roll(450.0, 40.0);
    let full_range = roll(35.0, 10.0);
    // Too quiet to measure below the edge: never high-pass, even if distorting.
    assert_eq!(high_pass_low_end(&freqs, &noisy, &distorts, 6.0), None);
    // Evidenced out-of-bounds low end (measured cleanly below playable_low_hz): gets
    // high-pass below playable_low_hz.
    assert_eq!(
        high_pass_low_end(&freqs, &measured, &distorts, 6.0),
        Some(measured.playable_low_hz)
    );
    assert_eq!(
        high_pass_low_end(&freqs, &measured, &clean, 0.0),
        Some(measured.playable_low_hz)
    );
    // Clean full-range speaker (plays near full range, no strain): never high-passed.
    assert_eq!(high_pass_low_end(&freqs, &full_range, &clean, 0.0), None);
    assert_eq!(
        flatfield_export::high_pass_for(&[full_range.playable_low_hz]),
        None
    );
}

/// Bug 3: a band-limited speaker whose 20 dB roll-off (`playable_low_hz ~ 134 Hz`) is
/// cleanly established above the noise floor still gets the 24 dB/oct high-pass at
/// `playable_low_hz / 2.2` even when sub-bass below 80 Hz falls into the noise floor.
#[test]
fn high_pass_enables_when_sub_bass_below_playable_low_falls_into_noise() {
    let freqs = flatfield_dsp::target::grid();
    // Roll off at 24 dB/oct below 238 Hz so playable_low_hz sits around ~134 Hz,
    // and mark below 80 Hz as too quiet to measure (under noise floor).
    let positions = vec![
        freqs
            .iter()
            .map(|&f| {
                if f < 80.0 {
                    f64::NAN
                } else {
                    80.0 - 24.0 * (238.0 / f).log2().max(0.0)
                }
            })
            .collect(),
    ];
    let ch = ChannelMeasurements {
        name: "Left".into(),
        positions,
        weights: vec![1.0],
    };
    let region = flatfield_dsp::target::prepare(
        &freqs,
        &[ch],
        &flatfield_dsp::target::Target::nearfield(),
        &flatfield_dsp::target::Rules::nearfield(),
    )
    .remove(0);
    assert!(
        region.playable_low_hz > 120.0 && region.playable_low_hz < 150.0,
        "expected playable_low_hz ~ 134 Hz, got {}",
        region.playable_low_hz
    );
    let clean = flatfield_dsp::push::Limits::new();
    assert_eq!(
        high_pass_low_end(&freqs, &region, &clean, 0.0),
        Some(region.playable_low_hz),
        "sub-bass buried in noise below 80 Hz must not suppress the 24 dB/oct high-pass"
    );
    let hp = flatfield_export::high_pass_for(&[region.playable_low_hz])
        .expect("high-pass corner enabled");
    assert!(
        hp > 50.0 && hp < 70.0,
        "expected HP corner near 61 Hz, got {hp}"
    );
}

/// A band-limited speaker whose roll-off is cleanly established at and above
/// `playable_low_hz` (~135 Hz) still gets its high-pass even when points immediately
/// below `playable_low_hz` are `quiet` (buried in room noise) or a narrow notch
/// inside `[playable_low_hz, playable_low_hz * 2^(1/3)]` dips into noise.
#[test]
fn high_pass_enables_when_points_immediately_below_playable_low_are_quiet() {
    let freqs = flatfield_dsp::target::grid();
    let clean = flatfield_dsp::push::Limits::new();

    // Speaker plays down to ~135 Hz (where it is 20 dB below mid-band), and everything
    // immediately below 135 Hz falls into room noise (`quiet`).
    let positions = vec![
        freqs
            .iter()
            .map(|&f| {
                if f < 134.0 {
                    f64::NAN
                } else {
                    80.0 - 24.0 * (240.0 / f).log2().max(0.0)
                }
            })
            .collect(),
    ];
    let ch = ChannelMeasurements {
        name: "Left".into(),
        positions,
        weights: vec![1.0],
    };
    let mut region = flatfield_dsp::target::prepare(
        &freqs,
        &[ch],
        &flatfield_dsp::target::Target::nearfield(),
        &flatfield_dsp::target::Rules::nearfield(),
    )
    .remove(0);
    // Force the exact boundary case: playable_low_hz = 135 Hz, points immediately below
    // 135 Hz are quiet, points at and above 135 Hz are clean.
    region.playable_low_hz = 135.0;
    region.quiet = freqs.iter().map(|&f| f < 135.0).collect();
    assert_eq!(
        high_pass_low_end(&freqs, &region, &clean, 0.0),
        Some(135.0),
        "quiet points immediately below playable_low_hz must not suppress HPF"
    );

    // Also mirror 21-41 Left: quiet below 120 Hz plus a narrow 3-point quiet notch
    // right above playable_low_hz (135 Hz), with the rest of [135, 170] clean.
    region.quiet = freqs
        .iter()
        .map(|&f| f < 120.0 || (138.0..=143.0).contains(&f))
        .collect();
    assert_eq!(
        high_pass_low_end(&freqs, &region, &clean, 0.0),
        Some(135.0),
        "a narrow quiet notch above playable_low_hz must not suppress HPF"
    );
}

/// The strain gate uses real low-end drive (actual low-end boost + written output
/// gain), NEVER headroom/preamp (`-written_gain`) alone: a +12 dB mid-band boost with
/// negative preamp gives 0 dB low-end drive (no high-pass), while an actual low-end
/// boost that pushes `boost + written_gain` past `bad_db` triggers it.
#[test]
fn high_pass_gates_on_real_low_end_drive_not_headroom() {
    assert_eq!(low_end_drive_db(0.0, -6.0), 0.0);
    assert_eq!(low_end_drive_db(10.0, -6.0), 4.0);
    assert_eq!(low_end_drive_db(2.0, -6.0), 0.0);
    assert_eq!(low_end_drive_db(0.0, 1.0), 1.0);

    // Mid-band +12 dB boost only (0 dB boost at 55 Hz): negative written gain must
    // NOT count as extra bass drive!
    let mut mid_only = make_correction(0.0);
    mid_only.preamp_db = -12.0;
    for c in &mut mid_only.channels {
        c.filters = vec![FilterSpec::Peaking {
            f0: 1_000.0,
            q: 1.0,
            gain_db: 12.0,
        }];
    }
    let gates = |bad: f64| {
        vec![HighPassGate {
            low_hz: 60.0,
            measured: true,
            out_of_band: false,
            strained: vec![(55.0, bad)],
        }]
    };
    assert!(
        written_low_ends(Some(&gates(1.0)), &mid_only, None).is_empty(),
        "negative preamp/headroom alone must never trigger high-pass"
    );

    // Real low-end boost at 55 Hz (+10 dB): drive = boost + written_gain > 0.
    let mut bass_boost = make_correction(0.0);
    bass_boost.preamp_db = -10.0;
    for c in &mut bass_boost.channels {
        c.filters = vec![FilterSpec::Peaking {
            f0: 55.0,
            q: 1.0,
            gain_db: 10.0,
        }];
    }
    let written_no_hp = flatfield_export::output_gain(&bass_boost, &[], None).limited_db;
    let written_with_hp = flatfield_export::output_gain(&bass_boost, &[60.0], None).limited_db;
    let boost = channel_eq_gain_db(&bass_boost, 0, 55.0);
    let drive_min =
        low_end_drive_db(boost, written_no_hp).min(low_end_drive_db(boost, written_with_hp));
    assert!(
        drive_min > 0.5,
        "expected real low-end drive > 0.5 dB, got {drive_min}"
    );
    assert!(written_low_ends(Some(&gates(drive_min + 1.0)), &bass_boost, None).is_empty());
    assert_eq!(
        written_low_ends(Some(&gates(drive_min - 0.5)), &bass_boost, None),
        vec![60.0]
    );
}

/// The save's decision ([`written_low_ends`]): every speaker must qualify cleanly;
/// one noisy or unstrained non-out-of-band speaker gives none.
#[test]
fn written_low_ends_needs_every_speaker() {
    let correction = make_correction(0.0);
    let gate = |low_hz: f64, measured: bool, out_of_band: bool, bad: Option<f64>| HighPassGate {
        low_hz,
        measured,
        out_of_band,
        strained: bad.map(|d| (low_hz, d)).into_iter().collect(),
    };
    let both = vec![
        gate(300.0, true, false, Some(0.0)),
        gate(320.0, true, false, Some(0.0)),
    ];
    assert_eq!(
        written_low_ends(Some(&both), &correction, None),
        vec![300.0, 320.0]
    );
    let far = vec![
        gate(300.0, true, false, Some(0.0)),
        gate(320.0, true, false, Some(12.0)),
    ];
    assert!(written_low_ends(Some(&far), &correction, None).is_empty());
    let quiet = vec![
        gate(300.0, true, true, Some(0.0)),
        gate(320.0, false, false, Some(0.0)),
    ];
    assert!(written_low_ends(Some(&quiet), &correction, None).is_empty());
    let oob = vec![gate(300.0, true, true, None), gate(320.0, true, true, None)];
    assert_eq!(
        written_low_ends(Some(&oob), &correction, None),
        vec![300.0, 320.0]
    );
    assert!(written_low_ends(None, &correction, None).is_empty());
}

fn two_speakers() -> Vec<ChannelMeasurements> {
    let freqs = flatfield_dsp::target::grid();
    ["Left", "Right"]
        .into_iter()
        .map(|name| ChannelMeasurements {
            name: name.into(),
            positions: vec![
                freqs
                    .iter()
                    .map(|f| 80.0 + 4.0 * (-((f / 800.0).log2()).powi(2)).exp())
                    .collect(),
            ],
            weights: vec![1.0],
        })
        .collect()
}

#[test]
fn saved_list_sets_aside_old_unhashed_and_edited_presets_and_replaces_cleanly() {
    let root = std::env::temp_dir().join(format!("flatfield-hash-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let rel = "EasyEffects/Desk – Laptop sound.json";
    let preset = root.join(rel);
    let aside1 = root.join("EasyEffects/Desk – Laptop sound (earlier).json");
    let aside2 = root.join("EasyEffects/Desk – Laptop sound (earlier 2).json");
    // 1. Old hashless folder: old bytes survive under (earlier), new preset written at its name;
    // an unlisted-target file in another folder stays right where it is.
    let other = root.join("OtherApp/keep.txt");
    std::fs::create_dir_all(preset.parent().unwrap()).unwrap();
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    std::fs::write(&preset, b"legacy").unwrap();
    std::fs::write(&other, b"stays").unwrap();
    std::fs::write(root.join(SAVED_LIST), format!("{rel}\nOtherApp/keep.txt\n")).unwrap();
    let out = run_save(ee_job(&root, "Desk", 0.0));
    assert!(out.results[0].outcome.is_ok());
    assert_eq!(std::fs::read(&aside1).unwrap(), b"legacy");
    assert_eq!(std::fs::read(&other).unwrap(), b"stays");
    let fresh = std::fs::read(&preset).unwrap();
    assert_ne!(fresh, b"legacy");
    assert!(
        out.problems.iter().any(|p| p.contains("(earlier).json")),
        "{:?}",
        out.problems
    );
    // Second save is quiet and never removes (earlier) or the untouched file.
    assert!(run_save(ee_job(&root, "Desk", 0.0)).problems.is_empty());
    assert_eq!(std::fs::read(&aside1).unwrap(), b"legacy");
    assert_eq!(std::fs::read(&other).unwrap(), b"stays");

    // 2. Edited preset: moved aside to (earlier 2), new preset written, next save quiet.
    std::fs::write(&preset, b"edited").unwrap();
    let out = run_save(ee_job(&root, "Desk", 0.0));
    assert!(out.results[0].outcome.is_ok());
    assert_eq!(std::fs::read(&aside1).unwrap(), b"legacy");
    assert_eq!(std::fs::read(&aside2).unwrap(), b"edited");
    assert_eq!(std::fs::read(&preset).unwrap(), fresh);
    assert!(
        out.problems.iter().any(|p| p.contains("(earlier 2).json")),
        "{:?}",
        out.problems
    );
    assert!(run_save(ee_job(&root, "Desk", 0.0)).problems.is_empty());
    assert_eq!(std::fs::read(&aside1).unwrap(), b"legacy");
    assert_eq!(std::fs::read(&aside2).unwrap(), b"edited");

    // 3. If renaming aside fails, do not overwrite the edited file and report an error for that app.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&preset, b"precious").unwrap();
        let dir = preset.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let out = run_save(ee_job(&root, "Desk", 0.0));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(out.results[0].outcome.is_err(), "{:?}", out.results[0]);
        assert_eq!(std::fs::read(&preset).unwrap(), b"precious");
    }
    let _ = std::fs::remove_dir_all(&root);
}
