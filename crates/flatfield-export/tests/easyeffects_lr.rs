//! EasyEffects with different Left and Right levels.
//!
//! The correction below is a real laptop session (2026-12-02), copied from its
//! "Generic EQ list" export: different filters per speaker and a −1.03 dB level on the
//! left only. EasyEffects documents no per-channel level on its Equalizer, so the export
//! writes it as a low shelf plus a high shelf on that channel. These tests read the saved
//! preset themselves (not through the crate's parser) and check both speakers.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Correction};
use flatfield_export::{
    ExportError, Profile, ROUND_TRIP_TOLERANCE_DB, builtin_profiles, export, log_grid_48ppo, verify,
};
use serde_json::Value;

static NEXT_TMP_ID: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("flatfield-ee-lr-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn easyeffects() -> Profile {
    builtin_profiles()
        .into_iter()
        .find(|p| p.id == "easyeffects")
        .expect("built-in EasyEffects profile")
}

fn pk(f0: f64, gain_db: f64, q: f64) -> FilterSpec {
    FilterSpec::Peaking { f0, q, gain_db }
}

const PREAMP_DB: f64 = -0.50;
const LEFT_TRIM_DB: f64 = -1.03;

fn left_filters() -> Vec<FilterSpec> {
    vec![pk(658.91, -4.91, 7.529)]
}

fn right_filters() -> Vec<FilterSpec> {
    vec![
        pk(658.91, -4.91, 7.529),
        pk(173.21, -14.51, 8.159),
        pk(119.45, -13.99, 6.212),
        pk(69.15, -6.03, 9.264),
        pk(145.77, 2.45, 1.515),
        pk(148.51, -7.99, 6.943),
        pk(84.59, -3.50, 19.997),
        pk(125.02, -3.32, 14.036),
        pk(69.98, 1.63, 3.667),
    ]
}

fn stereo(left: (f64, Vec<FilterSpec>), right: (f64, Vec<FilterSpec>)) -> Correction {
    let channel = |name: &str, (gain_db, filters): (f64, Vec<FilterSpec>)| ChannelCorrection {
        name: name.into(),
        gain_db,
        delay_ms: 0.0,
        filters,
    };
    Correction {
        mode: ChannelMode::PerChannel,
        preamp_db: PREAMP_DB,
        shared: vec![],
        channels: vec![channel("Left", left), channel("Right", right)],
    }
}

fn laptop_session() -> Correction {
    stereo((LEFT_TRIM_DB, left_filters()), (0.0, right_filters()))
}

fn save(corr: &Correction) -> (TempDir, Vec<PathBuf>, Value) {
    let dir = TempDir::new();
    let paths = export(corr, &easyeffects(), &dir.0)
        .unwrap_or_else(|e| panic!("EasyEffects export refused: {e}"));
    let text = fs::read_to_string(dir.0.join("flatfield.json")).expect("preset written");
    let preset = serde_json::from_str(&text).expect("preset is JSON");
    (dir, paths, preset)
}

/// The active bands of one side of the saved preset, read straight from the JSON.
fn bands(preset: &Value, side: &str) -> Vec<FilterSpec> {
    let eq = &preset["output"]["equalizer#0"];
    let count = eq["num-bands"].as_u64().expect("num-bands");
    assert!(count <= 32, "EasyEffects has at most 32 bands: {count}");
    (0..count)
        .filter_map(|i| {
            let band = &eq[side][format!("band{i}")];
            let kind = band["type"].as_str().expect("band type");
            if kind == "Off" {
                return None;
            }
            assert_eq!(band["mode"], "APO (DR)", "cookbook filters only");
            assert_eq!(band["mute"], false);
            let num = |key: &str| band[key].as_f64().expect("band number");
            let (f0, q, gain_db) = (num("frequency"), num("q"), num("gain"));
            Some(match kind {
                "Bell" => FilterSpec::Peaking { f0, q, gain_db },
                "Lo-shelf" => FilterSpec::LowShelf { f0, q, gain_db },
                "Hi-shelf" => FilterSpec::HighShelf { f0, q, gain_db },
                other => panic!("unexpected band type {other}"),
            })
        })
        .collect()
}

