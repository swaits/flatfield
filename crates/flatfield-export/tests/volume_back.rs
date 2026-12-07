//! The EasyEffects "with volume back" preset: where its high-pass goes for speakers of
//! different reach, and what the preset holds.

use flatfield_dsp::biquad::{Biquad, FilterSpec};
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Correction};
use flatfield_export::{
    FormatId, builtin_profiles, export_preset, high_pass_for, high_pass_spec, read_volume_back,
    volume_back,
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
/// the searched attack = lookahead and release, stereo-linked, true-peak oversampling,
/// no threshold boost), and no Loudness; its makeup wins back part of the preamp's cut.
#[test]
fn preset_holds_eq_high_pass_then_limiter() {
    let profile = builtin_profiles()
        .into_iter()
        .find(|p| p.format == FormatId::Easyeffects)
        .unwrap();
    let dir = std::env::temp_dir().join(format!("flatfield-vb-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let corr = correction();
    let files = export_preset(&corr, &profile, &dir, Some("Laptop"), &[180.0, 200.0], None)
        .expect("export");
    assert_eq!(
        files[0].file_name().unwrap().to_string_lossy(),
        "Flatfield – Laptop.json"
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
    // Time constants are the search's, from what the engine takes (release at most 20 ms).
    assert_eq!(l["lookahead"], l["attack"]);
    assert!((1.0..=5.0).contains(&l["attack"].as_f64().unwrap()));
    assert!((5.0..=20.0).contains(&l["release"].as_f64().unwrap()));
    assert_eq!(l["stereo-link"], 100.0);
    assert_eq!(l["oversampling"], "True Peak/24 bit");
    assert_eq!(l["gain-boost"], false);
    assert_eq!(out["filter#0"]["type"], "High-pass");
    assert_eq!(out["filter#0"]["slope"], "x1");
    assert!(!v.to_string().contains("loudness"));
    let settings = read_volume_back(&files[0]).unwrap().unwrap();
    assert_eq!(settings, volume_back(&corr, &profile, &[180.0, 200.0]));
    // Golden: what the whole-chain search picks for this correction.
    println!("chosen: {settings:?}");
    assert_eq!(
        (
            settings.makeup_db,
            settings.attack_ms,
            settings.release_ms,
            settings.lookahead_ms
        ),
        (2.3, 1.0, 20.0, 1.0)
    );
    assert_eq!(settings.high_pass_hz, high_pass_for(&[180.0]));
    assert!(
        settings.makeup_db > 0.0 && settings.makeup_db <= 6.49,
        "{settings:?}"
    );
    // Without a measured low end the one preset still carries the limiter, and no
    // high-pass.
    let plain = flatfield_export::export_named(&corr, &profile, &dir, Some("Laptop")).unwrap();
    let v = read_volume_back(&plain[0]).unwrap().expect("a limiter");
    assert_eq!(v.high_pass_hz, None);
    // The convolver files' EasyEffects preset carries the same kind of chain; no other
    // app gets a limiter.
    for p in builtin_profiles()
        .iter()
        .filter(|p| p.format != FormatId::Easyeffects)
    {
        let files = export_preset(&corr, p, &dir, Some("Laptop"), &[180.0], None).unwrap();
        let presets: Vec<_> = files
            .iter()
            .filter(|f| f.extension().is_some_and(|e| e == "json"))
            .collect();
        if p.format == FormatId::Convolver {
            assert_eq!(presets.len(), 1, "{files:?}");
            assert_eq!(
                read_volume_back(presets[0]).unwrap(),
                Some(volume_back(&corr, p, &[180.0]))
            );
        } else {
            for f in presets {
                assert_eq!(read_volume_back(f).ok().flatten(), None, "{}", p.id);
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
