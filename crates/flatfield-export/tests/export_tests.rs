use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Correction};
use flatfield_export::{
    ExportError, FormatId, Profile, ROUND_TRIP_TOLERANCE_DB, builtin_profiles, export,
    instructions, load_profiles_from_dir, verify,
};

static NEXT_TMP_ID: AtomicUsize = AtomicUsize::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "flatfield-export-test-{}-{}-{}",
        std::process::id(),
        label,
        id
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

fn cleanup_dir(dir: &Path) {
    let _ = fs::remove_dir_all(dir);
}

/// Fixed 2-channel PerChannel correction with peaking + both shelves + preamp + trim + delay.
fn sample_per_channel_correction() -> Correction {
    Correction {
        mode: ChannelMode::PerChannel,
        preamp_db: -4.25,
        shared: vec![],
        channels: vec![
            ChannelCorrection {
                name: "Left".into(),
                gain_db: 0.0,
                delay_ms: 0.0,
                filters: vec![
                    FilterSpec::LowShelf {
                        f0: 85.0,
                        q: 0.707,
                        gain_db: 2.5,
                    },
                    FilterSpec::Peaking {
                        f0: 245.5,
                        q: 3.25,
                        gain_db: -5.4,
                    },
                    FilterSpec::Peaking {
                        f0: 1420.0,
                        q: 1.8,
                        gain_db: 3.1,
                    },
                    FilterSpec::HighShelf {
                        f0: 8500.0,
                        q: 0.707,
                        gain_db: -1.75,
                    },
                ],
            },
            ChannelCorrection {
                name: "Right".into(),
                gain_db: -1.5,
                delay_ms: 0.625,
                filters: vec![
                    FilterSpec::LowShelf {
                        f0: 90.0,
                        q: 0.75,
                        gain_db: 2.2,
                    },
                    FilterSpec::Peaking {
                        f0: 310.0,
                        q: 4.1,
                        gain_db: -4.8,
                    },
                    FilterSpec::HighShelf {
                        f0: 9200.0,
                        q: 0.707,
                        gain_db: -2.0,
                    },
                ],
            },
        ],
    }
}

/// Fixed 2-channel Global correction with peaking + both shelves + non-zero preamp.
fn sample_global_correction() -> Correction {
    Correction {
        mode: ChannelMode::Global,
        preamp_db: -3.5,
        shared: vec![
            FilterSpec::LowShelf {
                f0: 100.0,
                q: 0.707,
                gain_db: 2.8,
            },
            FilterSpec::Peaking {
                f0: 420.0,
                q: 2.5,
                gain_db: -4.2,
            },
            FilterSpec::HighShelf {
                f0: 10000.0,
                q: 0.707,
                gain_db: -1.5,
            },
        ],
        channels: vec![
            ChannelCorrection {
                name: "Left".into(),
                gain_db: 0.0,
                delay_ms: 0.0,
                filters: vec![],
            },
            ChannelCorrection {
                name: "Right".into(),
                gain_db: 0.0,
                delay_ms: 0.0,
                filters: vec![],
            },
        ],
    }
}

/// Fixed 2-channel LinkedHf correction (shared HF filters + independent LF filters + trim + delay).
fn sample_linked_hf_correction() -> Correction {
    Correction {
        mode: ChannelMode::LinkedHf { link_hz: 500.0 },
        preamp_db: -3.75,
        shared: vec![
            FilterSpec::Peaking {
                f0: 2100.0,
                q: 1.5,
                gain_db: 2.2,
            },
            FilterSpec::HighShelf {
                f0: 9000.0,
                q: 0.707,
                gain_db: -1.5,
            },
        ],
        channels: vec![
            ChannelCorrection {
                name: "Left".into(),
                gain_db: 0.0,
                delay_ms: 0.25,
                filters: vec![
                    FilterSpec::LowShelf {
                        f0: 80.0,
                        q: 0.707,
                        gain_db: 1.5,
                    },
                    FilterSpec::Peaking {
                        f0: 160.0,
                        q: 3.5,
                        gain_db: -6.0,
                    },
                ],
            },
            ChannelCorrection {
                name: "Right".into(),
                gain_db: -0.75,
                delay_ms: 0.0,
                filters: vec![FilterSpec::Peaking {
                    f0: 195.0,
                    q: 4.0,
                    gain_db: -5.2,
                }],
            },
        ],
    }
}

fn find_profile(id: &str) -> Profile {
    builtin_profiles()
        .into_iter()
        .find(|p| p.id == id)
        .unwrap_or_else(|| panic!("missing built-in profile '{id}'"))
}

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn assert_matches_golden(profile_id: &str, mode_label: &str, written_paths: &[PathBuf]) {
    let expected_dir = fixture_dir().join(format!("{profile_id}_{mode_label}"));
    let config_files: Vec<&PathBuf> = written_paths
        .iter()
        .filter(|p| p.extension().and_then(|e| e.to_str()) != Some("md"))
        .collect();
    assert!(
        !config_files.is_empty(),
        "no config files written for {profile_id}/{mode_label}"
    );
    if std::env::var_os("UPDATE_GOLDENS").is_some() {
        fs::create_dir_all(&expected_dir).expect("create fixture dir");
        for path in &config_files {
            let name = path.file_name().expect("file name");
            fs::copy(path, expected_dir.join(name)).expect("copy golden fixture");
        }
        return;
    }
    assert!(
        expected_dir.is_dir(),
        "missing golden fixture dir {}",
        expected_dir.display()
    );
    let mut expected_names: Vec<String> = fs::read_dir(&expected_dir)
        .expect("read fixture dir")
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    expected_names.sort();
    let mut actual_names: Vec<String> = config_files
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    actual_names.sort();
    assert_eq!(
        actual_names, expected_names,
        "written config file names differ from golden dir for {profile_id}/{mode_label}"
    );
    for path in &config_files {
        let name = path.file_name().unwrap();
        let actual = fs::read_to_string(path).expect("read written config");
        let expected =
            fs::read_to_string(expected_dir.join(name)).expect("read golden fixture file");
        assert_eq!(
            actual,
            expected,
            "golden mismatch in {profile_id}/{mode_label}/{}",
            name.to_string_lossy()
        );
    }
}

