//! SoundSource EQ text (Rogue Amoeba's Headphone Equalizer import): the file matches the
//! syntax the vendor documents, holds at most 32 filters, and reads back to the correction
//! within the round-trip tolerance.
//!
//! Source: https://rogueamoeba.com/support/knowledgebase/?showArticle=SoundSource-Custom-HPEQ
//! (`Preamp: <dB> dB` first, then `Filter <n>: ON <HP|LP|PK|LS|HS> Fc <Hz> Hz Gain <dB> dB Q <q>`,
//! up to 32 filters).

use std::fs;
use std::path::{Path, PathBuf};

use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Correction};
use flatfield_export::{
    ROUND_TRIP_TOLERANCE_DB, builtin_profiles, export_one_eq_preset, verify_with_high_pass,
};

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flatfield-soundsource-{}-{tag}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Twenty-nine bells across the laptop range, then a high shelf: 30 fitted filters.
fn thirty_filter_correction() -> Correction {
    let mut shared: Vec<FilterSpec> = (0..29)
        .map(|i| FilterSpec::Peaking {
            f0: 40.0 * 1.2_f64.powi(i),
            q: 1.0 + f64::from(i % 4),
            gain_db: if i % 2 == 0 { 4.25 } else { -5.5 },
        })
        .collect();
    shared.push(FilterSpec::HighShelf {
        f0: 8000.0,
        q: 0.707,
        gain_db: 2.5,
    });
    let channels = ["Left", "Right"]
        .iter()
        .map(|name| ChannelCorrection {
            name: (*name).into(),
            gain_db: 0.0,
            delay_ms: 0.0,
            filters: vec![],
        })
        .collect();
    Correction {
        mode: ChannelMode::Global,
        preamp_db: -6.5,
        shared,
        channels,
    }
}

fn soundsource() -> flatfield_export::Profile {
    builtin_profiles()
        .into_iter()
        .find(|p| p.id == "soundsource")
        .expect("SoundSource profile")
}

/// Checks one `Filter` line against the documented fields, in order.
fn check_filter_line(line: &str) {
    let t: Vec<&str> = line.split_whitespace().collect();
    // Filter <n>: ON <type> Fc <Hz> Hz Gain <dB> dB Q <q>
    assert_eq!(t.len(), 12, "field count in '{line}'");
    assert_eq!(t[0], "Filter", "{line}");
    assert!(
        t[1].strip_suffix(':')
            .is_some_and(|n| n.parse::<usize>().is_ok()),
        "{line}"
    );
    assert_eq!(t[2], "ON", "{line}");
    assert!(
        ["HP", "LP", "PK", "LS", "HS"].contains(&t[3]),
        "type in '{line}'"
    );
    assert_eq!((t[4], t[6]), ("Fc", "Hz"), "{line}");
    assert!(t[5].parse::<f64>().is_ok(), "{line}");
    assert_eq!((t[7], t[9], t[10]), ("Gain", "dB", "Q"), "{line}");
    assert!(t[8].parse::<f64>().is_ok(), "{line}");
    assert!(t[11].parse::<f64>().is_ok(), "{line}");
}

fn written_text(paths: &[PathBuf]) -> String {
    assert_eq!(paths.len(), 1, "one EQ for both speakers: {paths:?}");
    fs::read_to_string(&paths[0]).unwrap()
}