fn response(filters: &[FilterSpec], offset_db: f64, fs: f64, freqs: &[f64]) -> Vec<f64> {
    let cascade = Cascade::from_specs(filters, fs);
    freqs
        .iter()
        .map(|&f| 20.0 * cascade.response(f).norm().log10() + offset_db)
        .collect()
}

fn max_diff(a: &[f64], b: &[f64]) -> f64 {
    a.iter()
        .zip(b)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0, f64::max)
}

/// Both speakers, as the saved preset plays them, against preamp + level + filters.
fn assert_preset_plays(preset: &Value, corr: &Correction) {
    let eq = &preset["output"]["equalizer#0"];
    assert_eq!(eq["split-channels"], true);
    let gain = eq["input-gain"].as_f64().expect("input-gain")
        + eq["output-gain"].as_f64().expect("output-gain");
    let grid = log_grid_48ppo(20.0, 20_000.0);
    for fs in [44_100.0, 48_000.0, 96_000.0, 192_000.0] {
        for (ch, side) in ["left", "right"].into_iter().enumerate() {
            let want = response(
                &corr.filters_for(ch),
                corr.preamp_db + corr.channels[ch].gain_db,
                fs,
                &grid,
            );
            let got = response(&bands(preset, side), gain, fs, &grid);
            let err = max_diff(&want, &got);
            assert!(
                err <= ROUND_TRIP_TOLERANCE_DB,
                "{side} at {fs} Hz is off by {err} dB"
            );
        }
    }
}

/// The extra bands a side has beyond its own filters are one low and one high shelf
/// whose combined response is a flat `want_db`.
fn assert_flat_level_pair(preset: &Value, side: &str, own: usize, want_db: f64) {
    let all = bands(preset, side);
    assert_eq!(all.len(), own + 2, "{side}: {all:?}");
    let pair = &all[own..];
    assert!(
        matches!(pair[0], FilterSpec::LowShelf { .. })
            && matches!(pair[1], FilterSpec::HighShelf { .. }),
        "{pair:?}"
    );
    let grid = log_grid_48ppo(20.0, 20_000.0);
    for fs in [44_100.0, 48_000.0, 96_000.0, 192_000.0] {
        let got = response(pair, 0.0, fs, &grid);
        let err = max_diff(&got, &vec![want_db; grid.len()]);
        assert!(err < 1e-6, "level pair is not flat at {fs} Hz: {err} dB");
    }
}

#[test]
fn laptop_session_saves_and_round_trips() {
    let corr = laptop_session();
    let (_dir, paths, preset) = save(&corr);

    let report = verify(&corr, &easyeffects(), &paths).expect("verify");
    assert!(
        report.passed && report.max_error_db <= ROUND_TRIP_TOLERANCE_DB,
        "{report:?}"
    );
    assert_eq!(report.channels.len(), 2);

    assert_preset_plays(&preset, &corr);
    assert_eq!(preset["output"]["equalizer#0"]["input-gain"], -0.5);
    assert_flat_level_pair(&preset, "left", left_filters().len(), LEFT_TRIM_DB);
    assert_eq!(bands(&preset, "right"), right_filters());
}