#[test]
fn builtin_profiles_load_all_six_targets() {
    let profiles = builtin_profiles();
    let ids: Vec<&str> = profiles.iter().map(|p| p.id.as_str()).collect();
    for required in [
        "pipewire",
        "easyeffects",
        "equalizer-apo",
        "camilladsp",
        "generic-peq",
        "graphic-eq",
    ] {
        assert!(
            ids.contains(&required),
            "built-in profiles missing '{required}'; found {ids:?}"
        );
    }
    for p in &profiles {
        assert!(!p.name.is_empty());
        assert!(p.constraints.max_filters > 0);
        assert!(p.constraints.q_min > 0.0 && p.constraints.q_min < p.constraints.q_max);
        assert!(p.constraints.gain_min_db < p.constraints.gain_max_db);
        assert!(
            p.constraints.freq_min_hz > 0.0
                && p.constraints.freq_min_hz < p.constraints.freq_max_hz
        );
        assert!(p.constraints.sample_rate > 0.0);
    }
}

#[test]
fn user_profiles_missing_dir_valid_file_and_malformed_file() {
    let base = temp_dir("profiles");

    // 1. Missing directory is fine and returns built-ins.
    let missing = base.join("does-not-exist");
    let loaded = load_profiles_from_dir(&missing).expect("missing user dir should succeed");
    assert_eq!(loaded.len(), builtin_profiles().len());

    // 2. Valid user profile loads alongside built-ins.
    let user_dir = base.join("profiles");
    fs::create_dir_all(&user_dir).unwrap();
    fs::write(
        user_dir.join("car-headunit.toml"),
        r#"
id = "car-headunit"
name = "My Car DSP (10-band PEQ)"
format = "generic-peq"
max_filters = 10
shelves = false
q_min = 0.5
q_max = 10.0
gain_min_db = -12.0
gain_max_db = 12.0
freq_min_hz = 20.0
freq_max_hz = 20000.0
freq_decimals = 0
gain_decimals = 1
q_decimals = 2
sample_rate = 48000.0
per_channel = true
delay = false
"#,
    )
    .unwrap();
    let loaded = load_profiles_from_dir(&user_dir).expect("valid user profile should load");
    let car = loaded
        .iter()
        .find(|p| p.id == "car-headunit")
        .expect("user profile present");
    assert_eq!(car.format, FormatId::GenericPeq);
    assert_eq!(car.constraints.max_filters, 10);
    assert!(!car.constraints.shelves);

    // 3. Malformed TOML is reported in plain words (not a panic).
    let bad_dir = base.join("bad-toml");
    fs::create_dir_all(&bad_dir).unwrap();
    fs::write(bad_dir.join("broken.toml"), "id = [not valid toml").unwrap();
    let err = load_profiles_from_dir(&bad_dir).expect_err("malformed profile must return Err");
    let msg = err.to_string();
    assert!(
        matches!(err, ExportError::InvalidProfile { .. }),
        "expected InvalidProfile, got {err:?}"
    );
    assert!(
        msg.contains("broken.toml"),
        "error should name the bad file: {msg}"
    );

    // 4. Semantically invalid range (q_min >= q_max) is rejected in plain words.
    let bad_range_dir = base.join("bad-range");
    fs::create_dir_all(&bad_range_dir).unwrap();
    fs::write(
        bad_range_dir.join("inverted.toml"),
        r#"
id = "bad-q"
name = "Broken Q Range"
format = "generic-peq"
max_filters = 10
shelves = true
q_min = 5.0
q_max = 1.0
gain_min_db = -12.0
gain_max_db = 12.0
freq_min_hz = 20.0
freq_max_hz = 20000.0
sample_rate = 48000.0
per_channel = true
delay = false
"#,
    )
    .unwrap();
    let err =
        load_profiles_from_dir(&bad_range_dir).expect_err("inverted Q range must be rejected");
    assert!(matches!(err, ExportError::InvalidProfile { .. }));
    assert!(err.to_string().contains("q_min"));

    cleanup_dir(&base);
}

#[test]
fn export_refuses_when_profile_has_fewer_filters_than_correction() {
    let mut profile = find_profile("equalizer-apo");
    profile.constraints.max_filters = 2; // sample_per_channel_correction has 4 filters on Left
    let out = temp_dir("too-many-filters");
    let err = export(&sample_per_channel_correction(), &profile, &out)
        .expect_err("export must refuse instead of silently truncating filters");
    assert!(
        matches!(
            err,
            ExportError::TooManyFilters {
                count: 4,
                max: 2,
                ..
            }
        ),
        "unexpected error: {err:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("Left") && msg.contains('4') && msg.contains('2'),
        "{msg}"
    );
    // Nothing should have been written to disk on refusal.
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
    cleanup_dir(&out);
}

#[test]
fn export_refuses_shelves_when_profile_disallows_them() {
    let mut profile = find_profile("generic-peq");
    profile.constraints.shelves = false;
    let out = temp_dir("no-shelves");
    let err = export(&sample_per_channel_correction(), &profile, &out)
        .expect_err("export must refuse shelves when shelves = false");
    assert!(
        matches!(err, ExportError::ShelvesUnsupported { .. }),
        "unexpected error: {err:?}"
    );
    cleanup_dir(&out);
}

