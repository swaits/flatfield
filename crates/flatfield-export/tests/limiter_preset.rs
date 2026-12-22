//! The one EasyEffects preset per sound: where its high-pass goes for speakers of
//! different reach, what the preset holds, and the one output gain every format is
//! written at.

use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Correction};
use flatfield_export::{
    FormatId, builtin_profiles, export_preset, has_high_pass, has_limiter, high_pass_for,
    high_pass_specs, limiting, output_gain, read_back_response_db, read_limiting,
    verify_with_high_pass, with_output_gain,
};

fn cut_db(hp: f64, f: f64) -> f64 {
    -20.0
        * Cascade::from_specs(&high_pass_specs(hp), 48_000.0)
            .response(f)
            .norm()
            .log10()
}

fn correction() -> Correction {
    let ch = |name: &str, gain_db: f64, f0: f64| ChannelCorrection {
        name: name.into(),
        gain_db,
        delay_ms: 0.0,
        filters: vec![
            FilterSpec::Peaking {
                f0,
                q: 2.0,
                gain_db: 5.99,
            },
            FilterSpec::Peaking {
                f0: 3_000.0,
                q: 1.0,
                gain_db: -4.0,
            },
        ],
    };
    Correction {
        mode: ChannelMode::PerChannel,
        preamp_db: -6.49,
        shared: vec![],
        channels: vec![ch("Left", 0.0, 500.0), ch("Right", -1.25, 600.0)],
    }
}

/// A cheap laptop speaker (low end about 450 Hz) gets a high-pass well below it.
#[test]
fn cheap_laptop_gets_a_high_pass() {
    let hp = high_pass_for(&[450.0, 470.0]).expect("a high-pass");
    assert!(hp < 450.0 / 2.0, "{hp}");
    assert!(cut_db(hp, 450.0) <= 0.1, "{}", cut_db(hp, 450.0));
    assert!(
        cut_db(hp, 50.0) > 20.0,
        "it does cut what the speaker cannot play"
    );
}

/// A good laptop (low end about 120 Hz) gets one only far below 120 Hz, and nothing from
/// 120 Hz up changes by more than 0.1 dB.
#[test]
fn good_laptop_keeps_its_bass() {
    let hp = high_pass_for(&[120.0, 125.0]).expect("a high-pass");
    assert!(hp <= 120.0 / 2.0, "{hp} Hz is not far below 120 Hz");
    for f in [120.0, 150.0, 200.0, 1_000.0, 10_000.0] {
        assert!(cut_db(hp, f) <= 0.1, "{f} Hz cut {} dB", cut_db(hp, f));
    }
}

/// A full-range speaker (low end at or below 50 Hz) gets no high-pass at all.
#[test]
fn full_range_speaker_gets_none() {
    assert_eq!(high_pass_for(&[45.0, 48.0]), None);
    assert_eq!(high_pass_for(&[50.0]), None);
    assert_eq!(
        high_pass_for(&[30.0, 200.0]),
        None,
        "the lowest speaker decides"
    );
    assert_eq!(high_pass_for(&[]), None, "no measured low end: none");
}

