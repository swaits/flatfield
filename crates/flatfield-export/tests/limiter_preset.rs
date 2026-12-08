//! The one EasyEffects preset per sound: where its high-pass goes for speakers of
//! different reach, what the preset holds, and the one output gain every format is
//! written at.

use flatfield_dsp::biquad::{Biquad, FilterSpec};
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Correction};
use flatfield_export::{
    FormatId, builtin_profiles, export_preset, has_limiter, high_pass_for, high_pass_spec,
    limiting, output_gain, read_limiting, with_output_gain,
};

fn cut_db(hp: f64, f: f64) -> f64 {
    -20.0
        * Biquad::new(high_pass_spec(hp), 48_000.0)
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
    assert_eq!(l["release"], 20.0);
    assert_eq!(l["stereo-link"], 100.0);
    assert_eq!(l["oversampling"], "True Peak/24 bit");
    assert_eq!(l["gain-boost"], false);
    assert_eq!(
        l["input-gain"], 0.0,
        "the equalizer's preamp is the one knob"
    );
    assert_eq!(out["filter#0"]["type"], "High-pass");
    assert_eq!(out["filter#0"]["slope"], "x1");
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
    // files' EasyEffects preset carries the same chain and takes up the difference; no
    // other app gets a limiter.
    for p in builtin_profiles()
        .iter()
        .filter(|p| p.format != FormatId::Easyeffects)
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
            assert_eq!(v, limiting(&corr, p, &[180.0], None));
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

/// (with the limiter, without), dB.
const GOLDEN: (f64, f64) = (-4.85, -6.0);