#[test]
fn export_refuses_per_channel_when_profile_is_global_only() {
    let mut profile = find_profile("generic-peq");
    profile.constraints.per_channel = false;
    let out = temp_dir("global-only");
    let err = export(&sample_per_channel_correction(), &profile, &out)
        .expect_err("export must refuse per-channel correction when per_channel = false");
    assert!(
        matches!(err, ExportError::PerChannelUnsupported { .. }),
        "unexpected error: {err:?}"
    );
    cleanup_dir(&out);
}

#[test]
fn round_trip_and_golden_pipewire() {
    let profile = find_profile("pipewire");
    for (mode_label, corr) in [
        ("per_channel", sample_per_channel_correction()),
        ("global", sample_global_correction()),
    ] {
        let out = temp_dir(&format!("pw-{mode_label}"));
        let paths = export(&corr, &profile, &out).expect("pipewire export");
        assert_matches_golden("pipewire", mode_label, &paths);
        let report = verify(&corr, &profile, &paths).expect("pipewire verify");
        assert!(
            report.passed && report.max_error_db <= ROUND_TRIP_TOLERANCE_DB,
            "pipewire {mode_label} round-trip failed: {report:?}"
        );
        for ch in &report.channels {
            assert!(
                ch.delay_error_ms.expect("delay checked") <= 0.001,
                "delay mismatch: {ch:?}"
            );
        }
        cleanup_dir(&out);
    }
}

#[test]
fn round_trip_and_golden_easyeffects() {
    let profile = find_profile("easyeffects");
    for (mode_label, corr) in [
        // No-trim variant: separate levels are covered in easyeffects_lr.rs.
        ("per_channel", no_trim_per_channel()),
        ("global", sample_global_correction()),
    ] {
        let out = temp_dir(&format!("ee-{mode_label}"));
        let paths = export(&corr, &profile, &out).expect("easyeffects export");
        assert_matches_golden("easyeffects", mode_label, &paths);
        let report = verify(&corr, &profile, &paths).expect("easyeffects verify");
        assert!(
            report.passed && report.max_error_db <= ROUND_TRIP_TOLERANCE_DB,
            "easyeffects {mode_label} round-trip failed: {report:?}"
        );
        for ch in &report.channels {
            assert!(
                ch.delay_error_ms.expect("delay checked") <= 0.001,
                "delay mismatch: {ch:?}"
            );
        }
        cleanup_dir(&out);
    }
}

#[test]
fn round_trip_and_golden_equalizer_apo() {
    let profile = find_profile("equalizer-apo");
    for (mode_label, corr) in [
        ("per_channel", sample_per_channel_correction()),
        ("global", sample_global_correction()),
    ] {
        let out = temp_dir(&format!("apo-{mode_label}"));
        let paths = export(&corr, &profile, &out).expect("equalizer-apo export");
        assert_matches_golden("equalizer-apo", mode_label, &paths);
        let report = verify(&corr, &profile, &paths).expect("equalizer-apo verify");
        assert!(
            report.passed && report.max_error_db <= ROUND_TRIP_TOLERANCE_DB,
            "equalizer-apo {mode_label} round-trip failed: {report:?}"
        );
        for ch in &report.channels {
            assert!(
                ch.delay_error_ms.expect("delay checked") <= 0.001,
                "delay mismatch: {ch:?}"
            );
        }
        cleanup_dir(&out);
    }
}

#[test]
fn round_trip_and_golden_camilladsp() {
    let profile = find_profile("camilladsp");
    for (mode_label, corr) in [
        ("per_channel", sample_per_channel_correction()),
        ("global", sample_global_correction()),
    ] {
        let out = temp_dir(&format!("cdsp-{mode_label}"));
        let paths = export(&corr, &profile, &out).expect("camilladsp export");
        assert_matches_golden("camilladsp", mode_label, &paths);
        let report = verify(&corr, &profile, &paths).expect("camilladsp verify");
        assert!(
            report.passed && report.max_error_db <= ROUND_TRIP_TOLERANCE_DB,
            "camilladsp {mode_label} round-trip failed: {report:?}"
        );
        for ch in &report.channels {
            assert!(
                ch.delay_error_ms.expect("delay checked") <= 0.001,
                "delay mismatch: {ch:?}"
            );
        }
        cleanup_dir(&out);
    }
}

#[test]
fn round_trip_and_golden_generic_peq() {
    let profile = find_profile("generic-peq");
    for (mode_label, corr) in [
        ("per_channel", sample_per_channel_correction()),
        ("global", sample_global_correction()),
    ] {
        let out = temp_dir(&format!("peq-{mode_label}"));
        let paths = export(&corr, &profile, &out).expect("generic-peq export");
        assert_matches_golden("generic-peq", mode_label, &paths);
        let report = verify(&corr, &profile, &paths).expect("generic-peq verify");
        assert!(
            report.passed && report.max_error_db <= ROUND_TRIP_TOLERANCE_DB,
            "generic-peq {mode_label} round-trip failed: {report:?}"
        );
        cleanup_dir(&out);
    }
}