/// The preset holds the equalizer, then the high-pass, then the limiter last (−1 dB,
/// the fixed 5 ms attack = lookahead, stereo-linked, true-peak oversampling, no threshold
/// boost), and no Loudness. Written at the sound's output gain, the limiter adds nothing;
/// written at any other preamp, the limiter's input gain brings it to the output gain.
#[test]
fn preset_holds_eq_high_pass_then_limiter() {
    let profile = builtin_profiles()
        .into_iter()
        .find(|p| p.format == FormatId::Easyeffects)
        .unwrap();
    let dir = std::env::temp_dir().join(format!("flatfield-lim-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let low_ends = [180.0, 200.0];
    let raw = correction();
    let gain = output_gain(&raw, &low_ends, None);
    println!(
        "output gain {:+.2} dB with the limiter (stopped by {}), {:+.2} dB without; ΔV \
         {:+.2} / {:+.2} LU",
        gain.limited_db,
        gain.limited_by,
        gain.unlimited_db,
        gain.delta_v.sound_lu,
        gain.unlimited_delta_v.sound_lu
    );
    // Golden: this correction's gains.
    assert!(
        (gain.limited_db - GOLDEN.0).abs() < 1e-9 && (gain.unlimited_db - GOLDEN.1).abs() < 1e-9,
        "the gains changed: {} / {}",
        gain.limited_db,
        gain.unlimited_db
    );
    for p in &gain.programs {
        assert!(p.work.within_rule(), "{:?}", p.work);
        assert!(
            p.true_peak_db < 0.0 && p.unlimited_true_peak_db < 0.0,
            "{p:?}"
        );
    }
    let corr = with_output_gain(&raw, &profile, &low_ends, None);
    assert!(
        corr.preamp_db <= gain.limited_db + 1e-9 && gain.limited_db - corr.preamp_db < 0.1,
        "{} for {}",
        corr.preamp_db,
        gain.limited_db
    );
    assert_eq!(
        output_gain(&corr, &low_ends, None),
        gain,
        "the gain does not depend on the preamp it replaces"
    );
    let files =
        export_preset(&corr, &profile, &dir, Some("Laptop"), &low_ends, None).expect("export");
    assert_eq!(files.len(), 1, "one preset per sound: {files:?}");
    assert_eq!(
        files[0].file_name().unwrap().to_string_lossy(),
        "Laptop.json"
    );
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&files[0]).unwrap()).unwrap();
    let out = &v["output"];
    assert_eq!(
        out["plugins_order"],
        serde_json::json!(["equalizer#0", "filter#0", "limiter#0"])
    );
    let l = &out["limiter#0"];
    assert_eq!(l["threshold"], -1.0);
    assert_eq!(
        (l["attack"].as_f64(), l["lookahead"].as_f64()),
        (Some(5.0), Some(5.0))
    );
    // LSP runs at most twice the lookahead; the file says what runs.
    assert_eq!(l["release"], 10.0);
    assert!(l["release"].as_f64() <= Some(2.0 * l["lookahead"].as_f64().unwrap()));
    assert_eq!(l["stereo-link"], 100.0);
    assert_eq!(l["oversampling"], "True Peak/24 bit");
    assert_eq!(l["gain-boost"], false);
    assert_eq!(
        l["input-gain"], 0.0,
        "the equalizer's preamp is the one knob"
    );
    assert_eq!(out["filter#0"]["type"], "High-pass");
    assert_eq!(out["filter#0"]["slope"], "x2");
    assert!(!v.to_string().contains("loudness"));
    let settings = read_limiting(&files[0]).unwrap().unwrap();
    assert_eq!(settings, limiting(&corr, &profile, &low_ends, None));
    assert_eq!(settings.high_pass_hz, high_pass_for(&[180.0]));
    // Given any other preamp, the level into the limiter is still the output gain.
    let other = export_preset(&raw, &profile, &dir, Some("Raw"), &low_ends, None).unwrap();
    let v = read_limiting(&other[0]).unwrap().expect("a limiter");
    assert!(
        (raw.preamp_db + v.input_gain_db - gain.limited_db).abs() < 0.006,
        "{v:?}"
    );
    // Without a measured low end the one preset still carries the limiter, and no
    // high-pass.
    let plain = flatfield_export::export_named(&raw, &profile, &dir, Some("Laptop")).unwrap();
    let v = read_limiting(&plain[0]).unwrap().expect("a limiter");
    assert_eq!(v.high_pass_hz, None);
    // Every other format is written at the gain that needs no limiter; the convolver
    // files' EasyEffects preset carries the limiter (no duplicate filter#0, since the
    // .irs impulse already carries the 24 dB/oct high-pass) and takes up the difference;
    // no other app gets a limiter.
    for p in builtin_profiles()
        .iter()
        .filter(|p| p.format != FormatId::Easyeffects)
        // One EQ for both speakers (SoundSource) takes no per-speaker correction; its own
        // tests (tests/soundsource_format.rs) cover it.
        .filter(|p| !p.takes_one_eq_only())
    {
        assert!(!has_limiter(p.format));
        let corr = with_output_gain(&raw, p, &[180.0], None);
        let gain = output_gain(&raw, &[180.0], None);
        assert!(
            corr.preamp_db <= gain.unlimited_db + 1e-9 && gain.unlimited_db - corr.preamp_db < 0.1,
            "{}: {} for {}",
            p.id,
            corr.preamp_db,
            gain.unlimited_db
        );
        let files = export_preset(&corr, p, &dir, Some("Laptop"), &[180.0], None).unwrap();
        let presets: Vec<_> = files
            .iter()
            .filter(|f| f.extension().is_some_and(|e| e == "json"))
            .collect();
        if p.format == FormatId::Convolver {
            assert_eq!(presets.len(), 1, "{files:?}");
            let v = read_limiting(presets[0]).unwrap().expect("a limiter");
            let mut want = limiting(&corr, p, &[180.0], None);
            want.high_pass_hz = None;
            assert_eq!(v, want);
            assert!(
                has_high_pass(FormatId::Convolver, &files),
                "convolver .irs/.wav must carry the high-pass"
            );
            assert!(
                (corr.preamp_db + v.input_gain_db - gain.limited_db).abs() < 0.006,
                "{v:?}"
            );
        } else {
            for f in presets {
                assert_eq!(read_limiting(f).ok().flatten(), None, "{}", p.id);
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Clean full-range speakers (low end at or below 50 Hz, or no out-of-band evidence)
/// with a negative preamp get NO high-pass in ANY exported format.
#[test]
fn clean_full_range_with_negative_preamp_gets_no_high_pass_in_any_format() {
    let dir = std::env::temp_dir().join(format!("flatfield-hp-clean-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let raw = correction();
    assert!(raw.preamp_db < -5.0, "negative preamp");
    let names = vec!["Left".to_string(), "Right".to_string()];
    let probe_freqs = [20.0, 25.0, 35.0, 50.0, 1_000.0];
    for low_ends in [&[][..], &[40.0, 45.0][..]] {
        assert_eq!(high_pass_for(low_ends), None);
        for profile in builtin_profiles() {
            // SoundSource takes one EQ for both speakers, not per-speaker corrections; its own
            // tests (tests/soundsource_format.rs) cover it.
            if profile.takes_one_eq_only() {
                continue;
            }
            let sub = dir.join(format!("{}-{}", profile.id, low_ends.len()));
            let corr = with_output_gain(&raw, &profile, low_ends, None);
            assert!(corr.preamp_db < -3.0, "{}: negative preamp", profile.id);
            let files =
                export_preset(&corr, &profile, &sub, Some("FullRange"), low_ends, None).unwrap();
            let report = verify_with_high_pass(&corr, &profile, &files, low_ends).unwrap();
            assert!(report.passed, "{}: {report:?}", profile.id);
            assert!(
                !has_high_pass(profile.format, &files),
                "{}: unexpected high-pass",
                profile.id
            );
            let back = read_back_response_db(&profile, &files, &names, &probe_freqs).unwrap();
            let expected = corr.response_db(0, 48_000.0, &probe_freqs);
            for (f, (&got, &want)) in probe_freqs.iter().zip(back[0].iter().zip(&expected)) {
                assert!(
                    (got - want).abs() < 0.06,
                    "{} at {f} Hz: got {got:.3} dB, want {want:.3} dB",
                    profile.id
                );
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A band-limited speaker with evidenced out-of-band low end gets the same steep
/// 4th-order Butterworth (24 dB/oct) high-pass in EVERY exported format (EasyEffects,
/// PipeWire, CamillaDSP, Convolver .wav/.irs, Equalizer APO, Generic PEQ, Graphic EQ),
/// passes round-trip verification, leaves the playable passband untouched, and rolls off
/// at ~24 dB/oct below the corner in every file.
#[test]
fn band_limited_speaker_gets_24db_oct_high_pass_in_every_format() {
    let dir = std::env::temp_dir().join(format!("flatfield-hp-all-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let raw = correction();
    let low_ends = [220.0, 240.0];
    let hp = high_pass_for(&low_ends).expect("high-pass corner");
    assert!((hp - 100.0).abs() < 0.2, "corner {hp} Hz");
    let names = vec!["Left".to_string(), "Right".to_string()];
    // Measure slope over one full octave below the corner (hp/2 -> hp/4: 50 Hz -> 25 Hz),
    // and check passband flatness at and above the playable edge (220 Hz, 500 Hz, 1 kHz).
    let f_hi = hp / 2.0;
    let f_lo = hp / 4.0;
    let check_freqs = [f_lo, f_hi, hp, 220.0, 500.0, 1_000.0];

    for profile in builtin_profiles() {
        // SoundSource takes one EQ for both speakers, not per-speaker corrections; its own
        // tests (tests/soundsource_format.rs) cover it.
        if profile.takes_one_eq_only() {
            continue;
        }
        let sub = dir.join(&profile.id);
        let corr = with_output_gain(&raw, &profile, &low_ends, None);
        let files =
            export_preset(&corr, &profile, &sub, Some("BandLimited"), &low_ends, None).unwrap();
        let report = verify_with_high_pass(&corr, &profile, &files, &low_ends).unwrap();
        assert!(
            report.passed,
            "{}: round-trip failed (max_err={:.4} dB)",
            profile.id, report.max_error_db
        );
        if profile.format != FormatId::GraphicEq {
            assert!(
                has_high_pass(profile.format, &files),
                "{}: missing high-pass",
                profile.id
            );
        }
        let back = read_back_response_db(&profile, &files, &names, &check_freqs).unwrap();
        let eq_ref = corr.response_db(0, 48_000.0, &check_freqs);
        // Subtract the EQ's own response so we measure the pure high-pass roll-off.
        let hp_only: Vec<f64> = back[0].iter().zip(&eq_ref).map(|(g, e)| g - e).collect();
        let slope_db_per_oct = hp_only[1] - hp_only[0]; // (hp/2) - (hp/4)
        let edge_cut_db = -hp_only[3]; // at 220 Hz
        println!(
            "REACH {}: corner={hp:.1} Hz, cut@edge(220Hz)={edge_cut_db:.4} dB, \
             at hp={:.2} dB, at hp/2={:.2} dB, at hp/4={:.2} dB, slope={slope_db_per_oct:.2} dB/oct, \
             round-trip={:.4} dB",
            profile.id, hp_only[2], hp_only[1], hp_only[0], report.max_error_db
        );
        assert!(
            edge_cut_db <= 0.05,
            "{}: passband cut at edge {edge_cut_db:.3} dB > 0.05 dB",
            profile.id
        );
        assert!(
            (23.5..=24.6).contains(&slope_db_per_oct),
            "{}: slope {slope_db_per_oct:.2} dB/oct (want ~24 dB/oct)",
            profile.id
        );
        if profile.format == FormatId::Convolver {
            // Also verify the .irs file directly!
            let irs = files
                .iter()
                .find(|p| p.extension().is_some_and(|e| e == "irs"))
                .expect(".irs file written");
            let (rate, chans) = flatfield_export::fir::read_wav(irs).unwrap();
            let irs_resp =
                flatfield_export::fir::response_db(&chans[0], f64::from(rate), &check_freqs);
            let irs_hp: Vec<f64> = irs_resp.iter().zip(&eq_ref).map(|(g, e)| g - e).collect();
            let irs_slope = irs_hp[1] - irs_hp[0];
            println!(
                "REACH convolver (.irs): corner={hp:.1} Hz, cut@edge={:.4} dB, \
                 at hp={:.2} dB, at hp/2={:.2} dB, at hp/4={:.2} dB, slope={irs_slope:.2} dB/oct",
                -irs_hp[3], irs_hp[2], irs_hp[1], irs_hp[0]
            );
            assert!(
                (23.5..=24.6).contains(&irs_slope),
                ".irs slope {irs_slope:.2} dB/oct"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// (with the limiter, without), dB.
const GOLDEN: (f64, f64) = (-6.50, -6.5);

#[test]
fn with_output_gain_rounds_down_to_keep_unlimited_headroom() {
    let pw = builtin_profiles()
        .into_iter()
        .find(|p| p.format == FormatId::Pipewire)
        .unwrap();
    for second_f0 in [18_100.0, 18_300.0, 18_500.0, 18_700.0, 18_900.0, 19_100.0] {
        let corr = Correction {
            mode: ChannelMode::PerChannel,
            preamp_db: 0.0,
            shared: vec![],
            channels: vec![ChannelCorrection {
                name: "Left".into(),
                gain_db: 0.0,
                delay_ms: 0.0,
                filters: vec![
                    FilterSpec::Peaking {
                        f0: 17_000.0,
                        q: 2.0,
                        gain_db: 5.0,
                    },
                    FilterSpec::Peaking {
                        f0: second_f0,
                        q: 2.5,
                        gain_db: 4.0,
                    },
                ],
            }],
        };
        let saved = with_output_gain(&corr, &pw, &[], None);
        let written = flatfield_export::quantize_correction(&saved, &pw.constraints);
        for fs in flatfield_dsp::optimize::PLAYBACK_RATES {
            let probe = flatfield_dsp::response::log_grid(1.0, 0.4999 * fs, 384);
            let peak = written
                .response_db(0, fs, &probe)
                .into_iter()
                .fold(f64::NEG_INFINITY, f64::max);
            assert!(
                peak <= -flatfield_dsp::volume::UNLIMITED_MARGIN_DB + 1e-12,
                "second_f0={second_f0} @ {fs} Hz: preamp {} leaves peak {peak:+.4} dB over unlimited margin",
                written.preamp_db
            );
        }
    }
}
