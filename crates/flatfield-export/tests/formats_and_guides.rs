//! Each format's text against its app's public documentation, and the saved guides:
//! plan items 1.1 (guides) and 1.4 (files other programs accept).
//!
//! Sources: Wavelet's import page (https://pittvandewitt.github.io/Wavelet/Import/),
//! Equalizer APO's configuration reference
//! (https://sourceforge.net/p/equalizerapo/wiki/Configuration%20reference/), EasyEffects'
//! manual (https://wwmm.github.io/easyeffects/), CamillaDSP's `backend_alsa.md`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Correction};
use flatfield_export::{
    FormatId, Profile, builtin_profiles, export, export_preset, folder_name, site,
};

/// The 127 frequencies Wavelet's import page lists, verbatim: "Adding, changing or
/// removing frequencies will lead to an incompatible file."
const WAVELET: [u32; 127] = [
    20, 21, 22, 23, 24, 26, 27, 29, 30, 32, 34, 36, 38, 40, 43, 45, 48, 50, 53, 56, 59, 63, 66, 70,
    74, 78, 83, 87, 92, 97, 103, 109, 115, 121, 128, 136, 143, 151, 160, 169, 178, 188, 199, 210,
    222, 235, 248, 262, 277, 292, 309, 326, 345, 364, 385, 406, 429, 453, 479, 506, 534, 565, 596,
    630, 665, 703, 743, 784, 829, 875, 924, 977, 1032, 1090, 1151, 1216, 1284, 1357, 1433, 1514,
    1599, 1689, 1784, 1885, 1991, 2103, 2221, 2347, 2479, 2618, 2766, 2921, 3086, 3260, 3443, 3637,
    3842, 4058, 4287, 4528, 4783, 5052, 5337, 5637, 5955, 6290, 6644, 7018, 7414, 7831, 8272, 8738,
    9230, 9749, 10298, 10878, 11490, 12137, 12821, 13543, 14305, 15110, 15961, 16860, 17809, 18812,
    19871,
];

fn profile(id: &str) -> Profile {
    builtin_profiles()
        .into_iter()
        .find(|p| p.id == id)
        .unwrap_or_else(|| panic!("no profile {id}"))
}

fn scratch(tag: &str) -> PathBuf {
    static CALL: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "flatfield-guides-{}-{tag}-{}",
        std::process::id(),
        CALL.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn peak(f0: f64, gain_db: f64) -> FilterSpec {
    FilterSpec::Peaking {
        f0,
        q: 2.0,
        gain_db,
    }
}

/// Left and right with `n` filters each, a high-pass-sized correction.
fn stereo(n: usize, names: [&str; 2]) -> Correction {
    let ch = |name: &str, shift: f64| ChannelCorrection {
        name: name.into(),
        gain_db: 0.0,
        delay_ms: 0.0,
        filters: (0..n)
            .map(|i| peak(60.0 * 1.19_f64.powi(i as i32) + shift, 1.5))
            .collect(),
    };
    Correction {
        mode: ChannelMode::PerChannel,
        preamp_db: -4.0,
        shared: vec![],
        channels: vec![ch(names[0], 0.0), ch(names[1], 7.0)],
    }
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = fs::read_dir(dir)
        .expect("read dir")
        .map(|e| e.expect("entry").path())
        .collect();
    out.sort();
    out
}

fn text_of(paths: &[PathBuf], ext: &str) -> Vec<(String, String)> {
    paths
        .iter()
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some(ext))
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                fs::read_to_string(p).expect("text"),
            )
        })
        .collect()
}

// --- 1.4: the files ---------------------------------------------------------------------