#[test]
fn round_trip_and_golden_graphic_eq() {
    let profile = find_profile("graphic-eq");
    for (mode_label, corr) in [
        ("per_channel", sample_per_channel_correction()),
        ("global", sample_global_correction()),
    ] {
        let out = temp_dir(&format!("geq-{mode_label}"));
        let paths = export(&corr, &profile, &out).expect("graphic-eq export");
        assert_matches_golden("graphic-eq", mode_label, &paths);
        let report = verify(&corr, &profile, &paths).expect("graphic-eq verify");
        assert!(
            report.passed && report.max_error_db <= ROUND_TRIP_TOLERANCE_DB,
            "graphic-eq {mode_label} round-trip at sampled points failed: {report:?}"
        );
        for ch in &report.channels {
            let interp_err = ch
                .interpolation_max_error_db
                .expect("GraphicEQ must report honest interpolation error between points");
            println!(
                "GraphicEQ {mode_label} {}: point_max_err={:.5} dB, interp_48ppo_max_err={:.5} dB",
                ch.channel_name, ch.max_error_db, interp_err
            );
            assert!(
                interp_err.is_finite() && (0.0..1.0).contains(&interp_err),
                "unexpected interpolation error: {interp_err}"
            );
        }
        cleanup_dir(&out);
    }
}

#[test]
fn round_trip_linked_hf_across_all_writers() {
    let corr = sample_linked_hf_correction();
    for profile in builtin_profiles() {
        // SoundSource takes one EQ for both speakers, not per-speaker corrections; its own
        // tests (tests/soundsource_format.rs) cover it.
        if profile.takes_one_eq_only() {
            continue;
        }
        let out = temp_dir(&format!("linked-{}", profile.id));
        let paths = export(&corr, &profile, &out)
            .unwrap_or_else(|e| panic!("export failed for {}: {e}", profile.id));
        let report = verify(&corr, &profile, &paths)
            .unwrap_or_else(|e| panic!("verify failed for {}: {e}", profile.id));
        assert!(
            report.passed && report.max_error_db <= ROUND_TRIP_TOLERANCE_DB,
            "linked_hf round-trip failed for {}: {report:?}",
            profile.id
        );
        cleanup_dir(&out);
    }
}

#[test]
fn instruction_sheets_cover_paths_preamp_latency_and_no_stacking_warning() {
    let corr = sample_per_channel_correction();
    for profile in builtin_profiles() {
        // SoundSource takes one EQ for both speakers, not per-speaker corrections; its own
        // tests (tests/soundsource_format.rs) cover it.
        if profile.takes_one_eq_only() {
            continue;
        }
        let out = temp_dir(&format!("inst-{}", profile.id));
        let corr = if profile.id == "easyeffects" {
            no_trim_per_channel()
        } else {
            corr.clone()
        };
        let paths = export(&corr, &profile, &out).expect("export");
        let md = instructions(&corr, &profile, &paths);

        // Must also be written to disk as a Markdown instruction sheet.
        let md_path = paths
            .iter()
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
            .expect("instruction sheet file written");
        assert_eq!(fs::read_to_string(md_path).unwrap(), md);

        // Common plain-language requirements.
        assert!(
            md.contains("To turn the correction off"),
            "missing turn-off step for {}",
            profile.id
        );
        assert!(
            md.to_lowercase().contains("latency"),
            "missing latency note for {}",
            profile.id
        );
        assert!(
            md.contains("-4.25 dB") || md.contains("4.25 dB"),
            "missing preamp note for {}: {md}",
            profile.id
        );
        assert!(
            md.to_lowercase().contains("another")
                || md.to_lowercase().contains("other eq")
                || md.to_lowercase().contains("twice"),
            "missing no-stacking warning for {}",
            profile.id
        );

        // Exact paths for Linux targets and dropped-delay warning where unsupported.
        match profile.format {
            FormatId::Pipewire => assert!(md.contains("~/.config/pipewire/pipewire.conf.d/")),
            FormatId::Easyeffects => assert!(md.contains("**Import**"), "{md}"),
            FormatId::EqualizerApo => assert!(md.contains("EqualizerAPO")),
            FormatId::Camilladsp => assert!(md.contains("camilladsp")),
            FormatId::Convolver => {
                for place in [
                    "**Impulses** -> **Import**",
                    "~/.config/pipewire/pipewire.conf.d/",
                    "EqualizerAPO",
                    "CamillaDSP",
                    "never on the master bus",
                ] {
                    assert!(md.contains(place), "convolver steps lack {place}: {md}");
                }
            }
            FormatId::SoundSource => assert!(md.contains("SoundSource"), "{md}"),
            FormatId::GenericPeq | FormatId::GraphicEq => {
                assert!(
                    md.to_lowercase().contains("delay"),
                    "should warn about unsupported delay for {}",
                    profile.id
                );
            }
        }
        cleanup_dir(&out);
    }
}

#[test]
fn verify_detects_tampered_export() {
    let profile = find_profile("equalizer-apo");
    let corr = sample_per_channel_correction();
    let out = temp_dir("tamper");
    let paths = export(&corr, &profile, &out).expect("export");
    let cfg = out.join("Flatfield – for Equalizer APO.txt");
    let original = fs::read_to_string(&cfg).unwrap();
    let tampered = original.replacen("-5.40", "-2.40", 1);
    assert_ne!(original, tampered);
    fs::write(&cfg, tampered).unwrap();

    let report = verify(&corr, &profile, &paths).expect("verify parses tampered file");
    assert!(!report.passed, "tampered export must fail round-trip check");
    assert!(
        report.max_error_db > 2.5,
        "expected ~3 dB error, got {}",
        report.max_error_db
    );
    cleanup_dir(&out);
}

fn empty_global_correction() -> Correction {
    Correction {
        mode: ChannelMode::Global,
        preamp_db: -3.5,
        shared: vec![
            FilterSpec::Peaking {
                f0: 420.0,
                q: 2.5,
                gain_db: -4.2,
            },
            FilterSpec::HighShelf {
                f0: 10000.0,
                q: 0.707,
                gain_db: -1.5,
            },
        ],
        channels: vec![],
    }
}

