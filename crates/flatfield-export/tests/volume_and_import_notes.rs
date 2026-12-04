//! What every instruction sheet must tell the person about loudness and about importing:
//! how far to raise the volume to make up for the correction's preamp, that the Equalizer
//! APO file does not belong in EasyEffects, and, for per-channel filter text, each file's
//! own `Preamp:` value.

use std::fs;
use std::path::PathBuf;

use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Correction};
use flatfield_export::{FormatId, Profile, builtin_profiles, export};

fn correction(right_trim_db: f64) -> Correction {
    let channel = |name: &str, gain_db: f64, f0: f64| ChannelCorrection {
        name: name.into(),
        gain_db,
        delay_ms: 0.0,
        filters: vec![FilterSpec::Peaking {
            f0,
            q: 2.0,
            gain_db: -4.0,
        }],
    };
    Correction {
        mode: ChannelMode::PerChannel,
        preamp_db: -6.49,
        shared: vec![],
        channels: vec![
            channel("Left", 0.0, 320.0),
            channel("Right", right_trim_db, 150.0),
        ],
    }
}

fn sheet(profile: &Profile, corr: &Correction) -> String {
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "flatfield-notes-{}-{}-{}",
        std::process::id(),
        profile.id,
        (corr.channels[1].gain_db.abs() * 100.0).round() as u64
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("temp dir");
    let paths = export(corr, profile, &dir).expect("export");
    let md = paths
        .iter()
        .find(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
        .map(|p| fs::read_to_string(p).expect("sheet"))
        .expect("instruction sheet written");
    let _ = fs::remove_dir_all(&dir);
    md
}

#[test]
fn every_sheet_says_how_far_to_raise_the_volume() {
    for profile in builtin_profiles() {
        let md = sheet(&profile, &correction(-1.25));
        assert!(
            md.contains(
                "raise your system volume (or your speakers' volume dial) by about **6.49 dB**"
            ),
            "{}: no volume raise in dB: {md}",
            profile.id
        );
        assert!(
            md.contains("Never go above 100%"),
            "{}: raising the volume must stop short of clipping: {md}",
            profile.id
        );
    }
}

#[test]
fn easyeffects_and_apo_sheets_warn_against_importing_the_apo_file_into_easyeffects() {
    for profile in builtin_profiles() {
        let md = sheet(&profile, &correction(-1.25));
        let warns = md.contains("Do not import the Equalizer APO file into EasyEffects")
            && md.contains("separate Left and Right filters are lost");
        match profile.format {
            FormatId::Easyeffects | FormatId::EqualizerApo => {
                assert!(warns, "{}: no import warning: {md}", profile.id);
            }
            _ => assert!(!warns, "{}: warning out of place", profile.id),
        }
    }
}

#[test]
fn generic_filter_text_names_each_files_own_preamp() {
    let profile = builtin_profiles()
        .into_iter()
        .find(|p| p.format == FormatId::GenericPeq)
        .expect("generic PEQ profile");
    let md = sheet(&profile, &correction(-1.25));
    assert!(
        md.contains("`Left_peq.txt`: -6.49 dB") && md.contains("`Right_peq.txt`: -7.74 dB"),
        "each file's own Preamp value: {md}"
    );
    // Equal levels: one value for both files.
    let md = sheet(&profile, &correction(0.0));
    assert!(
        md.contains("`Left_peq.txt`: -6.49 dB") && md.contains("`Right_peq.txt`: -6.49 dB"),
        "{md}"
    );
}