#[test]
fn file_matches_the_documented_syntax_with_at_most_32_filters() {
    let dir = scratch("syntax");
    let corr = thirty_filter_correction();
    let low_ends = [150.0, 150.0];
    let paths = export_one_eq_preset(&corr, &soundsource(), &dir, None, &low_ends)
        .expect("SoundSource export");
    let text = written_text(&paths);
    let lines: Vec<&str> = text.lines().collect();
    let preamp = lines[0]
        .strip_prefix("Preamp: ")
        .and_then(|r| r.strip_suffix(" dB"));
    assert!(
        preamp.is_some_and(|v| v.parse::<f64>().is_ok()),
        "first line: {}",
        lines[0]
    );
    assert!(
        !text.contains('#'),
        "no comment lines are documented: {text}"
    );
    let filters = &lines[1..];
    assert!(
        filters.len() <= 32,
        "{} filters, SoundSource reads at most 32",
        filters.len()
    );
    assert_eq!(
        filters.len(),
        32,
        "30 fitted filters plus a 2-filter high-pass: {text}"
    );
    for line in filters {
        check_filter_line(line);
    }
    assert!(
        text.contains("ON HP Fc"),
        "the high-pass is written: {text}"
    );
    assert!(
        text.contains("ON HS Fc 8000"),
        "the shelf is written as HS: {text}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn reads_back_to_the_correction_within_the_round_trip_tolerance() {
    let dir = scratch("roundtrip");
    let corr = thirty_filter_correction();
    let low_ends = [150.0, 150.0];
    let paths = export_one_eq_preset(&corr, &soundsource(), &dir, None, &low_ends).unwrap();
    let report = verify_with_high_pass(&corr, &soundsource(), &paths, &low_ends)
        .expect("verify SoundSource");
    println!(
        "SoundSource read-back max error: {:.4} dB",
        report.max_error_db
    );
    assert!(
        report.passed && report.max_error_db <= ROUND_TRIP_TOLERANCE_DB,
        "round trip failed: {report:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_correction_with_different_left_and_right_levels_is_refused() {
    let dir = scratch("refuse");
    let mut corr = thirty_filter_correction();
    corr.channels[1].gain_db = -1.5;
    let result = export_one_eq_preset(&corr, &soundsource(), &dir, None, &[]);
    assert!(
        result.is_err(),
        "left and right differ, so one EQ cannot carry them"
    );
    assert!(
        !dir_has_files(&dir),
        "nothing is written for a refused correction"
    );
    let _ = fs::remove_dir_all(&dir);
}

fn dir_has_files(dir: &Path) -> bool {
    fs::read_dir(dir)
        .map(|mut d| d.next().is_some())
        .unwrap_or(false)
}

/// Save's preamp keeps the one EQ under full scale at 44.1, 48, 96 and 192 kHz: the
/// loudest gain the filters give at any of those rates, plus the preamp, is at most 0 dB.
#[test]
fn saved_preamp_keeps_the_one_eq_under_full_scale_at_every_rate() {
    let mut corr = thirty_filter_correction();
    corr.shared.push(FilterSpec::Peaking {
        f0: 60.0,
        q: 0.8,
        gain_db: 12.0,
    });
    let saved = flatfield_export::with_output_gain(&corr, &soundsource(), &[150.0, 150.0], None);
    for fs in [44_100.0, 48_000.0, 96_000.0, 192_000.0] {
        let freqs = flatfield_dsp::response::log_grid(1.0, fs * 0.49, 96);
        let peak = (0..saved.channels.len())
            .flat_map(|ch| saved.response_db(ch, fs, &freqs))
            .fold(f64::NEG_INFINITY, f64::max);
        assert!(peak <= 0.0, "at {fs} Hz the one EQ peaks at {peak:+.3} dB");
    }
}

#[test]
fn low_shelf_uses_documented_ls_token() {
    let dir = scratch("lowshelf");
    let mut corr = thirty_filter_correction();
    corr.shared[0] = FilterSpec::LowShelf {
        f0: 90.0,
        q: 0.707,
        gain_db: 3.0,
    };
    let paths = export_one_eq_preset(&corr, &soundsource(), &dir, None, &[]).unwrap();
    let text = written_text(&paths);
    for line in text.lines().skip(1) {
        check_filter_line(line);
    }
    assert!(text.contains("ON LS Fc 90.00 Hz"), "{text}");
    let _ = fs::remove_dir_all(&dir);
}