fn no_trim_per_channel() -> Correction {
    let mut c = sample_per_channel_correction();
    for ch in &mut c.channels {
        ch.gain_db = 0.0;
    }
    c
}

#[test]
fn fix1_camilladsp_s32_le_and_v4_sheet() {
    let profile = find_profile("camilladsp");
    let out = temp_dir("fix1-cdsp");
    let corr = sample_global_correction();
    let paths = export(&corr, &profile, &out).expect("export");
    let yml = fs::read_to_string(out.join("Flatfield – for CamillaDSP.yml")).unwrap();
    assert!(
        !yml.contains("format:"),
        "the sample format is left to CamillaDSP: {yml}"
    );
    let md = instructions(&corr, &profile, &paths);
    assert!(md.contains("CamillaDSP v4 or newer"), "{md}");
    cleanup_dir(&out);
}

#[test]
fn fix2_pipewire_always_explicit_inputs_outputs() {
    let profile = find_profile("pipewire");
    for corr in [sample_global_correction(), sample_per_channel_correction()] {
        let out = temp_dir("fix2-pw");
        let paths = export(&corr, &profile, &out).expect("export");
        let conf = fs::read_to_string(out.join("Flatfield – for PipeWire.conf")).unwrap();
        let inputs_line = conf
            .lines()
            .find(|l| l.contains("inputs ="))
            .expect("inputs line");
        let outputs_line = conf
            .lines()
            .find(|l| l.contains("outputs ="))
            .expect("outputs line");
        assert_eq!(inputs_line.matches('"').count() / 2, 2, "{inputs_line}");
        assert_eq!(outputs_line.matches('"').count() / 2, 2, "{outputs_line}");
        assert!(conf.contains("audio.channels = 2"), "{conf}");
        let _ = paths;
        cleanup_dir(&out);
    }
}

#[test]
fn fix3_verify_fails_on_tampered_delay() {
    let profile = find_profile("equalizer-apo");
    let corr = sample_per_channel_correction();
    let out = temp_dir("fix3-tamper-delay");
    let paths = export(&corr, &profile, &out).expect("export");
    let cfg = out.join("Flatfield – for Equalizer APO.txt");
    let original = fs::read_to_string(&cfg).unwrap();
    assert!(original.contains("Delay: 0.625 ms"), "{original}");
    fs::write(
        &cfg,
        original.replacen("Delay: 0.625 ms", "Delay: 2.625 ms", 1),
    )
    .unwrap();
    let report = verify(&corr, &profile, &paths).expect("verify parses");
    assert!(!report.passed, "tampered delay must fail: {report:?}");
    assert!(
        report
            .channels
            .iter()
            .any(|c| c.delay_error_ms.unwrap_or(0.0) > 0.001)
    );
    cleanup_dir(&out);
}

#[test]
fn fix4_global_empty_channels_expands_to_stereo() {
    let corr = empty_global_correction();
    // PipeWire
    let profile = find_profile("pipewire");
    let out = temp_dir("fix4-pw");
    let paths = export(&corr, &profile, &out).expect("pipewire export");
    let conf = fs::read_to_string(out.join("Flatfield – for PipeWire.conf")).unwrap();
    assert!(conf.contains("audio.channels = 2"), "{conf}");
    assert!(!conf.contains("AUX0"), "must not invent AUX0: {conf}");
    assert!(conf.contains("FL") && conf.contains("FR"), "{conf}");
    assert!(verify(&corr, &profile, &paths).expect("verify").passed);
    cleanup_dir(&out);
    // CamillaDSP
    let profile = find_profile("camilladsp");
    let out = temp_dir("fix4-cdsp");
    let paths = export(&corr, &profile, &out).expect("camilladsp export");
    let yml = fs::read_to_string(out.join("Flatfield – for CamillaDSP.yml")).unwrap();
    assert_eq!(yml.matches("channels: 2").count(), 2, "{yml}");
    assert!(verify(&corr, &profile, &paths).expect("verify").passed);
    cleanup_dir(&out);
}

#[test]
fn fix5_equalizer_apo_file_and_include_sheet() {
    let profile = find_profile("equalizer-apo");
    let corr = sample_global_correction();
    let out = temp_dir("fix5-apo");
    let paths = export(&corr, &profile, &out).expect("export");
    assert!(
        out.join("Flatfield – for Equalizer APO.txt").exists(),
        "must write the Equalizer APO file: {paths:?}"
    );
    assert!(!out.join("config.txt").exists());
    let md = instructions(&corr, &profile, &paths);
    assert!(
        md.contains("C:\\Program Files\\EqualizerAPO\\config\\"),
        "{md}"
    );
    assert!(
        md.contains("Include: Flatfield – for Equalizer APO.txt"),
        "{md}"
    );
    assert!(md.contains("Equalizer APO 1.2.1 or newer"), "{md}");
    cleanup_dir(&out);
}