/// EXPORTS-1: the GraphicEQ list holds Wavelet's 127 whole-number frequencies, and each
/// gain is the correction's own response there.
#[test]
fn graphic_eq_uses_wavelets_own_127_frequencies() {
    let p = profile("graphic-eq");
    let corr = stereo(6, ["Left", "Right"]);
    let dir = scratch("geq");
    let written = export(&corr, &p, &dir).expect("export");
    let files = text_of(&written, "txt");
    assert_eq!(files.len(), 2, "one file per speaker");
    for (name, text) in files {
        let line = text.lines().find(|l| l.starts_with("GraphicEQ:")).unwrap();
        let points: Vec<(&str, f64)> = line["GraphicEQ:".len()..]
            .split(';')
            .map(|pair| {
                let mut it = pair.split_whitespace();
                (it.next().unwrap(), it.next().unwrap().parse().unwrap())
            })
            .collect();
        let tokens: Vec<&str> = points.iter().map(|p| p.0).collect();
        let want: Vec<String> = WAVELET.iter().map(u32::to_string).collect();
        assert_eq!(tokens, want, "{name}: the frequencies, as written");
        let ch = usize::from(name.contains("right"));
        let freqs: Vec<f64> = WAVELET.iter().map(|&f| f64::from(f)).collect();
        let ideal = corr.response_db(ch, p.constraints.sample_rate, &freqs);
        for ((f, got), want) in WAVELET.iter().zip(&points).zip(&ideal) {
            assert!(
                (got.1 - want).abs() < 0.006,
                "{name}: {f} Hz is {} dB, the correction is {want}",
                got.1
            );
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

/// EXPORTS-9: Equalizer APO's file begins and ends in `Channel: all`, so nothing before
/// or after it in `config.txt` is limited to one speaker.
#[test]
fn equalizer_apo_file_starts_and_ends_on_all_channels() {
    let p = profile("equalizer-apo");
    let dir = scratch("apo");
    let written = export(&stereo(4, ["Left", "Right"]), &p, &dir).expect("export");
    for (name, text) in text_of(&written, "txt") {
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        assert_eq!(lines.first(), Some(&"Channel: all"), "{name}: {text}");
        assert_eq!(lines.last(), Some(&"Channel: all"), "{name}: {text}");
        assert!(text.contains("Channel: L") && text.contains("Channel: R"));
    }
    let _ = fs::remove_dir_all(&dir);
}

/// EXPORTS-7: with a high-pass written (two filters), the generic list stays inside the
/// 32 filters of the apps that take it; Equalizer APO, PipeWire and CamillaDSP, which
/// have no such limit, keep all 32 of the fit.
#[test]
fn generic_list_keeps_two_of_its_32_for_the_high_pass() {
    let p = profile("generic-peq");
    let corr = stereo(p.constraints.max_filters, ["Left", "Right"]);
    let dir = scratch("peq32");
    let written = export_preset(&corr, &p, &dir, None, &[200.0, 200.0], None).expect("export");
    let files = text_of(&written, "txt");
    assert!(!files.is_empty());
    for (name, text) in files {
        let n = text.lines().filter(|l| l.starts_with("Filter ")).count();
        assert!(n <= 32, "{name}: {n} filters");
        assert!(text.contains("HPQ"), "{name}: the high-pass is there");
    }
    let _ = fs::remove_dir_all(&dir);
    for id in ["equalizer-apo", "pipewire", "camilladsp"] {
        assert_eq!(profile(id).constraints.max_filters, 32, "{id}");
    }
}

/// EXPORTS-11: a name typed for the export folder loses what Windows forbids (and the
/// names it reserves), and keeps the en-dash and everything else.
#[test]
fn folder_names_are_safe_on_windows() {
    assert_eq!(folder_name("Desk: room? <1>"), "Desk- room- -1-");
    assert_eq!(folder_name("a/b\\c|d*e\"f"), "a-b-c-d-e-f");
    assert_eq!(
        folder_name("  2026-12-21 Laptop – sound.  "),
        "2026-12-21 Laptop – sound"
    );
    assert_eq!(folder_name("CON"), "CON-");
    assert_eq!(folder_name("com1"), "com1-");
    assert_eq!(folder_name("Lpt9.txt"), "Lpt9-.txt");
    assert_eq!(folder_name("Console"), "Console");
    assert_eq!(folder_name(".."), "");
    assert_eq!(folder_name("..."), "");
}

/// EXPORTS-12: the CamillaDSP files leave the sample format to CamillaDSP (it is
/// optional, and `S32_LE` is the version 4 spelling only).
#[test]
fn camilladsp_files_do_not_force_a_sample_format() {
    let dir = scratch("cdsp");
    let corr = stereo(3, ["Left", "Right"]);
    let mut all = text_of(&export(&corr, &profile("camilladsp"), &dir).unwrap(), "yml");
    all.extend(text_of(
        &export(&corr, &profile("convolver"), &dir).unwrap(),
        "yml",
    ));
    assert!(all.len() >= 2, "{all:?}");
    for (name, text) in all {
        assert!(!text.contains("format:"), "{name}: {text}");
        assert!(!text.contains("S32_LE"), "{name}");
    }
    let _ = fs::remove_dir_all(&dir);
}

/// EXPORTS-14: the two surround speakers of a 5.1 set are rear-left and rear-right in
/// PipeWire (as in the convolver file) and Equalizer APO, never `AUX4`/`AUX5` or a bare
/// number.
#[test]
fn five_one_surround_speakers_get_standard_positions() {
    let names = [
        "Left",
        "Right",
        "Center",
        "LFE",
        "Surround left",
        "Surround right",
    ];
    let corr = Correction {
        mode: ChannelMode::PerChannel,
        preamp_db: -3.0,
        shared: vec![],
        channels: names
            .iter()
            .enumerate()
            .map(|(i, n)| ChannelCorrection {
                name: (*n).into(),
                gain_db: 0.5 * i as f64,
                delay_ms: 0.0,
                filters: vec![peak(200.0 + 50.0 * i as f64, -2.0)],
            })
            .collect(),
    };
    let dir = scratch("surround");
    let pw = text_of(&export(&corr, &profile("pipewire"), &dir).unwrap(), "conf");
    assert!(!pw.is_empty());
    for (name, text) in pw {
        assert!(!text.contains("AUX"), "{name}: {text}");
        assert!(text.contains("FL FR FC LFE RL RR"), "{name}: {text}");
    }
    let apo = text_of(
        &export(&corr, &profile("equalizer-apo"), &dir).unwrap(),
        "txt",
    );
    for (name, text) in apo {
        assert!(
            text.contains("Channel: RL") && text.contains("Channel: RR"),
            "{name}: {text}"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

// --- 1.1 and 1.4: the guides ------------------------------------------------------------

/// Every format's written sheet and, with it, the pages the folder gets.
fn guides() -> Vec<(Profile, String, String)> {
    let corr = stereo(5, ["Left", "Right"]);
    builtin_profiles()
        .into_iter()
        .map(|p| {
            let root = scratch(&format!("guide-{}", p.id));
            let dir = root.join(&p.id);
            fs::create_dir_all(&dir).unwrap();
            // A profile with no per-speaker output (SoundSource) gets its one-EQ file and
            // sheet, as the app writes it.
            let (sheet_corr, written) = if !p.takes_one_eq_only() {
                let written =
                    export_preset(&corr, &p, &dir, None, &[150.0, 150.0], None).expect("export");
                (corr.clone(), written)
            } else {
                let one = one_eq_of(&corr);
                let written =
                    flatfield_export::export_one_eq_preset(&one, &p, &dir, None, &[150.0, 150.0])
                        .expect("one-EQ export");
                (one, written)
            };
            let sheet = site::sheet(&sheet_corr, &p, &written, None);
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
                        folder: p.id.clone(),
                        format: p.format,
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
            let page = fs::read_to_string(root.join(site::page_path(&p.id))).expect("page");
            let _ = fs::remove_dir_all(&root);
            (p, md, page)
        })
        .collect()
}

/// UX-1, PRODUCT-2, PRODUCT-5, UX-10, EXPORTS-4, EXPORTS-13: no guide sends the person to
/// a screen that is gone or promises more than was checked, every guide says the
/// correction is for these speakers (and off for headphones), and every guide says how to
/// turn it off.
#[test]
fn every_saved_guide_is_honest_and_says_how_to_turn_it_off() {
    let all = guides();
    assert_eq!(all.len(), 8);
    for (p, md, page) in &all {
        for (kind, text) in [("README sheet", md), ("web page", page)] {
            let lower = text.to_lowercase();
            for banned in [
                "verify",
                "never distort",
                "or clip",
                "measured & verified",
                "leave your volume as it is",
            ] {
                assert!(!lower.contains(banned), "{} {kind}: {banned:?}", p.id);
            }
        }
        assert!(
            md.contains("for these speakers only") && md.contains("headphones"),
            "{}: no speakers-only line: {md}",
            p.id
        );
        assert!(
            md.contains("To turn the correction off"),
            "{}: no way off: {md}",
            p.id
        );
        assert!(
            page.contains("To turn the correction off") && page.contains("headphones"),
            "{}: page lacks them",
            p.id
        );
    }
}

/// The one EQ for every speaker that `corr`'s first channel carries (for formats that take
/// no per-speaker files).
fn one_eq_of(corr: &Correction) -> Correction {
    Correction {
        mode: ChannelMode::Global,
        preamp_db: corr.preamp_db,
        shared: corr.channels[0].filters.clone(),
        channels: corr
            .channels
            .iter()
            .map(|c| ChannelCorrection {
                name: c.name.clone(),
                gain_db: 0.0,
                delay_ms: 0.0,
                filters: vec![],
            })
            .collect(),
    }
}

fn sheet_of<'a>(all: &'a [(Profile, String, String)], id: &str) -> &'a str {
    &all.iter().find(|(p, _, _)| p.id == id).unwrap().1
}

/// EXPORTS-8: the EasyEffects guide leads with the app's own Import button and names no
/// folder (the folders differ by version and Flatpak).
#[test]
fn easyeffects_guide_leads_with_the_import_button_and_no_paths() {
    let all = guides();
    for id in ["easyeffects", "convolver"] {
        let md = sheet_of(&all, id);
        for path in ["~/.local", "~/.config/easyeffects", ".var/app", "mkdir"] {
            let block: Vec<&str> = md
                .lines()
                .filter(|l| l.to_lowercase().contains("easyeffects"))
                .filter(|l| l.contains(path))
                .collect();
            assert!(block.is_empty(), "{id}: names {path}: {block:?}");
        }
    }
    let md = sheet_of(&all, "easyeffects");
    let first = md
        .lines()
        .find(|l| l.starts_with("1. "))
        .expect("first step");
    assert!(
        first.contains("Import") && first.contains("Presets"),
        "first step: {first}"
    );
    assert!(md.contains("Autoload"), "{md}");
}

/// EXPORTS-3: the convolver file for Equalizer APO is written for 44.1 and 48 kHz; the
/// guide sends 88.2, 96 and 192 kHz devices to the plain Equalizer APO file.
#[test]
fn convolver_guide_sends_high_rate_windows_users_to_the_plain_apo_file() {
    let all = guides();
    let md = sheet_of(&all, "convolver");
    let step = md
        .lines()
        .find(|l| l.contains("Equalizer APO (Windows)"))
        .expect("the Equalizer APO step");
    for rate in ["88.2", "96", "192"] {
        assert!(step.contains(rate), "{rate} kHz: {step}");
    }
    assert!(step.contains("Equalizer APO folder"), "{step}");
}

/// EXPORTS-10: the generic list's shelves are `LSQ`/`HSQ`; Equalizer APO and PipeWire
/// ignore them, so the list says so and points those two at their own files.
#[test]
fn generic_list_does_not_claim_apo_reads_its_shelves() {
    let all = guides();
    let md = sheet_of(&all, "generic-peq");
    assert!(
        md.contains("Equalizer APO") && md.contains("LSQ"),
        "the generic sheet names the shelf caveat: {md}"
    );
}

/// EXPORTS-13: the Windows steps say Administrator, the commands say where to run them,
/// and the pages' sound files download rather than play.
#[test]
fn windows_and_terminal_steps_say_where_and_how() {
    let all = guides();
    let apo = sheet_of(&all, "equalizer-apo");
    assert!(apo.contains("Administrator"), "{apo}");
    assert!(apo.contains("Peace"), "{apo}");
    for (p, md, _) in &all {
        if md.contains("cp ") {
            assert!(
                md.contains("terminal opened in this folder"),
                "{}: copies files without saying where: {md}",
                p.id
            );
        }
    }
    assert!(sheet_of(&all, "convolver").contains("cp "));
    let dir = scratch("dl");
    let sub = dir.join("Convolver");
    fs::create_dir_all(&sub).unwrap();
    let corr = stereo(3, ["Left", "Right"]);
    let p = profile("convolver");
    let written = export_preset(&corr, &p, &sub, Some("Desk – Laptop sound"), &[], None).unwrap();
    let sheet = site::sheet(&corr, &p, &written, Some("Desk – Laptop sound"));
    let names: Vec<String> = files_in(&sub)
        .iter()
        .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    site::write(
        &dir,
        &site::Site {
            readme_head: "# Flatfield correction\n",
            sound: site::Sound {
                name: "Laptop".into(),
                sounds_like: "x".into(),
            },
            apps: vec![site::App {
                folder: "Convolver".into(),
                format: p.format,
                what_it_is: String::new(),
                closeness: String::new(),
                saved: Ok(site::Saved {
                    sheet,
                    steps_note: String::new(),
                    check: String::new(),
                    files: names,
                }),
            }],
        },
    )
    .unwrap();
    let page = fs::read_to_string(sub.join("index.html")).unwrap();
    let links: Vec<&str> = page
        .split("<a ")
        .filter(|a| a.contains(".wav\"") || a.contains(".irs\""))
        .collect();
    assert!(links.len() >= 4, "{page}");
    for l in links {
        assert!(l.split('>').next().unwrap().contains(" download"), "{l}");
    }
    let _ = fs::remove_dir_all(&dir);
}

/// EXPORTS-5: the front page no longer tells EasyEffects users to leave the volume alone
/// (its page says to raise it), and the EasyEffects page does not tell its reader to turn
/// EasyEffects off.
#[test]
fn volume_advice_and_do_not_stack_agree_across_pages() {
    let corr = stereo(3, ["Left", "Right"]);
    let root = scratch("pages");
    let mut apps = Vec::new();
    for id in ["easyeffects", "pipewire"] {
        let p = profile(id);
        let dir = root.join(id);
        fs::create_dir_all(&dir).unwrap();
        let written = export_preset(&corr, &p, &dir, None, &[], None).unwrap();
        apps.push(site::App {
            folder: id.into(),
            format: p.format,
            what_it_is: String::new(),
            closeness: String::new(),
            saved: Ok(site::Saved {
                sheet: site::sheet(&corr, &p, &written, None),
                steps_note: String::new(),
                check: String::new(),
                files: vec![],
            }),
        });
    }
    site::write(
        &root,
        &site::Site {
            readme_head: "# Flatfield correction\n",
            sound: site::Sound {
                name: "Flat".into(),
                sounds_like: "no tilt".into(),
            },
            apps,
        },
    )
    .unwrap();
    let index = fs::read_to_string(root.join("index.html")).unwrap();
    assert!(!index.contains("leave your volume as it is"), "{index}");
    let ee = fs::read_to_string(root.join("easyeffects/index.html")).unwrap();
    assert!(!ee.contains("for example EasyEffects"), "{ee}");
    let _ = fs::remove_dir_all(&root);
    assert_eq!(FormatId::Easyeffects, profile("easyeffects").format);
}

/// SoundSource's guide: its steps name the Mac app and its import menu, the speakers-only
/// and turn-off lines are there, and the one-EQ caveat is said.
#[test]
fn soundsource_guide_says_how_to_import_and_turn_off() {
    let all = guides();
    let md = sheet_of(&all, "soundsource");
    for needle in [
        "Install **SoundSource**",
        "Add Other Profile…",
        "Headphone Equalizer",
        "This correction is for these speakers only",
        "To turn the correction off",
        "Left and right are not evened out",
    ] {
        assert!(
            md.contains(needle),
            "SoundSource guide lacks {needle:?}: {md}"
        );
    }
}

/// The front page's "Start here" names the Mac case, with SoundSource's own page as the step.
#[test]
fn start_here_has_a_mac_line_for_soundsource() {
    let all = guides();
    let root = scratch("start-here-mac");
    let p = profile("soundsource");
    let dir = root.join("soundsource");
    fs::create_dir_all(&dir).unwrap();
    let one = one_eq_of(&stereo(3, ["Left", "Right"]));
    let written =
        flatfield_export::export_one_eq_preset(&one, &p, &dir, None, &[150.0, 150.0]).unwrap();
    let sheet = site::sheet(&one, &p, &written, None);
    site::write(
        &root,
        &site::Site {
            readme_head: "# Flatfield correction\n",
            sound: site::Sound {
                name: "Flat".into(),
                sounds_like: "no tilt".into(),
            },
            apps: vec![site::App {
                folder: p.id.clone(),
                format: p.format,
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
    .unwrap();
    let index = fs::read_to_string(root.join("index.html")).unwrap();
    assert!(index.contains("Mac with SoundSource"), "{index}");
    assert_eq!(
        all.len(),
        builtin_profiles().len(),
        "every built-in profile has a guide"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn seven_one_side_speakers_get_sl_and_sr_in_pipewire_and_apo() {
    let names = [
        "Left",
        "Right",
        "Center",
        "LFE",
        "Surround left",
        "Surround right",
        "Side left",
        "Side right",
    ];
    let corr = Correction {
        mode: ChannelMode::PerChannel,
        preamp_db: -3.0,
        shared: vec![],
        channels: names
            .iter()
            .enumerate()
            .map(|(i, n)| ChannelCorrection {
                name: (*n).into(),
                gain_db: 0.0,
                delay_ms: 0.0,
                filters: vec![peak(200.0 + 40.0 * i as f64, -2.0)],
            })
            .collect(),
    };
    let dir = scratch("71-side");
    let pw = text_of(&export(&corr, &profile("pipewire"), &dir).unwrap(), "conf");
    assert!(pw[0].1.contains("FL FR FC LFE RL RR SL SR"), "{}", pw[0].1);
    let apo = text_of(
        &export(&corr, &profile("equalizer-apo"), &dir).unwrap(),
        "txt",
    );
    assert!(
        apo[0].1.contains("Channel: SL") && apo[0].1.contains("Channel: SR"),
        "{}",
        apo[0].1
    );
    let _ = fs::remove_dir_all(&dir);
}
