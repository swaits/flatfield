//! What every instruction sheet must tell the person about loudness and about importing:
//! how far to raise the volume to make up for the correction's preamp, what to use in
//! EasyEffects instead of the per-speaker Equalizer APO file, and, for per-channel filter text, each file's
//! own `Preamp:` value. The EasyEffects sheets alone also say what their limiter is for.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Correction};
use flatfield_export::{FormatId, Profile, builtin_profiles, export, export_preset, site};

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
    // Tests run side by side: every call gets a folder nobody else uses (this
    // process, this test, this call), or they delete each other's files.
    static CALL: AtomicUsize = AtomicUsize::new(0);
    let test = std::thread::current()
        .name()
        .unwrap_or("test")
        .replace(':', "-");
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "flatfield-notes-{}-{test}-{}",
        std::process::id(),
        CALL.fetch_add(1, Ordering::Relaxed)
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
        // SoundSource takes one EQ for both speakers, not per-speaker corrections; its own
        // tests (tests/soundsource_format.rs) cover it.
        if profile.takes_one_eq_only() {
            continue;
        }
        let md = sheet(&profile, &correction(-1.25));
        assert!(
            md.contains(
                "turn your system volume (or your speakers' volume dial) up by about **6.49 dB**"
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

/// EasyEffects and Equalizer APO sheets say what to do about EasyEffects: not the
/// per-speaker APO file (its Left and Right filters are lost), but the EasyEffects
/// preset, or the one-EQ file for an app that only has one EQ.
#[test]
fn easyeffects_and_apo_sheets_say_what_to_use_in_easyeffects() {
    for profile in builtin_profiles() {
        // SoundSource takes one EQ for both speakers, not per-speaker corrections; its own
        // tests (tests/soundsource_format.rs) cover it.
        if profile.takes_one_eq_only() {
            continue;
        }
        let md = sheet(&profile, &correction(-1.25));
        let says = md.contains(
            "importing the per-speaker Equalizer APO file into EasyEffects loses the separate Left and Right filters",
        ) && md.contains("use the EasyEffects preset (best, it keeps both speakers exact)")
            && md.contains(
                "if an app only has one EQ, use the file marked \"same EQ both speakers\"",
            );
        match profile.format {
            FormatId::Easyeffects | FormatId::EqualizerApo => {
                assert!(says, "{}: no EasyEffects note: {md}", profile.id);
            }
            _ => assert!(!says, "{}: note out of place", profile.id),
        }
        // The old blanket "no" is wrong now that the one-EQ files exist.
        assert!(
            !md.contains("Do not import the Equalizer APO file into EasyEffects"),
            "{}: {md}",
            profile.id
        );
    }
}

/// Where a list-of-filters app gets one file per speaker, the step also names the
/// one-EQ file as the choice for an app with a single EQ.
#[test]
fn generic_steps_name_the_one_eq_file_for_single_eq_apps() {
    let profile = builtin_profiles()
        .into_iter()
        .find(|p| p.format == FormatId::GenericPeq)
        .expect("generic PEQ profile");
    let md = sheet(&profile, &correction(-1.25));
    assert!(
        md.contains(
            "if your app has only one EQ, use the file marked \"same EQ both speakers\" instead"
        ),
        "{md}"
    );
    assert!(
        !md.contains("same EQ both speakers, EQ filter list.txt"),
        "{md}"
    );
}

const LEFT: &str = "`Flatfield – left speaker, EQ filter list.txt`";
const RIGHT: &str = "`Flatfield – right speaker, EQ filter list.txt`";

#[test]
fn generic_filter_text_names_each_files_own_preamp() {
    let profile = builtin_profiles()
        .into_iter()
        .find(|p| p.format == FormatId::GenericPeq)
        .expect("generic PEQ profile");
    let md = sheet(&profile, &correction(-1.25));
    assert!(
        md.contains(&format!("{LEFT}: -6.49 dB")) && md.contains(&format!("{RIGHT}: -7.74 dB")),
        "each file's own Preamp value: {md}"
    );
    // Equal levels: one value for both files.
    let md = sheet(&profile, &correction(0.0));
    assert!(
        md.contains(&format!("{LEFT}: -6.49 dB")) && md.contains(&format!("{RIGHT}: -6.49 dB")),
        "{md}"
    );
}

/// Only the EasyEffects sheets (its equalizer preset, and the convolver files' EasyEffects
/// preset) end with what the one preset does about the volume (its level, the limiter as
/// a safety net; Loudness only as a taste option), in the README's Markdown and on its
/// web page alike. They name a high-pass
/// only where the preset beside them has one: not with no low end to protect (a
/// subwoofer) and not on speakers that play near full range.
#[test]
fn only_the_easyeffects_sheets_explain_the_limiter() {
    let corr = correction(-1.25);
    let root = std::env::temp_dir().join(format!("flatfield-volume-notes-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let cases: [(&[f64], bool); 3] = [
        (&[120.0, 125.0], true),
        (&[], false),
        (&[40.0, 45.0], false),
    ];
    for ((low_ends, high_pass), profile) in cases
        .iter()
        .flat_map(|c| builtin_profiles().into_iter().map(move |p| (*c, p)))
        // One EQ for both speakers (SoundSource) takes no per-speaker correction; its own
        // tests (tests/soundsource_format.rs) cover it.
        .filter(|(_, p)| !p.takes_one_eq_only())
    {
        let dir = root.join(&profile.id);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let written = export_preset(&corr, &profile, &dir, None, low_ends, None).expect("export");
        let sheet = site::sheet(&corr, &profile, &written, None);
        let md = sheet.to_markdown();
        site::write(
            &root,
            &site::Site {
                readme_head: "# Flatfield correction\n",
                sound: site::Sound {
                    name: "Flat".into(),
                    sounds_like: "no tilt".into(),
                },
                apps: vec![site::App {
                    folder: profile.id.clone(),
                    format: profile.format,
                    what_it_is: String::new(),
                    closeness: String::new(),
                    saved: Ok(site::Saved {
                        sheet,
                        steps_note: String::new(),
                        check: String::new(),
                        files: vec![],
                    }),
                }],
            },
        )
        .expect("pages");
        let page = fs::read_to_string(root.join(site::page_path(&profile.id))).expect("page");

        for (kind, text) in [("README", &md), ("web page", &page)] {
            let at = text.find("About the volume");
            let offers = matches!(profile.format, FormatId::Easyeffects | FormatId::Convolver);
            if !offers {
                assert!(
                    at.is_none() && !text.contains("Limiter") && !text.contains("Loudness"),
                    "{} {kind}: section out of place: {text}",
                    profile.id
                );
                continue;
            }
            let at = at.unwrap_or_else(|| panic!("{} {kind}: no section: {text}", profile.id));
            let install = text.find("Import").expect("the import step");
            assert!(
                install < at,
                "{kind}: comes after the install steps: {text}"
            );
            let section = &text[at..];
            let preset = if profile.format == FormatId::Convolver {
                "Flatfield – convolver"
            } else {
                "Flatfield"
            };
            // The steps before it load the one preset.
            assert!(
                text[..at].contains(&format!("{preset}.json")),
                "{kind}: the install steps use the preset: {text}"
            );
            for says in [
                "as loud as is safe for every kind of music",
                "do not clip",
                "Limiter",
                "stays idle on almost everything",
                "Leave it on",
                "Loudness",
                "moves the sound away from the curve you chose",
                "Keep the EasyEffects window closed",
            ] {
                assert!(
                    section.to_lowercase().contains(&says.to_lowercase()),
                    "{kind}: lacks {says:?}: {section}"
                );
            }
            assert_eq!(
                text.contains("high-pass"),
                high_pass,
                "{} {kind}, low ends {low_ends:?}: {text}",
                profile.id
            );
            // Gone: the hand-built Loudness-then-Limiter recipe.
            for gone in [
                "3–5 dB",
                "Maximizer",
                "Lookahead about 5 ms",
                "with volume back",
                "turns it back up",
            ] {
                assert!(
                    !section.contains(gone),
                    "{kind}: still says {gone:?}: {section}"
                );
            }
        }
    }
    let _ = fs::remove_dir_all(&root);
}

/// With nothing turned down there is no volume to raise.
#[test]
fn no_volume_raise_without_a_preamp() {
    let profile = builtin_profiles()
        .into_iter()
        .find(|p| p.format == FormatId::Easyeffects)
        .expect("EasyEffects profile");
    let mut corr = correction(0.0);
    corr.preamp_db = 0.0;
    let md = sheet(&profile, &corr);
    assert!(!md.contains("Getting your usual loudness"), "{md}");
}