#[test]
fn fix6_latency_lines_are_per_format_and_honest() {
    let corr = sample_per_channel_correction();
    for profile in builtin_profiles() {
        // SoundSource takes one EQ for both speakers, not per-speaker corrections; its own
        // tests (tests/soundsource_format.rs) cover it.
        if profile.takes_one_eq_only() {
            continue;
        }
        // EasyEffects uses the no-trim variant, which also has a delay.
        let c = if profile.id == "easyeffects" {
            no_trim_per_channel()
        } else {
            corr.clone()
        };
        let out = temp_dir(&format!("fix6-{}", profile.id));
        let paths = export(&c, &profile, &out).expect("export");
        let md = instructions(&c, &profile, &paths);
        let line = md
            .lines()
            .find(|l| l.to_lowercase().contains("latency"))
            .expect("latency line");
        match profile.id.as_str() {
            "camilladsp" => {
                assert!(line.contains("21 ms"), "{line}");
                assert!(line.contains("1024"), "{line}");
            }
            "pipewire" | "easyeffects" => {
                assert!(line.contains("a few milliseconds"), "{line}");
                assert!(line.contains("no delay"), "{line}");
            }
            _ => {
                assert!(
                    line.contains("no delay") || line.contains("adds none"),
                    "{line}"
                );
            }
        }
        cleanup_dir(&out);
    }
}

#[test]
fn fix8_easyeffects_delay_keys_and_separate_levels() {
    let profile = find_profile("easyeffects");
    // Delay-only (no trim) exports without wet/dry/invert keys, keeps time-*.
    let corr = no_trim_per_channel();
    let out = temp_dir("fix8-ee");
    let paths = export(&corr, &profile, &out).expect("export");
    let json = fs::read_to_string(out.join("Flatfield.json")).unwrap();
    assert!(!json.contains("wet-"), "{json}");
    assert!(!json.contains("dry-"), "{json}");
    assert!(!json.contains("invert-phase"), "{json}");
    assert!(json.contains("time-r"), "{json}");
    assert!(verify(&corr, &profile, &paths).expect("verify").passed);
    cleanup_dir(&out);
    // The sheet leads with EasyEffects' own Import button, which needs no folder.
    let md = instructions(&corr, &profile, &paths);
    assert!(md.contains("click the **Import** button"), "{md}");
    assert!(!md.contains("easyeffects/output"), "{md}");
    // Per-channel level saves and round-trips (details in easyeffects_lr.rs).
    let corr = sample_per_channel_correction();
    let out2 = temp_dir("fix8-ee-levels");
    let paths = export(&corr, &profile, &out2).expect("separate levels export");
    assert!(verify(&corr, &profile, &paths).expect("verify").passed);
    cleanup_dir(&out2);
}

#[test]
fn fix9_profile_comment_nits() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("profiles");
    let generic = fs::read_to_string(dir.join("generic-peq.toml")).unwrap();
    assert!(
        generic.contains("-120") && generic.contains("+30"),
        "{generic}"
    );
    assert!(
        generic.to_lowercase().contains("conservative subset"),
        "{generic}"
    );
    let ee = fs::read_to_string(dir.join("easyeffects.toml")).unwrap();
    assert!(
        !ee.contains("-36..+36"),
        "must not claim LSP gain range: {ee}"
    );
    assert!(
        !ee.contains("0.01..100"),
        "must not claim LSP Q range: {ee}"
    );
}

#[test]
fn round_trip_global_residual_and_global_with_trim_delay() {
    let global_residual = Correction {
        mode: ChannelMode::GlobalResidual,
        preamp_db: -4.0,
        shared: vec![
            FilterSpec::LowShelf {
                f0: 95.0,
                q: 0.707,
                gain_db: 2.0,
            },
            FilterSpec::HighShelf {
                f0: 8000.0,
                q: 0.707,
                gain_db: -1.5,
            },
        ],
        channels: vec![
            ChannelCorrection {
                name: "Left".into(),
                gain_db: 0.0,
                delay_ms: 0.0,
                filters: vec![FilterSpec::Peaking {
                    f0: 180.0,
                    q: 3.0,
                    gain_db: -3.5,
                }],
            },
            ChannelCorrection {
                name: "Right".into(),
                gain_db: -1.25,
                delay_ms: 0.45,
                filters: vec![FilterSpec::Peaking {
                    f0: 210.0,
                    q: 2.8,
                    gain_db: -2.75,
                }],
            },
        ],
    };

    let global_with_trim = Correction {
        mode: ChannelMode::Global,
        preamp_db: -3.25,
        shared: vec![FilterSpec::Peaking {
            f0: 500.0,
            q: 2.0,
            gain_db: -3.0,
        }],
        channels: vec![
            ChannelCorrection {
                name: "Left".into(),
                gain_db: 0.0,
                delay_ms: 0.0,
                filters: vec![],
            },
            ChannelCorrection {
                name: "Right".into(),
                gain_db: -1.0,
                delay_ms: 0.35,
                filters: vec![],
            },
        ],
    };

    for (label, corr) in [
        ("global-residual", global_residual),
        ("global-trim", global_with_trim),
    ] {
        for profile in builtin_profiles() {
            // SoundSource takes one EQ for both speakers, not per-speaker corrections; its own
            // tests (tests/soundsource_format.rs) cover it.
            if profile.takes_one_eq_only() {
                continue;
            }
            let out = temp_dir(&format!("{label}-{}", profile.id));
            let paths = export(&corr, &profile, &out).expect("export");
            let report = verify(&corr, &profile, &paths).expect("verify");
            assert!(
                report.passed && report.max_error_db <= ROUND_TRIP_TOLERANCE_DB,
                "{label} failed for {}: {report:?}",
                profile.id
            );
            if profile.constraints.delay {
                for ch in &report.channels {
                    // Convolver files hold delays in whole samples: within half a
                    // sample at their lowest rate (44.1 kHz).
                    let tol = if profile.format == FormatId::Convolver {
                        0.5 / 44.1
                    } else {
                        0.001
                    };
                    assert!(
                        ch.delay_error_ms.expect("delay checked") <= tol,
                        "{label} delay mismatch for {}: {ch:?}",
                        profile.id
                    );
                }
            }
            cleanup_dir(&out);
        }
    }
}