#[test]
fn level_on_the_right_or_on_both_speakers() {
    // Right quieter.
    let corr = stereo((0.0, left_filters()), (-2.4, right_filters()));
    let (_dir, paths, preset) = save(&corr);
    assert!(verify(&corr, &easyeffects(), &paths).unwrap().passed);
    assert_preset_plays(&preset, &corr);
    assert_eq!(bands(&preset, "left"), left_filters());
    assert_flat_level_pair(&preset, "right", right_filters().len(), -2.4);

    // Both trimmed, unequally: the shared part goes into the input gain.
    let corr = stereo((-0.75, left_filters()), (-2.0, right_filters()));
    let (_dir, paths, preset) = save(&corr);
    assert!(verify(&corr, &easyeffects(), &paths).unwrap().passed);
    assert_preset_plays(&preset, &corr);
    assert_eq!(preset["output"]["equalizer#0"]["input-gain"], -1.25);
    assert_flat_level_pair(&preset, "right", right_filters().len(), -1.25);

    // A level difference alone, with no filters at all.
    let corr = stereo((LEFT_TRIM_DB, vec![]), (0.0, vec![]));
    let (_dir, paths, preset) = save(&corr);
    assert!(verify(&corr, &easyeffects(), &paths).unwrap().passed);
    assert_preset_plays(&preset, &corr);
    assert_flat_level_pair(&preset, "left", 0, LEFT_TRIM_DB);
}

#[test]
fn equal_levels_need_no_extra_bands() {
    let corr = stereo((-1.0, left_filters()), (-1.0, right_filters()));
    let (_dir, _paths, preset) = save(&corr);
    assert_eq!(bands(&preset, "left"), left_filters());
    assert_eq!(bands(&preset, "right"), right_filters());
    assert_eq!(preset["output"]["equalizer#0"]["input-gain"], -1.5);
}

/// The optimizer may use every filter the profile allows on both speakers, so the
/// profile must leave the two bands a level difference needs (owner report 2026-12-03).
#[test]
fn a_full_bank_with_a_level_difference_fits_the_profile() {
    let max = easyeffects().constraints.max_filters;
    let full: Vec<FilterSpec> = (0..max)
        .map(|i| pk(100.0 + 100.0 * i as f64, -1.0, 2.0))
        .collect();
    let corr = stereo((0.0, full.clone()), (LEFT_TRIM_DB, full));
    let (_dir, paths, preset) = save(&corr);
    assert!(verify(&corr, &easyeffects(), &paths).unwrap().passed);
    assert_preset_plays(&preset, &corr);
}

#[test]
fn level_pair_must_fit_in_the_bands() {
    let many = |n: usize| -> Vec<FilterSpec> {
        (0..n)
            .map(|i| pk(100.0 + 100.0 * i as f64, -1.0, 2.0))
            .collect()
    };

    // 30 filters plus the pair is exactly the 32 bands EasyEffects has; the profile allows 30
    // on every channel, trimmed or not.
    let corr = stereo((LEFT_TRIM_DB, many(30)), (0.0, many(30)));
    let (_dir, paths, preset) = save(&corr);
    assert!(verify(&corr, &easyeffects(), &paths).unwrap().passed);
    assert_preset_plays(&preset, &corr);

    // 31 leave no room: refuse, never drop a filter or the level.
    let dir = TempDir::new();
    let corr = stereo((LEFT_TRIM_DB, many(31)), (0.0, many(1)));
    let err = export(&corr, &easyeffects(), &dir.0).expect_err("no room for the level pair");
    assert!(
        matches!(
            err,
            ExportError::TooManyFilters {
                count: 31,
                max: 30,
                ..
            }
        ),
        "{err:?}"
    );
    assert!(!dir.0.join("flatfield.json").exists());
}

#[test]
fn level_the_bands_cannot_hold_is_refused() {
    // Beyond the profile's band gain range the level would be clipped to a wrong value.
    let dir = TempDir::new();
    let corr = stereo((-40.0, left_filters()), (0.0, right_filters()));
    let err = export(&corr, &easyeffects(), &dir.0).expect_err("40 dB apart");
    let msg = err.to_string();
    assert!(msg.contains("level"), "{msg}");
    assert!(msg.contains("PipeWire"), "{msg}");

    // A profile without shelves cannot write the pair either.
    let mut no_shelves = easyeffects();
    no_shelves.constraints.shelves = false;
    let err = export(&laptop_session(), &no_shelves, &dir.0).expect_err("no shelves");
    assert!(
        matches!(err, ExportError::ShelvesUnsupported { .. }),
        "{err:?}"
    );
    assert!(!dir.0.join("flatfield.json").exists());
}