/// House curves: several named corrections (one per curve) in one folder per app. Each
/// name gets its own files, every file passes its own round-trip check, PipeWire gets
/// one output device per curve, EasyEffects one preset per curve,
/// and the steps name the curve's own files.
#[test]
fn named_exports_sit_side_by_side_and_each_round_trips() {
    let names = ["Laptop", "Flat", "Harman room", "B&K", "Gentle tilt"];
    for corr in [
        sample_per_channel_correction(),
        sample_global_correction(),
        sample_linked_hf_correction(),
    ] {
        for profile in builtin_profiles() {
            // SoundSource takes one EQ for both speakers, not per-speaker corrections; its own
            // tests (tests/soundsource_format.rs) cover it.
            if profile.takes_one_eq_only() {
                continue;
            }
            let out = temp_dir(&format!("named-{}", profile.id));
            let mut all: Vec<PathBuf> = Vec::new();
            for name in names {
                let full = flatfield_export::export_name("Framework 13", name);
                let paths = flatfield_export::export_named(&corr, &profile, &out, Some(&full))
                    .unwrap_or_else(|e| panic!("{} {name}: {e}", profile.id));
                for p in &paths {
                    assert!(
                        !all.contains(p),
                        "{}: {name} overwrote {}",
                        profile.id,
                        p.display()
                    );
                }
                let report = verify(&corr, &profile, &paths)
                    .unwrap_or_else(|e| panic!("verify {} {name}: {e}", profile.id));
                assert!(report.passed, "{} {name}: {report:?}", profile.id);
                let steps =
                    flatfield_export::instructions_named(&corr, &profile, &paths, Some(&full));
                let first = paths[0].file_name().unwrap().to_string_lossy().to_string();
                match profile.format {
                    FormatId::Pipewire => {
                        let text = fs::read_to_string(&paths[0]).unwrap();
                        assert!(text.contains(&format!("node.description = \"{full}\"")));
                        assert!(steps.contains(&format!("**{full}**")));
                        assert!(!text.contains("\"flatfield_eq_input\""), "{name}");
                    }
                    FormatId::Easyeffects => {
                        assert_eq!(first, format!("{full}.json"));
                        assert!(steps.contains(&format!("`{full}`")));
                    }
                    FormatId::EqualizerApo => {
                        assert!(steps.contains(&format!("`Include: {first}`")), "{steps}");
                    }
                    _ => {}
                }
                all.extend(paths);
            }
            // PipeWire: every curve's sink has its own node names.
            if profile.format == FormatId::Pipewire {
                let mut nodes: Vec<String> = all
                    .iter()
                    .flat_map(|p| {
                        fs::read_to_string(p)
                            .unwrap()
                            .lines()
                            .filter(|l| l.contains("node.name = \"flatfield_eq_"))
                            .map(str::to_string)
                            .collect::<Vec<_>>()
                    })
                    .collect();
                let n = nodes.len();
                nodes.sort();
                nodes.dedup();
                assert_eq!(nodes.len(), n, "duplicate PipeWire node names");
            }
            cleanup_dir(&out);
        }
    }
}

/// B6: Multi-channel named export where one channel name ("Left") is a suffix of
/// another ("Rear Left") must match each channel's exact file during verify.
#[test]
fn named_export_verifies_when_channel_name_is_suffix_of_another() {
    let make_corr = |order: [&str; 3]| {
        let channel = |name: &str| {
            let (f0, gain_db) = match name {
                "Rear Left" => (200.0, 3.0),
                "Left" => (1_000.0, -4.0),
                "Right" => (4_000.0, 2.0),
                _ => unreachable!(),
            };
            ChannelCorrection {
                name: name.into(),
                gain_db: 0.0,
                delay_ms: 0.0,
                filters: vec![FilterSpec::Peaking {
                    f0,
                    q: 2.0,
                    gain_db,
                }],
            }
        };
        Correction {
            mode: ChannelMode::PerChannel,
            preamp_db: -3.5,
            shared: vec![],
            channels: order.into_iter().map(channel).collect(),
        }
    };

    for (tag, order) in [
        ("rear-first", ["Rear Left", "Left", "Right"]),
        ("left-first", ["Left", "Rear Left", "Right"]),
    ] {
        let corr = make_corr(order);
        for profile_id in ["generic-peq", "graphic-eq"] {
            let profile = find_profile(profile_id);
            let out = temp_dir(&format!("b6-{tag}-{profile_id}"));
            let paths = flatfield_export::export_named(&corr, &profile, &out, Some("Harman room"))
                .expect("export_named");
            let report = verify(&corr, &profile, &paths)
                .unwrap_or_else(|e| panic!("{tag} {profile_id} verify failed to parse: {e}"));
            assert!(
                report.passed && report.max_error_db <= ROUND_TRIP_TOLERANCE_DB,
                "{tag} {profile_id} round-trip mismatch (suffix collision): {report:?}"
            );
            cleanup_dir(&out);
        }
    }
}

/// SOLVER-3: the gain a format without a limiter writes keeps the filters as written
/// under full scale at every rate a host may compute them at (a convolver or GraphicEQ
/// file at its own), DC to Nyquist. A treble peak a host at 96 kHz plays wider than at
/// 48 kHz (example speaker 398: +3.2 dB over full scale) and a bass shelf are the case.
#[test]
fn written_gain_holds_full_scale_at_every_rate() {
    use flatfield_dsp::optimize::PLAYBACK_RATES;
    let correction = Correction {
        mode: ChannelMode::PerChannel,
        preamp_db: 0.0,
        shared: vec![],
        channels: ["Left", "Right"]
            .iter()
            .map(|name| ChannelCorrection {
                name: (*name).into(),
                gain_db: 0.0,
                delay_ms: 0.0,
                filters: vec![
                    FilterSpec::Peaking {
                        f0: 16_713.0,
                        q: 2.0,
                        gain_db: 6.0,
                    },
                    FilterSpec::Peaking {
                        f0: 19_000.0,
                        q: 3.0,
                        gain_db: 4.0,
                    },
                    FilterSpec::LowShelf {
                        f0: 30.0,
                        q: 0.707,
                        gain_db: 3.0,
                    },
                ],
            })
            .collect(),
    };
    for profile in builtin_profiles()
        .into_iter()
        .filter(|p| !flatfield_export::has_limiter(p.format))
    {
        let written = flatfield_export::quantize_correction(
            &flatfield_export::with_output_gain(&correction, &profile, &[], None),
            &profile.constraints,
        );
        let rates = match profile.format {
            FormatId::Convolver | FormatId::GraphicEq => vec![profile.constraints.sample_rate],
            _ => PLAYBACK_RATES.to_vec(),
        };
        for fs in rates {
            let mut probe = vec![0.0];
            probe.extend(flatfield_dsp::response::log_grid(1.0, 0.4999 * fs, 384));
            let peak = (0..written.channels.len())
                .flat_map(|ch| written.response_db(ch, fs, &probe))
                .fold(f64::NEG_INFINITY, f64::max);
            eprintln!(
                "{} at {fs} Hz: gain {:.2} dB, peak {peak:+.3} dB",
                profile.id, written.preamp_db
            );
            assert!(
                peak <= 0.0,
                "{} at {fs} Hz peaks at {peak:+.3} dB",
                profile.id
            );
        }
    }
}

/// EXPORTS-2: PipeWire 1.6's `bq_*` filters silently clamp Q to 10 and gain to +20 dB
/// (measured on a real filter-chain: Q 18 played as 10, +23 dB as +20), so its profile
/// never lets the solver write past them.
#[test]
fn pipewire_profile_stays_inside_what_pipewire_plays() {
    // The convolver files are made from the same correction as PipeWire's.
    for p in builtin_profiles()
        .into_iter()
        .filter(|p| matches!(p.format, FormatId::Pipewire | FormatId::Convolver))
    {
        assert!(
            p.constraints.q_max <= 10.0,
            "{} q_max {}",
            p.id,
            p.constraints.q_max
        );
        assert!(
            p.constraints.gain_max_db <= 20.0,
            "{} gain_max_db {}",
            p.id,
            p.constraints.gain_max_db
        );
    }
}

#[test]
fn quantize_and_instructions_clamp_negative_channel_delay() {
    let profile = builtin_profiles()
        .into_iter()
        .find(|p| p.format == FormatId::Pipewire)
        .unwrap();
    let corr = Correction {
        mode: ChannelMode::PerChannel,
        preamp_db: -1.0,
        shared: vec![],
        channels: vec![
            ChannelCorrection {
                name: "Left".into(),
                gain_db: 0.0,
                delay_ms: -0.25,
                filters: vec![],
            },
            ChannelCorrection {
                name: "Right".into(),
                gain_db: 0.0,
                delay_ms: 1.25,
                filters: vec![],
            },
        ],
    };
    let q = flatfield_export::quantize_correction(&corr, &profile.constraints);
    assert_eq!(q.channels[0].delay_ms, 0.0);
    assert_eq!(q.channels[1].delay_ms, 1.25);
}

#[test]
fn convolver_wav_and_irs_names_use_khz_labels() {
    let profile = builtin_profiles()
        .into_iter()
        .find(|p| p.format == FormatId::Convolver)
        .unwrap();
    let dir = std::env::temp_dir().join(format!("ff-conv-names-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let corr = Correction {
        mode: ChannelMode::Global,
        preamp_db: -2.0,
        shared: vec![FilterSpec::Peaking {
            f0: 500.0,
            q: 1.0,
            gain_db: 2.0,
        }],
        channels: vec![
            ChannelCorrection {
                name: "Left".into(),
                gain_db: 0.0,
                delay_ms: 0.0,
                filters: vec![],
            },
            ChannelCorrection {
                name: "Right".into(),
                gain_db: 0.0,
                delay_ms: 0.0,
                filters: vec![],
            },
        ],
    };
    let paths = flatfield_export::export_named(&corr, &profile, &dir, Some("Laptop")).unwrap();
    let names: Vec<String> = paths
        .iter()
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect();
    for expected in [
        "Laptop – 48 kHz.wav",
        "Laptop – 44.1 kHz.wav",
        "Laptop – 48 kHz, low CPU.wav",
        "Laptop – 44.1 kHz, low CPU.wav",
        "Laptop – 48 kHz, for EasyEffects.irs",
    ] {
        assert!(
            names.contains(&expected.to_string()),
            "missing {expected} in {names:?}"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn graphic_eq_read_back_interpolates_log_frequency() {
    let profile = builtin_profiles()
        .into_iter()
        .find(|p| p.format == FormatId::GraphicEq)
        .unwrap();
    let dir = std::env::temp_dir().join(format!("ff-geq-log-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("Test – same EQ both speakers, GraphicEQ.txt");
    fs::write(&file, "GraphicEQ: 100 0; 400 12\n").unwrap();
    let resp = flatfield_export::read_back_response_db(
        &profile,
        &[file],
        &["Left".into(), "Right".into()],
        &[200.0],
    )
    .unwrap();
    assert!((resp[0][0] - 6.0).abs() < 1e-9, "got {} dB", resp[0][0]);
    let _ = fs::remove_dir_all(&dir);
}
