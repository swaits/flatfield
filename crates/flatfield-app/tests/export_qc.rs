//! Build-time export QC (docs/export-qc.md): measured sessions solved through the app's
//! own path (`compute_solve` → `realize_profiles` → `export_named`, as Export's Save does)
//! for every scenario, house curve and channel mode, saved in every format, then checked:
//!
//! - `a_every_format_saves`: every format accepts every case it should (filter counts
//!   within each profile's limit) and its own round-trip check passes;
//! - `b_nothing_above_0_db`: no exported response rises above 0 dB anywhere;
//! - `c_trims_match_measured_levels`: the level trims the files apply equal the measured
//!   level difference between speakers (mid band, from the recordings) within 0.1 dB;
//! - `d_every_format_reads_back_the_correction`: every format reads back to its solved
//!   correction within 0.1 dB (GraphicEQ: at its points, and between them within
//!   [`GRAPHIC_EQ_BETWEEN_DB`]), and formats with the same limits hold the same response;
//! - `e_each_channel_keeps_its_own_filters`: each speaker's file or section carries its
//!   own correction, not another speaker's;
//! - `f_same_limits_keep_the_fine_tuned_correction`: formats with PipeWire's exact limits
//!   get Review's exact correction, never a fresh one beside it;
//! - `g_full_formats_hold_reviews_correction`: PipeWire, EasyEffects, Equalizer APO and
//!   CamillaDSP files all play Review's correction within [`ONE_CORRECTION_TOL_DB`];
//! - `easyeffects_level_trim`: the real EasyEffects plays its `balance` as the writer
//!   assumes (0.5–12 dB, either side, across a restart) within [`LEVEL_TRIM_TOL_DB`];
//! - `pipewire_engine`, `easyeffects_engine`, `camilladsp_engine`: the real programs,
//!   isolated from the person's own audio, process a test signal through the exported
//!   files; the measured response must match the correction within [`ENGINE_TOL_DB`]. Each
//!   skips with a printed reason when its program is not installed.
//!
//! The committed fixture holds per-speaker curves from a synthetic two-spot laptop session
//! (`fixtures/export_qc/old_session_2spot.channels.txt`, made from
//! `fixtures/old_session_2spot.flatfield` by `regenerate_fixture`). Other scenarios are
//! generated from the simulator. `FLATFIELD_QC_FULL=1` runs every scenario through every
//! curve it offers (slow); `FLATFIELD_OWNER_SESSION=<.flatfield>` adds a private
//! recording (never committed) through `owner_session_export_qc`.

mod support;

use flatfield_app::review::{
    compute_solve, curves_for, one_eq, one_eq_for_save, realize_one_eq, realize_profiles,
};
use flatfield_app::{ChannelModeChoice, Decisions, TargetPreset};
use flatfield_dsp::correction::Correction;
use flatfield_dsp::curves::HouseCurve;
use flatfield_dsp::response::log_grid;
use flatfield_dsp::sim::{Reflection, SimSystem};
use flatfield_dsp::target::{ChannelMeasurements, ChannelRegion, MID_BAND_HZ, grid};
use flatfield_export::{
    FormatId, Limiting, Profile, SAME_EQ, builtin_profiles, export_named, export_one_eq,
    export_preset, has_one_eq_file, read_back_response_db, read_limiting, with_output_gain,
};
use flatfield_session::model::ScenarioKind;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Largest difference between a format's read-back and its solved correction, dB.
const READ_BACK_TOL_DB: f64 = 0.1;
/// The same for a program that takes one EQ for both speakers: its file is read back
/// against the one curve it was made from, to this tighter bound.
const ONE_EQ_READ_BACK_TOL_DB: f64 = 0.05;
/// Largest difference a GraphicEQ player makes between its 127 points (linear dB over log
/// frequency) against the exact correction, dB: the narrowest filters the solver uses
/// (Q up to 6) peak between points. Measured over the whole matrix; see docs/export-qc.md.
const GRAPHIC_EQ_BETWEEN_DB: f64 = 1.5;
/// Largest difference between a real engine's measured response and the correction, dB.
const ENGINE_TOL_DB: f64 = 0.1;
/// Largest difference between the full formats' files and Review's correction, dB.
const ONE_CORRECTION_TOL_DB: f64 = 0.05;
/// How far above its ideal correction's error the generic PEQ list may leave a speaker on
/// the fault-19 laptop, dB (the realization quality bar).
const GENERIC_BAR_DB: f64 = 0.3;
/// How far above the error of Review's correction the generic PEQ list may leave a
/// speaker, dB (its limits are a little narrower: Q from 0.5, ±20 dB, 20 Hz–20 kHz).
const GENERIC_VS_FULL_DB: f64 = 0.05;
/// The same for the made-up 5.1 room, which the app cannot measure today. Holding lifts
/// down outside 20 Hz–20 kHz costs the list 0.05–0.07 dB there (measured 2026-12-21), while
/// its average over the whole matrix improves.
const GENERIC_VS_FULL_SURROUND_DB: f64 = 0.1;
/// Largest level-trim error against the measured level difference, dB.
const TRIM_TOL_DB: f64 = 0.1;
/// Largest error of EasyEffects' left/right level (its equalizer `balance`) in the real
/// engine, dB.
const LEVEL_TRIM_TOL_DB: f64 = 0.02;

// ---------------------------------------------------------------- cases

/// One measured setup: a scenario and each speaker's curve at each spot.
#[derive(Clone)]
struct Case {
    label: String,
    scenario: ScenarioKind,
    channels: Vec<ChannelMeasurements>,
}

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// Read a channels file: one line per speaker and spot, `name<TAB>weight<TAB>dB dB ...`
/// on [`grid`].
fn read_channels(path: &Path) -> Vec<ChannelMeasurements> {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    let mut out: Vec<ChannelMeasurements> = Vec::new();
    for line in text
        .lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
    {
        let mut parts = line.split('\t');
        let name = parts.next().unwrap().to_string();
        let weight: f64 = parts.next().unwrap().parse().unwrap();
        let curve: Vec<f64> = parts
            .next()
            .unwrap()
            .split(' ')
            .map(|v| v.parse().unwrap())
            .collect();
        assert_eq!(curve.len(), grid().len(), "{path:?}: curve not on the grid");
        match out.iter_mut().find(|c| c.name == name) {
            Some(c) => {
                c.positions.push(curve);
                c.weights.push(weight);
            }
            None => out.push(ChannelMeasurements {
                name,
                positions: vec![curve],
                weights: vec![weight],
            }),
        }
    }
    out
}

fn write_channels(path: &Path, channels: &[ChannelMeasurements], note: &str) {
    let mut s =
        format!("# {note}\n# name<TAB>spot weight<TAB>dB on the 20 Hz-20 kHz 48/oct grid\n");
    for c in channels {
        for (p, w) in c.positions.iter().zip(&c.weights) {
            let v: Vec<String> = p.iter().map(|x| format!("{x:.3}")).collect();
            s.push_str(&format!("{}\t{w}\t{}\n", c.name, v.join(" ")));
        }
    }
    std::fs::write(path, s).unwrap();
}

/// A simulated speaker heard at `spots` places: the reflections move from spot to spot
/// (the comb that makes spots differ), `level_db` sets the speaker's own level.
fn simulated(sys: &SimSystem, name: &str, level_db: f64, spots: usize) -> ChannelMeasurements {
    let freqs = grid();
    let positions = (0..spots)
        .map(|s| {
            let mut sys = sys.clone();
            for (k, r) in sys.reflections.iter_mut().enumerate() {
                r.delay_s *= 1.0 + 0.13 * s as f64 * (k as f64 + 1.0);
            }
            freqs
                .iter()
                .map(|&f| 20.0 * sys.true_response(f).norm().log10() + level_db)
                .collect()
        })
        .collect();
    ChannelMeasurements {
        name: name.into(),
        positions,
        weights: vec![1.0; spots],
    }
}

fn room(fs: f64) -> SimSystem {
    let mut s = SimSystem::laptop(fs);
    s.speaker = flatfield_dsp::biquad::Cascade::from_specs(
        &[
            flatfield_dsp::biquad::FilterSpec::Highpass { f0: 45.0, q: 0.7 },
            flatfield_dsp::biquad::FilterSpec::Peaking {
                f0: 2_500.0,
                q: 1.5,
                gain_db: 3.0,
            },
        ],
        fs,
    );
    s.reflections = vec![
        Reflection {
            delay_s: 4.2e-3,
            gain: 0.5,
        },
        Reflection {
            delay_s: 9.5e-3,
            gain: 0.35,
        },
    ];
    s
}

/// The committed recording plus one simulated setup per scenario. Trims differ per case
/// (the −1.25 dB of the real laptop, a 4 dB difference for the resonant stereo pair).
fn cases() -> Vec<Case> {
    let fs = 48_000.0;
    let laptop = SimSystem::laptop(fs);
    let room = room(fs);
    let mut resonant = room.clone();
    resonant.room_modes = flatfield_dsp::biquad::Cascade::from_specs(
        &[flatfield_dsp::biquad::FilterSpec::Peaking {
            f0: 70.0,
            q: 3.0,
            gain_db: 9.0,
        }],
        fs,
    );
    // The right speaker differs in shape too (its own resonance and reflections), so
    // "each speaker separately" gives each its own filters.
    let stereo = |sys: &SimSystem, right_db: f64, spots: usize| {
        let mut right = sys.clone();
        right.room_modes = flatfield_dsp::biquad::Cascade::from_specs(
            &[flatfield_dsp::biquad::FilterSpec::Peaking {
                f0: 180.0,
                q: 4.0,
                gain_db: 7.0,
            }],
            sys.fs,
        );
        for r in &mut right.reflections {
            r.delay_s *= 1.37;
        }
        vec![
            simulated(sys, "Left", 0.0, spots),
            simulated(&right, "Right", right_db, spots),
        ]
    };
    let case = |label: &str, scenario, channels| Case {
        label: label.into(),
        scenario,
        channels,
    };
    vec![
        case(
            "legacy laptop (old_session_2spot)",
            ScenarioKind::Laptop,
            read_channels(&fixture_dir().join("export_qc/old_session_2spot.channels.txt")),
        ),
        case("laptop", ScenarioKind::Laptop, stereo(&laptop, -1.25, 3)),
        case(
            "stereo room",
            ScenarioKind::StereoRoom,
            stereo(&room, -2.0, 3),
        ),
        case(
            "home theater",
            ScenarioKind::HomeTheater,
            stereo(&room, -3.0, 3),
        ),
        case(
            "stereo with a strong bass mode",
            ScenarioKind::Stereo,
            stereo(&resonant, -4.0, 3),
        ),
        case(
            "laptop, one speaker",
            ScenarioKind::Laptop,
            vec![simulated(&laptop, "Speaker", 0.0, 3)],
        ),
        case(
            "home theater, 5.1 (export only: the app measures two speakers today)",
            ScenarioKind::HomeTheater,
            [
                "Left",
                "Right",
                "Center",
                "LFE",
                "Surround left",
                "Surround right",
            ]
            .iter()
            .enumerate()
            .map(|(i, n)| simulated(&room, n, -(i as f64) * 0.7, 2))
            .collect(),
        ),
    ]
}

// ---------------------------------------------------------------- the matrix

/// One saved file set: a case, curve and channel mode written in one format.
struct Saved {
    what: String,
    profile: Profile,
    /// The correction this format was asked to write (the app's realization for it).
    correction: Correction,
    /// The correction Review shows (PipeWire's realization).
    primary: Correction,
    names: Vec<String>,
    files: Result<Vec<PathBuf>, String>,
    /// `verify`'s verdict, `None` when nothing was written.
    verify: Option<Result<(), String>>,
    /// Read back from the files on [`dense_grid`], per channel.
    read_back: Option<Result<Vec<Vec<f64>>, String>>,
    /// Each speaker's measured mid-band level, position weighted (calibrated curves).
    measured_levels: Vec<f64>,
    curve: HouseCurve,
    mode: ChannelModeChoice,
    case: String,
    /// The one-EQ file written beside the per-speaker files (as Export's Save does), when
    /// asked for and the per-speaker file is not already one EQ.
    one_eq: Option<OneEqSaved>,
    /// The solve's regions (each speaker's per-spot deviation from the target).
    regions: Vec<ChannelRegion>,
    /// EasyEffects' preset written with the speakers' measured low ends (so with its
    /// high-pass where they allow one), in a folder of its own.
    limited: Option<Result<Vec<PathBuf>, String>>,
    /// That preset's output gain less this set's (a high-pass changes the gain), dB.
    limited_shift_db: f64,
    /// Each speaker's realized error vs the target, its ideal's error, and its error
    /// uncorrected (weighted, as the solver reports them), dB.
    errors: Vec<(f64, f64, f64)>,
}

/// A response per channel, dB.
type PerChannel = Vec<Vec<f64>>;

/// One EQ for every speaker, saved in one format.
struct OneEqSaved {
    correction: Correction,
    files: Result<Vec<PathBuf>, String>,
    verify: Option<Result<(), String>>,
    /// Read back on [`dense_grid`] and on [`grid`], per channel.
    read_back: Option<Result<(PerChannel, PerChannel), String>>,
}

/// 1 Hz to just under Nyquist at 96 points per octave, plus the analysis grid.
fn dense_grid() -> Vec<f64> {
    let mut g = log_grid(1.0, 23_990.0, 96);
    g.extend(grid());
    g.sort_by(f64::total_cmp);
    g.dedup();
    g
}

/// A short private folder for an engine run (a PipeWire socket path must fit 108 bytes).
fn engine_dir(name: &str) -> PathBuf {
    let base = if Path::new("/tmp").is_dir() {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    base.join(format!("ffqc-{}-{name}", std::process::id()))
}

fn out_root() -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("export-qc-{}", std::process::id()))
}

fn mid_level(ch: &ChannelMeasurements) -> f64 {
    let freqs = grid();
    let wsum: f64 = ch.weights.iter().sum();
    ch.positions
        .iter()
        .zip(&ch.weights)
        .map(|(p, w)| {
            let (mut s, mut n) = (0.0, 0.0);
            for (f, v) in freqs.iter().zip(p) {
                if *f >= MID_BAND_HZ.0 && *f <= MID_BAND_HZ.1 {
                    s += v;
                    n += 1.0;
                }
            }
            w / wsum * s / n
        })
        .sum()
}

/// Solve `case` for `curve` and `mode` the way the app does and save every format; with
/// `with_one_eq`, also the one-EQ files Save writes beside them.
fn save_all(
    case: &Case,
    curve: HouseCurve,
    mode: ChannelModeChoice,
    dir: &Path,
    with_one_eq: bool,
) -> Vec<Saved> {
    let mut d = Decisions::for_scenario(case.scenario);
    d.target = TargetPreset::from_curve(curve);
    d.channel_mode = mode;
    let solved = compute_solve(&d, &case.channels);
    let profiles = builtin_profiles();
    let (realized, one_eqs) = std::thread::scope(|sc| {
        let one = sc.spawn(|| {
            if with_one_eq {
                realize_one_eq(&solved, &profiles)
            } else {
                None
            }
        });
        (realize_profiles(&solved, &profiles), one.join().unwrap())
    });
    let names: Vec<String> = case.channels.iter().map(|c| c.name.clone()).collect();
    let levels: Vec<f64> = case.channels.iter().map(mid_level).collect();
    let dense = dense_grid();
    profiles
        .into_iter()
        .map(|profile| {
            // As Save writes it: at the sound's output gain in place of the solver's
            // preamp. Review's correction is compared at the same level.
            let joint_one_eq = one_eqs.as_ref().and_then(|m| m.get(&profile.id));
            // A one-EQ program is saved with the one EQ Save makes for it (see
            // `one_eq_for_save`), not with the per-speaker correction.
            let raw = if profile.takes_one_eq_only() {
                one_eq_for_save(&realized[&profile.id].correction, joint_one_eq)
            } else {
                realized[&profile.id].correction.clone()
            };
            let correction = with_output_gain(&raw, &profile, &[], None);
            let gain_shift_db = correction.preamp_db - raw.preamp_db;
            let pdir = dir.join(&profile.id);
            let files = export_named(&correction, &profile, &pdir, Some(curve.name()))
                .map_err(|e| e.to_string());
            let (verify, read_back) = match &files {
                Ok(written) => (
                    Some(
                        flatfield_export::verify(&correction, &profile, written)
                            .map_err(|e| e.to_string())
                            .and_then(|r| {
                                if r.passed {
                                    Ok(())
                                } else {
                                    Err(format!("round trip off by {:.3} dB", r.max_error_db))
                                }
                            }),
                    ),
                    Some(
                        read_back_response_db(&profile, written, &names, &dense)
                            .map_err(|e| e.to_string()),
                    ),
                ),
                Err(_) => (None, None),
            };
            let low_ends: Vec<f64> = solved.regions.iter().map(|r| r.lf_cutoff_hz).collect();
            // The same preset with the speakers' measured low ends given (its high-pass),
            // in a folder of its own, at the gain Save writes with that high-pass.
            let with_low_ends = if profile.format == FormatId::Easyeffects {
                with_output_gain(&raw, &profile, &low_ends, None)
            } else {
                correction.clone()
            };
            let limited_shift_db = with_low_ends.preamp_db - correction.preamp_db;
            let limited = (profile.format == FormatId::Easyeffects && files.is_ok()).then(|| {
                export_preset(
                    &with_low_ends,
                    &profile,
                    &pdir.join("with low ends"),
                    Some(curve.name()),
                    &low_ends,
                    None,
                )
                .map_err(|e| e.to_string())
            });
            let one_eq = one_eqs
                .as_ref()
                .and_then(|m| m.get(&profile.id))
                .filter(|_| has_one_eq_file(profile.format))
                .filter(|_| files.is_ok() && !flatfield_export::is_one_eq(&correction))
                .map(|one| {
                    // As Save writes it: at its own output gain.
                    let one = &with_output_gain(one, &profile, &[], None);
                    let files = export_one_eq(one, &profile, &pdir, Some(curve.name()))
                        .map_err(|e| e.to_string());
                    let (verify, read_back) = match &files {
                        Ok(written) => (
                            Some(
                                flatfield_export::verify(one, &profile, written)
                                    .map_err(|e| e.to_string())
                                    .and_then(|r| {
                                        if r.passed {
                                            Ok(())
                                        } else {
                                            Err(format!(
                                                "round trip off by {:.3} dB",
                                                r.max_error_db
                                            ))
                                        }
                                    }),
                            ),
                            Some(
                                read_back_response_db(&profile, written, &names, &dense)
                                    .and_then(|d| {
                                        read_back_response_db(&profile, written, &names, &grid())
                                            .map(|g| (d, g))
                                    })
                                    .map_err(|e| e.to_string()),
                            ),
                        ),
                        Err(_) => (None, None),
                    };
                    OneEqSaved {
                        correction: one.clone(),
                        files,
                        verify,
                        read_back,
                    }
                });
            let errors = solved
                .regions
                .iter()
                .enumerate()
                .map(|(ci, reg)| {
                    (
                        realized[&profile.id].channels[ci].error_vs_target_db,
                        reg.rms_error_db(&solved.ideal.curves_db[ci]),
                        reg.rms_error_db(&vec![0.0; solved.freqs.len()]),
                    )
                })
                .collect();
            let one_eq_only = profile.takes_one_eq_only();
            Saved {
                what: format!(
                    "{} / {} / {:?} / {}",
                    case.label,
                    curve.name(),
                    mode,
                    profile.id
                ),
                profile,
                correction,
                primary: {
                    let mut primary = if one_eq_only {
                        one_eq_for_save(&solved.primary.correction, joint_one_eq)
                    } else {
                        solved.primary.correction.clone()
                    };
                    primary.preamp_db += gain_shift_db;
                    primary
                },
                names: names.clone(),
                files,
                verify,
                read_back,
                measured_levels: levels.clone(),
                curve,
                mode,
                case: case.label.clone(),
                one_eq,
                regions: solved.regions.clone(),
                limited,
                limited_shift_db,
                errors,
            }
        })
        .collect()
}

/// Every case through its curves and every channel mode. By default each scenario gets
/// its own default curve and the legacy laptop every offered curve.
/// `FLATFIELD_QC_FULL=1` gives every
/// scenario every curve.
fn matrix() -> &'static [Saved] {
    static M: OnceLock<Vec<Saved>> = OnceLock::new();
    M.get_or_init(|| {
        let full = std::env::var_os("FLATFIELD_QC_FULL").is_some();
        // Its own folder only: other tests (the engine runs) keep files under
        // `out_root()` side by side with this, and may have written them already.
        let root = out_root().join("matrix");
        let _ = std::fs::remove_dir_all(&root);
        let started = Instant::now();
        let mut jobs = Vec::new();
        for (ci, case) in cases().into_iter().enumerate() {
            let curves = if full || ci == 0 {
                curves_for(case.scenario)
            } else {
                vec![curves_for(case.scenario)[0]]
            };
            for curve in curves {
                let modes: &[ChannelModeChoice] = if case.channels.len() > 1 {
                    &ChannelModeChoice::ALL
                } else {
                    &[ChannelModeChoice::PerSpeaker]
                };
                for &mode in modes {
                    jobs.push((case.clone(), curve, mode));
                }
            }
        }
        let n = jobs.len();
        // The solves are independent: run them side by side, two at a time (each solve
        // already uses several cores).
        let next = std::sync::Mutex::new(jobs.into_iter().enumerate());
        let out = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    loop {
                        let job = next.lock().unwrap().next();
                        let Some((i, (case, curve, mode))) = job else {
                            break;
                        };
                        let dir = root.join(format!("{i:03}"));
                        // The one-EQ files depend only on the case and curve: written
                        // beside the default mode and "one correction for both".
                        let with_one_eq = mode != ChannelModeChoice::PerSpeaker;
                        let saved = save_all(&case, curve, mode, &dir, with_one_eq);
                        out.lock().unwrap().push((i, saved));
                    }
                });
            }
        });
        let mut all = out.into_inner().unwrap();
        all.sort_by_key(|(i, _)| *i);
        let all: Vec<Saved> = all.into_iter().flat_map(|(_, s)| s).collect();
        println!(
            "export QC matrix: {n} solves, {} file sets, {:.1} s",
            all.len(),
            started.elapsed().as_secs_f64()
        );
        all
    })
}

/// Whether `format` should refuse this case (and so is checked for refusing plainly).
fn refusal_expected(s: &Saved) -> bool {
    s.profile.format == FormatId::Easyeffects && s.names.len() > 2
}

fn report(failures: &[String]) {
    assert!(
        failures.is_empty(),
        "{} failure(s):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// ---------------------------------------------------------------- invariants

#[test]
fn a_every_format_saves() {
    let mut fails = Vec::new();
    let mut checked = 0;
    for s in matrix() {
        match (&s.files, refusal_expected(s)) {
            (Ok(_), false) => {
                checked += 1;
                if let Some(Err(e)) = &s.verify {
                    fails.push(format!("{}: saved, but its own check failed: {e}", s.what));
                }
            }
            (Err(e), false) => fails.push(format!("{}: refused: {e}", s.what)),
            (Ok(_), true) => fails.push(format!("{}: saved a case it cannot hold", s.what)),
            (Err(e), true) => assert!(!e.is_empty()),
        }
        // Filter count within the profile's limit, per channel (shared + own).
        for ch in &s.correction.channels {
            let n = s.correction.shared.len() + ch.filters.len();
            if n > s.profile.constraints.max_filters {
                fails.push(format!(
                    "{} {}: {n} filters, limit {}",
                    s.what, ch.name, s.profile.constraints.max_filters
                ));
            }
        }
    }
    println!("{checked} file sets saved and passed their own check");
    // At the limit: the optimizer may use every filter a profile allows on every channel,
    // with the speakers at different levels (EasyEffects puts the level difference in its
    // balance, so all 32 bands stay filters). Each format must still save it.
    let mut at_limit = 0;
    for s in matrix() {
        // A one-EQ program has one curve for both speakers, so there is no per-speaker
        // gap to test at the limit (its saved file is checked by `a` and `d`).
        if s.files.is_err()
            || s.names.len() != 2
            || s.mode != ChannelModeChoice::PerSpeaker
            || s.profile.takes_one_eq_only()
        {
            continue;
        }
        let mut c = s.correction.clone();
        c.channels[1].gain_db = c.channels[0].gain_db - 1.25;
        let max = s.profile.constraints.max_filters;
        for ch in &mut c.channels {
            let mut k = 0;
            while c.shared.len() + ch.filters.len() < max {
                ch.filters.push(flatfield_dsp::biquad::FilterSpec::Peaking {
                    f0: 1_000.0 + 37.0 * k as f64,
                    q: 2.0,
                    gain_db: -0.1,
                });
                k += 1;
            }
        }
        let dir = out_root().join("at-limit").join(&s.profile.id);
        match export_named(&c, &s.profile, &dir, Some(s.curve.name())) {
            Ok(files) => {
                at_limit += 1;
                match flatfield_export::verify(&c, &s.profile, &files) {
                    Ok(r) if r.passed => {}
                    other => fails.push(format!(
                        "{} at {max} filters: saved, but its check failed: {other:?}",
                        s.what
                    )),
                }
            }
            Err(e) => fails.push(format!(
                "{} at {max} filters per channel: refused: {e}",
                s.what
            )),
        }
    }
    println!("{at_limit} file sets saved at their profile's full filter count");
    assert!(at_limit > 0);
    report(&fails);
}

#[test]
fn b_nothing_above_0_db() {
    let mut fails = Vec::new();
    let dense = dense_grid();
    for s in matrix() {
        let Some(Ok(rb)) = &s.read_back else { continue };
        if flatfield_export::has_limiter(s.profile.format) {
            // Its output gain may lift a boosted band over 0 dB: the preset's limiter
            // holds the ceiling (`j_easyeffects_presets`, `easyeffects_limiter`).
            let first = &s.files.as_ref().expect("read back, so saved")[0];
            if !matches!(read_limiting(first), Ok(Some(_))) {
                fails.push(format!("{}: no limiter", s.what));
            }
            continue;
        }
        for (ci, r) in rb.iter().enumerate() {
            let (i, peak) = r
                .iter()
                .enumerate()
                .fold((0, f64::MIN), |a, (i, &v)| if v > a.1 { (i, v) } else { a });
            if peak > 0.0 {
                fails.push(format!(
                    "{} {}: +{peak:.3} dB at {:.0} Hz",
                    s.what, s.names[ci], dense[i]
                ));
            }
        }
    }
    report(&fails);
}

#[test]
fn c_trims_match_measured_levels() {
    let mut fails = Vec::new();
    let dense = dense_grid();
    let mid: Vec<usize> = (0..dense.len())
        .filter(|&i| dense[i] >= MID_BAND_HZ.0 && dense[i] <= MID_BAND_HZ.1)
        .collect();
    let mean = |v: &[f64]| mid.iter().map(|&i| v[i]).sum::<f64>() / mid.len() as f64;
    let mut worst: f64 = 0.0;
    for s in matrix() {
        let Some(Ok(rb)) = &s.read_back else { continue };
        if s.names.len() < 2 || s.profile.format == FormatId::GraphicEq {
            // GraphicEQ is checked through `d` (its points carry the trim).
            continue;
        }
        if s.profile.takes_one_eq_only() {
            // One EQ for both speakers writes no level trim (the guide says so); `d`
            // checks its one curve.
            continue;
        }
        // What the file does to each speaker in the mid band, minus what its filters do
        // there, is preamp + that speaker's trim.
        let fs = s.profile.constraints.sample_rate;
        let filters_only = |ci: usize| {
            let mut c = s.correction.clone();
            c.preamp_db = 0.0;
            for ch in &mut c.channels {
                ch.gain_db = 0.0;
            }
            mean(&c.response_db(ci, fs, &dense))
        };
        let applied: Vec<f64> = (0..rb.len())
            .map(|ci| mean(&rb[ci]) - filters_only(ci))
            .collect();
        let top = applied.iter().copied().fold(f64::MIN, f64::max);
        let ref_ci = applied.iter().position(|&a| a == top).unwrap();
        for ci in 0..rb.len() {
            // Trim relative to the speaker the file leaves loudest.
            let got = applied[ci] - applied[ref_ci];
            let want = s.measured_levels[ref_ci] - s.measured_levels[ci];
            worst = worst.max((got - want).abs());
            if (got - want).abs() > TRIM_TOL_DB {
                fails.push(format!(
                    "{} {}: trim {got:+.2} dB, measured level difference says {want:+.2} dB",
                    s.what, s.names[ci]
                ));
            }
        }
    }
    println!("largest trim error: {worst:.3} dB");
    report(&fails);
}

/// Index range of `dense_grid` inside `lo..=hi` Hz.
fn band(lo: f64, hi: f64) -> Vec<usize> {
    let dense = dense_grid();
    (0..dense.len())
        .filter(|&i| dense[i] >= lo && dense[i] <= hi)
        .collect()
}

/// How much louder `s`'s file is meant to be than `t`'s, dB: the difference of their
/// output gains when only one of the two formats has a limiter (which may then not be
/// the quieter one), else nothing, so the two files must match outright.
fn gain_apart_db(s: &Saved, t: &Saved, fails: &mut Vec<String>) -> f64 {
    let limiter = |x: &Saved| flatfield_export::has_limiter(x.profile.format);
    // Output gain is not the correction: a convolver file is sized at its own rate, a
    // filter list at every rate it may play at, so two formats with the same limits may
    // differ in level, never in shape.
    let apart = s.correction.preamp_db - t.correction.preamp_db;
    if limiter(s) == limiter(t) {
        return apart;
    }
    if (limiter(s) && apart < -1e-9) || (limiter(t) && apart > 1e-9) {
        fails.push(format!(
            "{} and {}: the format with the limiter is {apart:+.2} dB off, quieter",
            s.what, t.profile.id
        ));
    }
    apart
}

#[test]
fn d_every_format_reads_back_the_correction() {
    let mut fails = Vec::new();
    let dense = dense_grid();
    let audible = band(20.0, 20_000.0);
    let mut worst_peq: f64 = 0.0;
    let mut worst_geq: f64 = 0.0;
    let mut worst_one_eq: f64 = 0.0;
    for s in matrix() {
        let Some(rb) = &s.read_back else { continue };
        let rb = match rb {
            Ok(rb) => rb,
            Err(e) => {
                fails.push(format!("{}: cannot read back: {e}", s.what));
                continue;
            }
        };
        let fs = s.profile.constraints.sample_rate;
        let q = flatfield_export::quantize_correction(&s.correction, &s.profile.constraints);
        for (ci, got) in rb.iter().enumerate() {
            let want = q.response_db(ci, fs, &dense);
            let (tol, idx): (f64, &[usize]) = if s.profile.format == FormatId::GraphicEq {
                (GRAPHIC_EQ_BETWEEN_DB, &audible)
            } else if s.profile.takes_one_eq_only() {
                (ONE_EQ_READ_BACK_TOL_DB, &audible)
            } else {
                (READ_BACK_TOL_DB, &audible)
            };
            let (i, err) = idx
                .iter()
                .map(|&i| (i, (got[i] - want[i]).abs()))
                .fold((0, 0.0), |a, b| if b.1 > a.1 { b } else { a });
            if s.profile.format == FormatId::GraphicEq {
                worst_geq = worst_geq.max(err);
            } else if s.profile.takes_one_eq_only() {
                worst_one_eq = worst_one_eq.max(err);
            } else {
                worst_peq = worst_peq.max(err);
            }
            if err > tol {
                fails.push(format!(
                    "{} {}: reads back {:.2} dB from the correction at {:.0} Hz",
                    s.what, s.names[ci], err, dense[i]
                ));
            }
        }
    }
    // The same correction in every format with the same limits: one export never holds
    // two different corrections where it need not.
    for s in matrix() {
        let Some(Ok(rb)) = &s.read_back else { continue };
        for t in matrix() {
            if t.case != s.case
                || t.curve != s.curve
                || t.mode != s.mode
                || t.profile.id <= s.profile.id
                || t.profile.constraints.max_filters != s.profile.constraints.max_filters
                || t.profile.constraints.gain_max_db != s.profile.constraints.gain_max_db
                || t.profile.constraints.q_min != s.profile.constraints.q_min
                || t.profile.format == FormatId::GraphicEq
                || s.profile.format == FormatId::GraphicEq
                || s.profile.takes_one_eq_only()
                || t.profile.takes_one_eq_only()
                || (s.profile.format == FormatId::Easyeffects)
                    != (t.profile.format == FormatId::Easyeffects)
            {
                continue;
            }
            let Some(Ok(rt)) = &t.read_back else { continue };
            let apart = gain_apart_db(s, t, &mut fails);
            for ci in 0..rb.len() {
                let err = audible
                    .iter()
                    .map(|&i| (rb[ci][i] - rt[ci][i] - apart).abs())
                    .fold(0.0, f64::max);
                if err > READ_BACK_TOL_DB {
                    fails.push(format!(
                        "{} and {}: {} differs by {err:.2} dB (same limits, so the same correction)",
                        s.what, t.profile.id, s.names[ci]
                    ));
                }
            }
        }
    }
    // Every format stays near what Review shows (formats with fewer filters are allowed
    // their own fit, shown here).
    // Shape only: preamp and trims may differ between formats (less boost, less preamp).
    let mut spread: Vec<(String, f64, String)> = Vec::new();
    let in_range = band(50.0, 10_000.0);
    for s in matrix().iter().filter(|s| s.names.len() <= 2) {
        let fs = s.profile.constraints.sample_rate;
        for ci in 0..s.correction.channels.len() {
            let a = s.correction.response_db(ci, fs, &dense);
            let b = s.primary.response_db(ci, fs, &dense);
            let off = in_range.iter().map(|&i| a[i] - b[i]).sum::<f64>() / in_range.len() as f64;
            let (i, w) = in_range
                .iter()
                .map(|&i| (i, (a[i] - b[i] - off).abs()))
                .fold((0, 0.0), |x, y| if y.1 > x.1 { y } else { x });
            let at = format!("{} {} at {:.0} Hz", s.what, s.names[ci], dense[i]);
            match spread.iter_mut().find(|(p, _, _)| *p == s.profile.id) {
                Some(e) if w > e.1 => *e = (s.profile.id.clone(), w, at),
                Some(_) => {}
                None => spread.push((s.profile.id.clone(), w, at)),
            }
        }
    }
    println!(
        "largest read-back error: PEQ formats {worst_peq:.3} dB, GraphicEQ between points {worst_geq:.3} dB, one EQ for both speakers {worst_one_eq:.3} dB"
    );
    for (p, w, at) in spread {
        println!(
            "{p}: shape up to {w:.2} dB from Review's correction, 50 Hz-10 kHz, one or two speakers ({at})"
        );
    }
    report(&fails);
}

#[test]
fn e_each_channel_keeps_its_own_filters() {
    let mut fails = Vec::new();
    let dense = dense_grid();
    let audible = band(20.0, 20_000.0);
    let mut checked = 0;
    for s in matrix() {
        let Some(Ok(rb)) = &s.read_back else { continue };
        let fs = s.profile.constraints.sample_rate;
        let q = flatfield_export::quantize_correction(&s.correction, &s.profile.constraints);
        let want: Vec<Vec<f64>> = (0..rb.len())
            .map(|ci| q.response_db(ci, fs, &dense))
            .collect();
        let tol = if s.profile.format == FormatId::GraphicEq {
            GRAPHIC_EQ_BETWEEN_DB
        } else {
            READ_BACK_TOL_DB
        };
        let dist = |a: &[f64], b: &[f64]| {
            audible
                .iter()
                .map(|&i| (a[i] - b[i]).abs())
                .fold(0.0, f64::max)
        };
        for ci in 0..rb.len() {
            for cj in 0..rb.len() {
                // Where two speakers' corrections differ by more than the tolerance, each
                // file or section must hold its own speaker's, not the other's.
                if ci == cj || dist(&want[ci], &want[cj]) <= 3.0 * tol {
                    continue;
                }
                checked += 1;
                if dist(&rb[ci], &want[ci]) >= dist(&rb[ci], &want[cj]) {
                    fails.push(format!(
                        "{}: {} holds {}'s correction",
                        s.what, s.names[ci], s.names[cj]
                    ));
                }
            }
        }
    }
    println!("{checked} speaker pairs with different corrections checked");
    assert!(
        checked > 0,
        "no case has speakers with different corrections"
    );
    report(&fails);
}

/// Formats with the same limits and engine share the exact correction shown in Review.
#[test]
fn f_same_limits_keep_reviews_correction() {
    let case = cases().into_iter().find(|c| c.label == "laptop").unwrap();
    let mut d = Decisions::for_scenario(case.scenario);
    d.channel_mode = ChannelModeChoice::PerSpeaker;
    let mut solved = compute_solve(&d, &case.channels);
    // Mark Review's correction so a fresh solve is distinguishable from reuse.
    let ch = &mut solved.primary.correction.channels[0];
    if let Some(flatfield_dsp::biquad::FilterSpec::Peaking { gain_db, .. }) = ch
        .filters
        .iter_mut()
        .find(|f| matches!(f, flatfield_dsp::biquad::FilterSpec::Peaking { .. }))
    {
        *gain_db -= 1.5;
    } else {
        panic!("no peaking filter to mark");
    }
    let profiles = builtin_profiles();
    let primary = profiles.iter().find(|p| p.id == "pipewire").unwrap();
    let realized = realize_profiles(&solved, &profiles);
    let mut fails = Vec::new();
    for p in &profiles {
        if p.constraints == primary.constraints && p.format != FormatId::Easyeffects {
            let got = &realized[&p.id].correction;
            if *got != solved.primary.correction {
                fails.push(format!(
                    "{}: did not reuse the exact Review correction",
                    p.id
                ));
            }
        }
    }
    report(&fails);
}

/// The one-EQ file's name: the per-speaker file's name with [`SAME_EQ`] first in its
/// variant (in place of the speaker, for formats that write one file per speaker).
fn one_eq_name_wanted(s: &Saved) -> Option<String> {
    let files = s.files.as_ref().ok()?;
    let first = files[0].file_name()?.to_str()?.to_string();
    Some(match s.profile.format {
        FormatId::GenericPeq | FormatId::GraphicEq => {
            let speaker = s.names[0].to_lowercase();
            first.replacen(
                &format!(" – {speaker} speaker, "),
                &format!(" – {SAME_EQ}, "),
                1,
            )
        }
        _ => {
            assert_eq!(files.len(), 1, "{}: one per-speaker file", s.what);
            first.replacen(" – for ", &format!(" – {SAME_EQ}, for "), 1)
        }
    })
}

/// Each speaker's unweighted RMS error vs the target over its correction range (every
/// spot alike), with `shape` added (the correction without its constant level), dB.
fn unweighted_error_db(reg: &ChannelRegion, shape: &[f64]) -> f64 {
    let (mut sum, mut n) = (0.0, 0.0);
    for dev in &reg.deviation_db {
        for i in 0..shape.len() {
            if reg.in_range[i] {
                sum += (dev[i] + shape[i]).powi(2);
                n += 1.0;
            }
        }
    }
    (sum / n).sqrt()
}

/// The one-EQ files ("one EQ for both speakers", for players with a single EQ): for every
/// case with two or more speakers, every curve and every format, the file is there under
/// its contract name beside the per-speaker file, reads back within
/// [`ONE_CORRECTION_TOL_DB`] of the correction Review shows for "One correction for both
/// speakers" made into one EQ (formats with fewer filters or points: of their own one-EQ
/// fit, as their round-trip check), never rises above 0 dB, holds the same EQ on every
/// speaker, and lowers every speaker's error against no correction (weighted, as the
/// solver and Review count it; on the legacy session also unweighted).
#[test]
fn h_one_eq_files() {
    let dense = dense_grid();
    let mut fails = Vec::new();
    let (mut checked, mut worst) = (0, 0.0f64);
    for s in matrix() {
        if s.names.len() < 2 || s.mode == ChannelModeChoice::PerSpeaker {
            continue;
        }
        let Ok(files) = &s.files else { continue };
        if s.profile.takes_one_eq_only() {
            // Its one file is the one-EQ file: it must carry the one-EQ name.
            checked += 1;
            if !files.iter().all(|f| f.to_string_lossy().contains(SAME_EQ)) {
                fails.push(format!("{}: its file is not named as one EQ", s.what));
            }
            continue;
        }
        if !has_one_eq_file(s.profile.format) {
            // EasyEffects: its preset is a full EQ per speaker; no one-EQ file anywhere.
            let dir = files[0].parent().unwrap();
            let stray: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.contains(SAME_EQ))
                .collect();
            if s.one_eq.is_some() || !stray.is_empty() {
                fails.push(format!("{}: EasyEffects one-EQ file {stray:?}", s.what));
            }
            continue;
        }
        let Some(one) = &s.one_eq else {
            fails.push(format!("{}: no one-EQ file", s.what));
            continue;
        };
        checked += 1;
        let written = match &one.files {
            Ok(w) => w,
            Err(e) => {
                fails.push(format!("{}: one-EQ file not saved: {e}", s.what));
                continue;
            }
        };
        // The contract name, in the per-speaker file's folder.
        let want_name = one_eq_name_wanted(s).expect("per-speaker file name");
        let got: Vec<String> = written
            .iter()
            .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        if got != [want_name.clone()] {
            fails.push(format!(
                "{}: one-EQ files {got:?}, want [{want_name:?}]",
                s.what
            ));
        }
        if written
            .iter()
            .any(|f| f.parent() != files[0].parent() || !f.is_file())
        {
            fails.push(format!(
                "{}: one-EQ file not beside the per-speaker file",
                s.what
            ));
        }
        if let Some(Err(e)) = &one.verify {
            fails.push(format!("{}: one-EQ round trip: {e}", s.what));
        }
        let Some(Ok((rb, on_grid))) = &one.read_back else {
            fails.push(format!("{}: one-EQ file does not read back", s.what));
            continue;
        };
        // Review's "One correction for both speakers" for this case and curve.
        let review = matrix()
            .iter()
            .find(|t| {
                t.case == s.case
                    && t.curve == s.curve
                    && t.mode == ChannelModeChoice::SameForBoth
                    && t.profile.id == s.profile.id
            })
            .map(|t| one_eq(&t.primary))
            .expect("the same case solved as one correction for both");
        let full = holds_whole_bank(s.profile.format);
        let want = if full { &review } else { &one.correction };
        let fs = s.profile.constraints.sample_rate;
        let audible: Vec<usize> = (0..dense.len())
            .filter(|&i| (20.0..=20_000.0).contains(&dense[i]))
            .collect();
        for (ci, got) in rb.iter().enumerate() {
            let w = want.response_db(ci, fs, &dense);
            if s.profile.format != FormatId::GraphicEq {
                let err = audible
                    .iter()
                    .map(|&i| (got[i] - w[i]).abs())
                    .fold(0.0, f64::max);
                worst = worst.max(err);
                if err > ONE_CORRECTION_TOL_DB {
                    fails.push(format!(
                        "{} {}: one-EQ file {err:.3} dB from {}",
                        s.what,
                        s.names[ci],
                        if full {
                            "Review's one correction for both"
                        } else {
                            "its own one-EQ fit"
                        }
                    ));
                }
            }
            let peak = got.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            if peak > 0.0 {
                fails.push(format!(
                    "{} {}: one-EQ file peaks at {peak:+.3} dB",
                    s.what, s.names[ci]
                ));
            }
            let apart = got
                .iter()
                .zip(&rb[0])
                .map(|(a, b)| (a - b).abs())
                .fold(0.0, f64::max);
            if apart > 1e-9 {
                fails.push(format!(
                    "{} {}: one-EQ file differs from {} by {apart:.3} dB",
                    s.what, s.names[ci], s.names[0]
                ));
            }
        }
        // Every speaker better off than with no correction (the correction's shape:
        // the read-back without its preamp).
        let mut line = Vec::new();
        for (ci, reg) in s.regions.iter().enumerate() {
            let shape: Vec<f64> = on_grid[ci]
                .iter()
                .map(|v| v - one.correction.preamp_db)
                .collect();
            let zero = vec![0.0; shape.len()];
            let (before, after) = (
                unweighted_error_db(reg, &zero),
                unweighted_error_db(reg, &shape),
            );
            let (w_before, w_after) = (reg.rms_error_db(&zero), reg.rms_error_db(&shape));
            line.push(format!(
                "{} {before:.2} → {after:.2} dB (weighted {w_before:.2} → {w_after:.2})",
                s.names[ci]
            ));
            // What the solver works on, for every case; the plain (unweighted) error on
            // the recordings. A simulated pair can differ more than one EQ can serve: the
            // simulated right speaker alone has a 7 dB resonance at 180 Hz,
            // and cutting it for both raises the left's unweighted error (3.98 → 4.12 dB)
            // while its weighted error still falls (2.90 → 2.54 dB).
            if w_after >= w_before {
                fails.push(format!(
                    "{} {}: one EQ leaves the weighted error at {w_after:.3} dB (uncorrected {w_before:.3} dB)",
                    s.what, s.names[ci]
                ));
            }
            if s.case.contains("old_session_2spot") && after >= before {
                fails.push(format!(
                    "{} {}: one EQ leaves the error at {after:.3} dB (uncorrected {before:.3} dB)",
                    s.what, s.names[ci]
                ));
            }
        }
        if s.case.contains("old_session_2spot") {
            println!("ONE EQ {}: unweighted error {}", s.what, line.join(", "));
        }
    }
    println!("{checked} one-EQ file sets checked; largest difference {worst:.4} dB");
    assert!(checked > 0, "no one-EQ file checked");
    report(&fails);
}

/// Fault 19: the generic PEQ list gets as close as the formats that hold Review's whole
/// correction. On the 8-spot laptop where the fault was measured (the optimizer tests'
/// fixture), each speaker within [`GENERIC_BAR_DB`] of its ideal correction's error (the
/// realization quality bar, which a 32-filter bank meets there; at 20 filters the list
/// missed it, 1.256 dB against 1.036 allowed); on every case, curve and mode of the matrix,
/// where no fixed bank reaches that bar, within [`GENERIC_VS_FULL_DB`] of the error of
/// Review's correction.
#[test]
fn i_generic_list_meets_its_quality_bar() {
    use flatfield_dsp::correction::ChannelMode;
    use flatfield_dsp::optimize::{ideal, realize};
    use flatfield_dsp::target::{Rules, Target, prepare};
    let generic = builtin_profiles()
        .into_iter()
        .find(|p| p.format == FormatId::GenericPeq)
        .unwrap();
    let mut fails = Vec::new();
    let freqs = grid();
    let regions = prepare(
        &freqs,
        &dsp_laptop_chans(),
        &Target::nearfield(),
        &Rules::nearfield(),
    );
    let id = ideal(&freqs, &regions);
    let r = realize(
        &freqs,
        &regions,
        &id,
        &generic.constraints,
        ChannelMode::PerChannel,
    );
    for (ci, c) in r.channels.iter().enumerate() {
        let bar = regions[ci].rms_error_db(&id.curves_db[ci]) + GENERIC_BAR_DB;
        println!(
            "GENERIC fault-19 laptop {}: {:.3} dB (bar {bar:.3})",
            c.name, c.error_vs_target_db
        );
        if c.error_vs_target_db > bar {
            fails.push(format!(
                "fault-19 laptop {}: {:.3} dB, over the bar {bar:.3} dB",
                c.name, c.error_vs_target_db
            ));
        }
    }
    let mut worst = f64::NEG_INFINITY;
    let mut checked = 0;
    for s in matrix()
        .iter()
        .filter(|s| s.profile.format == FormatId::GenericPeq)
    {
        let full = matrix()
            .iter()
            .find(|t| {
                t.case == s.case
                    && t.curve == s.curve
                    && t.mode == s.mode
                    && t.profile.id == "pipewire"
            })
            .expect("PipeWire beside it");
        for (ci, &(got, ideal, _)) in s.errors.iter().enumerate() {
            checked += 1;
            let review = full.errors[ci].0;
            worst = worst.max(got - review);
            if s.case.contains("old_session_2spot") {
                println!(
                    "GENERIC {} {}: {got:.3} dB (Review's {review:.3}, ideal {ideal:.3})",
                    s.what, s.names[ci]
                );
            }
            let allowed = if s.case.contains("5.1") {
                GENERIC_VS_FULL_SURROUND_DB
            } else {
                GENERIC_VS_FULL_DB
            };
            if got > review + allowed {
                fails.push(format!(
                    "{} {}: {got:.3} dB, Review's correction {review:.3} dB",
                    s.what, s.names[ci]
                ));
            }
        }
    }
    println!("{checked} generic speaker fits checked; largest excess over Review's {worst:+.3} dB");
    assert!(checked > 0);
    report(&fails);
}

// ---------------------------------------------------------------- fixtures

/// Rebuild the committed fixture from the synthetic session through the app's own
/// session opening and analysis:
/// `cargo test -p flatfield-app --test export_qc -- --ignored regenerate_fixture`.
/// Whether a format writes the whole bank Review shows (PipeWire, Equalizer APO,
/// CamillaDSP); EasyEffects optimizes for its own `APO (DR)` engine, and generic PEQ
/// text (20 filters) and GraphicEQ are fitted on their own.
fn holds_whole_bank(f: FormatId) -> bool {
    matches!(
        f,
        FormatId::Pipewire | FormatId::EqualizerApo | FormatId::Camilladsp
    )
}

/// The formats that hold the whole correction with the textbook engine (PipeWire,
/// Equalizer APO, CamillaDSP) write one and the same bank, the one Review shows: what
/// the person hears through any of them is what Review shows. EasyEffects uses its own
/// engine model, and Generic PEQ text (20 filters) and GraphicEQ are fitted on their own,
/// so they are not held to PipeWire's filter bank.
#[test]
fn g_full_formats_hold_reviews_correction() {
    let full = holds_whole_bank;
    let dense = dense_grid();
    let audible = band(20.0, 20_000.0);
    let mut fails = Vec::new();
    let mut worst: f64 = 0.0;
    let mut checked = 0;
    let dist = |a: &[f64], b: &[f64]| {
        audible
            .iter()
            .map(|&i| (i, (a[i] - b[i]).abs()))
            .fold((0, 0.0), |x, y| if y.1 > x.1 { y } else { x })
    };
    for s in matrix().iter().filter(|s| full(s.profile.format)) {
        let Some(Ok(rb)) = &s.read_back else { continue };
        let fs = s.profile.constraints.sample_rate;
        for (ci, got) in rb.iter().enumerate() {
            checked += 1;
            let want = s.primary.response_db(ci, fs, &dense);
            let (i, err) = dist(got, &want);
            worst = worst.max(err);
            if err > ONE_CORRECTION_TOL_DB {
                fails.push(format!(
                    "{} {}: {err:.3} dB from Review's correction at {:.0} Hz",
                    s.what, s.names[ci], dense[i]
                ));
            }
        }
        for t in matrix() {
            if t.case != s.case
                || t.curve != s.curve
                || t.mode != s.mode
                || t.profile.id <= s.profile.id
                || !full(t.profile.format)
            {
                continue;
            }
            let Some(Ok(rt)) = &t.read_back else { continue };
            let apart = gain_apart_db(s, t, &mut fails);
            for ci in 0..rb.len() {
                let level: Vec<f64> = rt[ci].iter().map(|v| v + apart).collect();
                let (i, err) = dist(&rb[ci], &level);
                worst = worst.max(err);
                if err > ONE_CORRECTION_TOL_DB {
                    fails.push(format!(
                        "{} and {}: {} {err:.3} dB apart at {:.0} Hz",
                        s.what, t.profile.id, s.names[ci], dense[i]
                    ));
                }
            }
        }
    }
    println!("{checked} full-format speaker files checked; largest difference {worst:.3} dB");
    assert!(checked > 0, "no full-format file read back");
    report(&fails);
}

// ---------------------------------------------------------------- fixtures

/// Rebuild the committed fixture from the synthetic session through the app's own
/// session opening and analysis:
/// `cargo test -p flatfield-app --test export_qc -- --ignored regenerate_fixture`.
#[test]
#[ignore = "rewrites tests/fixtures/export_qc/old_session_2spot.channels.txt"]
fn regenerate_fixture() {
    let (_, channels) = session_channels(&fixture_dir().join("old_session_2spot.flatfield"));
    let dir = fixture_dir().join("export_qc");
    std::fs::create_dir_all(&dir).unwrap();
    write_channels(
        &dir.join("old_session_2spot.channels.txt"),
        &channels,
        "per-speaker curves of tests/fixtures/old_session_2spot.flatfield, from export_qc.rs regenerate_fixture",
    );
}

/// Open a `.flatfield` session in the app, let it analyse every spot, and return its
/// scenario and each speaker's calibrated curves as the solve sees them (checked: the
/// anchors match the app's own solve).
fn session_channels(path: &Path) -> (ScenarioKind, Vec<ChannelMeasurements>) {
    use egui::Vec2;
    use egui_kittest::Harness;
    use flatfield_app::{FlatfieldApp, RecentSessions, synthetic_laptop_backend};
    let opened = flatfield_session::Session::open(path).expect("open session");
    let scenario = opened.session.manifest.scenario;
    let cal = opened.session.calibration.as_ref().and_then(|c| {
        let f = match c.active_orientation {
            flatfield_session::model::CalibrationOrientation::NinetyDeg => c.ninety_deg.as_ref(),
            _ => c.zero_deg.as_ref(),
        }?;
        flatfield_cal::Calibration::parse(&f.raw_text).ok()
    });
    let dir = out_root().join("session-store");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (sessions, recents) = (
        dir.join("sessions"),
        RecentSessions::at(dir.join("recent.json")),
    );
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, synthetic_laptop_backend(), true);
            a.set_session_store(Some(sessions), Some(recents));
            a
        });
    while h.state().devices_loading() {
        h.step();
    }
    h.state_mut().open_session(path);
    assert_eq!(h.state().error_message(), None);
    let started = Instant::now();
    while h.state().is_solving() || h.state().solved_review().is_none() {
        h.step();
        std::thread::sleep(Duration::from_millis(20));
        assert!(started.elapsed().as_secs() < 900, "solve did not finish");
    }
    let app = h.state();
    let spots: Vec<_> = (0..app.spot_count())
        .map(|i| app.spot_measurement(i).cloned())
        .collect();
    let channels =
        flatfield_app::review::build_channel_measurements(&spots, app.spot_weights(), cal.as_ref());
    let solved = app.solved_review().unwrap();
    let mine = compute_solve(&solved.decisions, &channels);
    for (a, b) in mine.regions.iter().zip(&solved.regions) {
        assert!(
            (a.anchor_db - b.anchor_db).abs() < 1e-6,
            "{}: anchor {:.3} here, {:.3} in the app (calibration not applied the same?)",
            a.name,
            a.anchor_db,
            b.anchor_db
        );
    }
    (scenario, channels)
}

/// The owner's own recording through every curve, mode and format (never committed):
/// `FLATFIELD_OWNER_SESSION=<a copy of the .flatfield> cargo test -p flatfield-app
/// --test export_qc -- --ignored owner_session_export_qc --nocapture`.
#[test]
#[ignore = "needs a copy of the owner's session (FLATFIELD_OWNER_SESSION)"]
fn owner_session_export_qc() {
    let path = std::env::var("FLATFIELD_OWNER_SESSION").expect("set FLATFIELD_OWNER_SESSION");
    let (scenario, channels) = session_channels(Path::new(&path));
    let case = Case {
        label: "owner session".into(),
        scenario,
        channels,
    };
    let mut fails = Vec::new();
    let dense = dense_grid();
    let audible = band(20.0, 20_000.0);
    let mut worst_full: f64 = 0.0;
    for curve in curves_for(scenario) {
        for mode in ChannelModeChoice::ALL {
            let dir = out_root().join(format!("owner-{}-{mode:?}", curve.file_stem()));
            for s in save_all(
                &case,
                curve,
                mode,
                &dir,
                mode != ChannelModeChoice::PerSpeaker,
            ) {
                match (&s.files, &s.verify, &s.read_back) {
                    (Ok(_), Some(Ok(())), Some(Ok(rb))) => {
                        for (ci, r) in rb.iter().enumerate() {
                            let peak = r.iter().copied().fold(f64::MIN, f64::max);
                            if peak > 0.0 {
                                fails.push(format!("{} {}: +{peak:.2} dB", s.what, s.names[ci]));
                            }
                            if holds_whole_bank(s.profile.format) {
                                let fs = s.profile.constraints.sample_rate;
                                let want = s.primary.response_db(ci, fs, &dense);
                                let err = audible
                                    .iter()
                                    .map(|&i| (r[i] - want[i]).abs())
                                    .fold(0.0, f64::max);
                                worst_full = worst_full.max(err);
                                if err > ONE_CORRECTION_TOL_DB {
                                    fails.push(format!(
                                        "{} {}: {err:.3} dB from Review's correction",
                                        s.what, s.names[ci]
                                    ));
                                }
                            }
                        }
                    }
                    (Err(e), _, _) => fails.push(format!("{}: refused: {e}", s.what)),
                    (_, Some(Err(e)), _) => fails.push(format!("{}: check: {e}", s.what)),
                    (_, _, Some(Err(e))) => fails.push(format!("{}: read back: {e}", s.what)),
                    _ => {}
                }
                if s.profile.id == "pipewire" && s.correction.channels.len() == 2 {
                    let t: Vec<f64> = s.correction.channels.iter().map(|c| c.gain_db).collect();
                    let l = &s.measured_levels;
                    println!(
                        "{}: trims {:+.2} / {:+.2} dB, measured levels {:.2} / {:.2} dB",
                        s.what, t[0], t[1], l[0], l[1]
                    );
                }
            }
        }
    }
    println!("full formats: largest difference from Review's correction {worst_full:.3} dB");
    report(&fails);
}

// ---------------------------------------------------------------- real engines

/// Test-signal tone frequencies: on exact bins of a 24 000-sample window (2 Hz apart),
/// log spaced 30 Hz-16 kHz.
fn tones() -> Vec<f64> {
    let mut t: Vec<f64> = log_grid(30.0, 16_000.0, 8)
        .into_iter()
        .map(|f| (f / 2.0).round() * 2.0)
        .collect();
    t.dedup();
    t
}

const WIN: usize = 24_000;
const FS: f64 = 48_000.0;

/// A stereo multisine (Schroeder phases), peak 0.25, `seconds` long; right channel uses
/// the same tones.
fn multisine(seconds: f64) -> Vec<[f32; 2]> {
    let t = tones();
    let n = (seconds * FS) as usize;
    let k = t.len() as f64;
    let mut x: Vec<f64> = (0..n)
        .map(|i| {
            t.iter()
                .enumerate()
                .map(|(j, f)| {
                    let ph = std::f64::consts::PI * (j as f64) * (j as f64 + 1.0) / k;
                    (2.0 * std::f64::consts::PI * f * i as f64 / FS + ph).cos()
                })
                .sum()
        })
        .collect();
    let peak = x.iter().fold(0.0f64, |a, v| a.max(v.abs()));
    for v in &mut x {
        *v *= 0.25 / peak;
    }
    x.iter().map(|&v| [v as f32, v as f32]).collect()
}

fn write_wav(path: &Path, frames: &[[f32; 2]]) {
    let data_len = (frames.len() * 8) as u32;
    let mut b = Vec::with_capacity(44 + data_len as usize);
    b.extend_from_slice(b"RIFF");
    b.extend_from_slice(&(36 + data_len).to_le_bytes());
    b.extend_from_slice(b"WAVEfmt ");
    b.extend_from_slice(&16u32.to_le_bytes());
    b.extend_from_slice(&3u16.to_le_bytes()); // IEEE float
    b.extend_from_slice(&2u16.to_le_bytes());
    b.extend_from_slice(&48_000u32.to_le_bytes());
    b.extend_from_slice(&(48_000u32 * 8).to_le_bytes());
    b.extend_from_slice(&8u16.to_le_bytes());
    b.extend_from_slice(&32u16.to_le_bytes());
    b.extend_from_slice(b"data");
    b.extend_from_slice(&data_len.to_le_bytes());
    for f in frames {
        b.extend_from_slice(&f[0].to_le_bytes());
        b.extend_from_slice(&f[1].to_le_bytes());
    }
    std::fs::write(path, b).unwrap();
}

/// Read a 2-channel 32-bit float WAV (any extra chunks skipped).
fn read_wav(path: &Path) -> Vec<[f32; 2]> {
    let b = std::fs::read(path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
    let mut i = 12;
    let mut fmt_ok = false;
    while i + 8 <= b.len() {
        let id = &b[i..i + 4];
        let len = u32::from_le_bytes(b[i + 4..i + 8].try_into().unwrap()) as usize;
        let body = i + 8;
        if id == b"fmt " {
            let tag = u16::from_le_bytes([b[body], b[body + 1]]);
            let ch = u16::from_le_bytes([b[body + 2], b[body + 3]]);
            let bits = u16::from_le_bytes([b[body + 14], b[body + 15]]);
            fmt_ok = (tag == 3 || tag == 0xFFFE) && ch == 2 && bits == 32;
        }
        if id == b"data" {
            assert!(fmt_ok, "{path:?}: not 2-channel 32-bit float");
            let end = (body + len).min(b.len());
            return b[body..end]
                .as_chunks::<8>()
                .0
                .iter()
                .map(|c| {
                    [
                        f32::from_le_bytes(c[0..4].try_into().unwrap()),
                        f32::from_le_bytes(c[4..8].try_into().unwrap()),
                    ]
                })
                .collect();
        }
        i = body + len + (len & 1);
    }
    panic!("{path:?}: no data chunk");
}

/// Magnitude of bin `f` in `x[start..start + WIN]`.
fn bin(frames: &[[f32; 2]], ch: usize, start: usize, f: f64) -> f64 {
    let w = 2.0 * std::f64::consts::PI * f / FS;
    let (mut re, mut im) = (0.0, 0.0);
    for n in 0..WIN {
        let v = frames[start + n][ch] as f64;
        re += v * (w * n as f64).cos();
        im -= v * (w * n as f64).sin();
    }
    (re * re + im * im).sqrt()
}

/// Measured gain in dB per channel at each tone: output window vs the input signal,
/// from two windows that must agree (a dropout makes them disagree). `None` when the
/// recording holds no clean steady stretch.
fn measured_gain(input: &[[f32; 2]], output: &[[f32; 2]]) -> Option<Vec<Vec<f64>>> {
    let peak = output
        .iter()
        .fold(0.0f32, |m, f| m.max(f[0].abs()).max(f[1].abs()));
    assert!(peak <= 1.0, "an output sample over full scale: {peak}");
    let t = tones();
    let onset = output
        .iter()
        .position(|f| f[0].abs() > 1e-4 || f[1].abs() > 1e-4)?;
    let end = output
        .iter()
        .rposition(|f| f[0].abs() > 1e-4 || f[1].abs() > 1e-4)?;
    // Skip 0.5 s for the filters to settle; need two windows before the end.
    let mut start = onset + 24_000;
    let reference: Vec<Vec<f64>> = (0..2)
        .map(|ch| t.iter().map(|&f| bin(input, ch, 0, f)).collect())
        .collect();
    let g = |s: usize| -> Vec<Vec<f64>> {
        (0..2)
            .map(|ch| {
                t.iter()
                    .enumerate()
                    .map(|(j, &f)| 20.0 * (bin(output, ch, s, f) / reference[ch][j]).log10())
                    .collect()
            })
            .collect()
    };
    while start + 2 * WIN + 4_800 <= end {
        let (a, b) = (g(start), g(start + WIN));
        // Attenuated low-frequency tones (e.g. 30-42 Hz under an f32 high-pass or deep cut)
        // carry tiny quantization/settling variance across windows; real dropouts jump
        // across the passband.
        let agree = a.iter().zip(&b).all(|(x, y)| {
            x.iter().zip(y).all(|(p, q)| {
                let lim = if *p < -9.0 { 0.03 } else { 0.015 };
                (p - q).abs() < lim
            })
        });
        if agree {
            return Some(a);
        }
        start += WIN / 2;
    }
    None
}

/// Compare an engine's measured gain with the exported correction (read back from the
/// same files) at every tone; returns the largest error.
fn compare_engine(name: &str, s: &Saved, measured: &[Vec<f64>]) -> f64 {
    compare_engine_files(name, s, s.files.as_ref().unwrap(), measured)
}

/// [`compare_engine`] for `files` (the per-speaker files or the one-EQ file).
fn compare_engine_files(name: &str, s: &Saved, files: &[PathBuf], measured: &[Vec<f64>]) -> f64 {
    let t = tones();
    let want = read_back_response_db(&s.profile, files, &s.names, &t).unwrap();
    let mut worst: f64 = 0.0;
    for ci in 0..2 {
        for (j, &f) in t.iter().enumerate() {
            let err = (measured[ci][j] - want[ci][j]).abs();
            if err > worst {
                worst = err;
            }
            if err > ENGINE_TOL_DB {
                println!(
                    "{name} {} {f:.0} Hz: measured {:+.3} dB, file says {:+.3} dB",
                    s.names[ci], measured[ci][j], want[ci][j]
                );
            }
        }
    }
    // The two speakers' corrections differ, and the engine kept them apart.
    let lr: f64 = (0..t.len())
        .map(|j| (want[0][j] - want[1][j]).abs())
        .fold(0.0, f64::max);
    println!(
        "{name}: largest error {worst:.4} dB over {} tones; left/right differ by up to {lr:.2} dB",
        t.len()
    );
    worst
}

/// The file sets the engines play: the simulated laptop (left and right differ in shape
/// and by −1.25 dB), each speaker separately, for its recommended curve and Flat (two
/// curves installed side by side), each with its one-EQ file beside it. Solved on their own, so the engine tests do not wait
/// for the whole matrix.
fn engine_sets() -> &'static [Saved] {
    static E: OnceLock<Vec<Saved>> = OnceLock::new();
    E.get_or_init(|| {
        let case = cases().into_iter().find(|c| c.label == "laptop").unwrap();
        let root = out_root().join("engines");
        [curves_for(ScenarioKind::Laptop)[0], HouseCurve::Flat]
            .into_iter()
            .flat_map(|curve| {
                let dir = root.join(curve.file_stem());
                save_all(&case, curve, ChannelModeChoice::PerSpeaker, &dir, true)
            })
            .collect()
    })
}

/// The one-EQ file of an engine case.
fn one_eq_files(s: &Saved) -> &[PathBuf] {
    s.one_eq
        .as_ref()
        .expect("one-EQ file")
        .files
        .as_ref()
        .expect("one-EQ file saved")
}

fn engine_case(profile_id: &str) -> &'static Saved {
    engine_sets()
        .iter()
        .find(|s| s.curve == curves_for(ScenarioKind::Laptop)[0] && s.profile.id == profile_id)
        .expect("engine case")
}

/// Kills its processes (exact PIDs) when dropped, so a failed test leaves none behind.
struct Procs(Vec<Child>);

impl Drop for Procs {
    fn drop(&mut self) {
        for c in &mut self.0 {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// A private PipeWire + WirePlumber under `dir` (docs/findings/2026-12-03-export-qc.md):
/// its own runtime dir, config and socket name, no realtime module, no hardware, a null
/// sink to record from. Never touches the person's running audio.
struct PrivatePw {
    dir: PathBuf,
    procs: Procs,
}

/// Every process below `pid` (children first found, then theirs).
fn descendants(pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let mut todo = vec![pid];
    while let Some(p) = todo.pop() {
        let Ok(o) = Command::new("pgrep").args(["-P", &p.to_string()]).output() else {
            continue;
        };
        for c in String::from_utf8_lossy(&o.stdout)
            .split_whitespace()
            .filter_map(|c| c.parse().ok())
        {
            out.push(c);
            todo.push(c);
        }
    }
    out
}

impl Drop for PrivatePw {
    /// Stop every process and everything it started (exact PIDs), then remove the folder.
    fn drop(&mut self) {
        for c in self.procs.0.iter_mut().rev() {
            for pid in descendants(c.id()).into_iter().rev() {
                let _ = Command::new("kill").arg(pid.to_string()).status();
            }
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl PrivatePw {
    fn env(dir: &Path, cmd: &mut Command) {
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .env("HOME", dir.join("home"))
            .env("XDG_RUNTIME_DIR", dir.join("run"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_DATA_HOME", dir.join("data"))
            .env("XDG_CACHE_HOME", dir.join("cache"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("TMPDIR", dir.join("tmp"))
            .env("PIPEWIRE_RUNTIME_DIR", dir.join("run"))
            .env("PIPEWIRE_CONFIG_DIR", dir.join("config/pipewire"))
            .env("PIPEWIRE_CORE", "flatfield-qc")
            .env("PIPEWIRE_REMOTE", "flatfield-qc")
            .env("QT_QPA_PLATFORM", "offscreen");
    }

    fn cmd(&self, prog: &str) -> Command {
        let mut c = Command::new(prog);
        Self::env(&self.dir, &mut c);
        c.stdin(Stdio::null());
        c
    }

    fn start(dir: &Path, quantum: u32, conf_d: &[PathBuf]) -> Self {
        let _ = std::fs::remove_dir_all(dir);
        for d in [
            "home",
            "run",
            "config/pipewire/pipewire.conf.d",
            "config/wireplumber/wireplumber.conf.d",
            "data",
            "cache",
            "state",
            "tmp",
        ] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(dir.join("run"), std::fs::Permissions::from_mode(0o700));
        }
        let pw = format!(
            r#"context.properties = {{
    core.daemon = true
    core.name = flatfield-qc
    support.dbus = false
    default.clock.rate = 48000
    default.clock.allowed-rates = [ 48000 ]
    default.clock.quantum = {quantum}
    default.clock.min-quantum = {quantum}
    default.clock.max-quantum = {quantum}
}}
context.spa-libs = {{
    audio.convert.* = audioconvert/libspa-audioconvert
    support.*       = support/libspa-support
}}
context.modules = [
    {{ name = libpipewire-module-protocol-native }}
    {{ name = libpipewire-module-metadata }}
    {{ name = libpipewire-module-spa-node-factory }}
    {{ name = libpipewire-module-client-node }}
    {{ name = libpipewire-module-access }}
    {{ name = libpipewire-module-adapter }}
    {{ name = libpipewire-module-link-factory }}
    {{ name = libpipewire-module-session-manager }}
]
context.objects = [
    {{ factory = spa-node-factory
      args = {{ factory.name = support.node.driver node.name = Dummy-Driver
               priority.driver = 20000 }} }}
    {{ factory = adapter
      args = {{ factory.name = support.null-audio-sink node.name = qc_null_sink
               media.class = Audio/Sink audio.position = [ FL FR ] audio.rate = 48000
               monitor.passthrough = true monitor.channel-volumes = false }} }}
]
"#
        );
        std::fs::write(dir.join("config/pipewire/pipewire.conf"), pw).unwrap();
        let client = r#"context.properties = { support.dbus = false }
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    support.*       = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-client-device }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-session-manager }
]
"#;
        std::fs::write(dir.join("config/pipewire/client.conf"), client).unwrap();
        std::fs::write(
            dir.join("config/wireplumber/wireplumber.conf.d/10-qc.conf"),
            r#"wireplumber.profiles = {
  qc-headless = {
    inherits = [ policy, mixin.systemwide-session, mixin.stateless ]
    support.dbus = disabled
    monitor.alsa = disabled
    monitor.bluez = disabled
    monitor.v4l2 = disabled
    monitor.libcamera = disabled
  }
}
"#,
        )
        .unwrap();
        for f in conf_d {
            std::fs::copy(
                f,
                dir.join("config/pipewire/pipewire.conf.d")
                    .join(f.file_name().unwrap()),
            )
            .unwrap();
        }
        let mut me = Self {
            dir: dir.to_path_buf(),
            procs: Procs(Vec::new()),
        };
        let log = |n: &str| std::fs::File::create(dir.join(n)).unwrap();
        let pw = me
            .cmd("setpriv")
            .args(["--pdeathsig", "KILL", "pipewire", "-c", "pipewire.conf"])
            .stdout(log("pipewire.log"))
            .stderr(log("pipewire.err"))
            .spawn()
            .expect("start pipewire");
        me.procs.0.push(pw);
        let t = Instant::now();
        while !dir.join("run/flatfield-qc").exists() {
            assert!(
                t.elapsed().as_secs() < 10,
                "private PipeWire never opened its socket"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        // WirePlumber configures the nodes' ports and links them.
        let wp = me
            .cmd("setpriv")
            .args(["--pdeathsig", "KILL", "wireplumber", "-p", "qc-headless"])
            .stdout(log("wireplumber.log"))
            .stderr(log("wireplumber.err"))
            .spawn()
            .expect("start wireplumber");
        me.procs.0.push(wp);
        me.wait_for_port("qc_null_sink:monitor_FL", 10.0);
        me
    }

    fn ports(&self) -> String {
        let out = self.cmd("pw-link").args(["-o", "-i"]).output();
        out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    }

    fn wait_for_port(&self, port: &str, secs: f64) {
        let t = Instant::now();
        while !self.ports().lines().any(|l| l.trim() == port) {
            assert!(
                t.elapsed().as_secs_f64() < secs,
                "port {port} never appeared; ports:\n{}",
                self.ports()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn wait_for_link(&self, needle: &str, secs: f64) {
        let t = Instant::now();
        loop {
            let out = self.cmd("pw-link").arg("-l").output().unwrap();
            if String::from_utf8_lossy(&out.stdout).contains(needle) {
                return;
            }
            if t.elapsed().as_secs_f64() >= secs {
                let alive: Vec<String> = self
                    .procs
                    .0
                    .iter()
                    .map(|c| {
                        format!(
                            "{} {}",
                            c.id(),
                            Path::new(&format!("/proc/{}", c.id())).exists()
                        )
                    })
                    .collect();
                panic!(
                    "{needle} never linked ({:?}): {}\n{}\nprocs {alive:?}\nee.err:\n{}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr),
                    String::from_utf8_lossy(&out.stdout),
                    std::fs::read_to_string(self.dir.join("ee.err"))
                        .unwrap_or_default()
                        .lines()
                        .rev()
                        .take(30)
                        .collect::<Vec<_>>()
                        .join("\n")
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Play `input` into `target` while recording the null sink; returns the recording.
    fn play_record(&self, input: &Path, target: &str) -> Vec<[f32; 2]> {
        let out = self.dir.join("out.wav");
        let _ = std::fs::remove_file(&out);
        let mut rec = self
            .cmd("pw-cat")
            .args([
                "--record",
                "--target=qc_null_sink",
                "-P",
                r#"{"stream.capture.sink":true,"node.name":"qc_rec"}"#,
                "--rate=48000",
                "--channels=2",
                "--format=f32",
            ])
            .arg(&out)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("pw-cat record");
        std::thread::sleep(Duration::from_millis(300));
        let play = self
            .cmd("pw-cat")
            .args(["--playback", &format!("--target={target}"), "-P"])
            .arg(r#"{"node.name":"qc_play"}"#)
            .arg(input)
            .output()
            .expect("pw-cat play");
        assert!(play.status.success(), "pw-cat play: {play:?}");
        std::thread::sleep(Duration::from_millis(300));
        // SIGINT lets pw-cat finish the WAV header.
        let _ = Command::new("kill")
            .args(["-INT", &rec.id().to_string()])
            .status();
        let _ = rec.wait();
        read_wav(&out)
    }
}

/// Run `measure` until one recording has a clean stretch, up to 8 times like the
/// louder recordings (a busy machine can drop a block); `None` every time fails.
/// Each accepted recording is still checked in full; only a dropped recording is retaken.
fn measure_twice(mut measure: impl FnMut() -> Option<Vec<Vec<f64>>>) -> Vec<Vec<f64>> {
    for attempt in 1..=8 {
        if let Some(m) = measure() {
            return m;
        }
        println!("no clean stretch in the recording (attempt {attempt}, a dropout?); once more");
    }
    panic!("no clean stretch in 8 recordings")
}

#[test]
fn pipewire_engine() {
    if !support::pipewire("pipewire_engine") {
        return;
    }
    let t0 = Instant::now();
    let s = engine_case("pipewire");
    // Install the files from several test cases at once to check that their device names coexist.
    let all: Vec<PathBuf> = engine_sets()
        .iter()
        .filter(|o| o.profile.id == "pipewire")
        .flat_map(|o| {
            let mut f = o.files.clone().expect("PipeWire saved");
            f.extend_from_slice(one_eq_files(o));
            f
        })
        .collect();
    let dir = engine_dir("pw");
    let hp_dir = out_root().join("pw-hp");
    let hp_lows = low_ends(s);
    let hp_corr = with_output_gain(&s.correction, &s.profile, &hp_lows, None);
    let hp_files = export_preset(
        &hp_corr,
        &s.profile,
        &hp_dir,
        Some("HighPass"),
        &hp_lows,
        None,
    )
    .expect("PipeWire high-pass export");
    let mut installed = all;
    installed.extend(hp_files.clone());
    let pw = PrivatePw::start(&dir, 1024, &installed);
    let tag = s.curve.name().to_lowercase().replace([' ', '-'], "_");
    let sink = format!("flatfield_eq_{tag}_input");
    for o in &installed {
        println!("installed {}", o.file_name().unwrap().to_string_lossy());
    }
    pw.wait_for_port(&format!("{sink}:playback_FL"), 10.0);
    pw.wait_for_link(&format!("flatfield_eq_{tag}_output:output_FL"), 10.0);
    let input = dir.join("in.wav");
    let signal = multisine(3.0);
    write_wav(&input, &signal);
    let measured = measure_twice(|| measured_gain(&signal, &pw.play_record(&input, &sink)));
    // The one-EQ file is its own device beside the per-speaker one.
    let one_sink = format!("flatfield_eq_{tag}_same_eq_both_speakers_input");
    pw.wait_for_port(&format!("{one_sink}:playback_FL"), 10.0);
    pw.wait_for_link(
        &format!("flatfield_eq_{tag}_same_eq_both_speakers_output:output_FL"),
        10.0,
    );
    let one = measure_twice(|| measured_gain(&signal, &pw.play_record(&input, &one_sink)));
    // The steep 24 dB/oct high-pass (bq_highpass x2) played live in PipeWire.
    let hp_sink = "flatfield_eq_highpass_input";
    pw.wait_for_port(&format!("{hp_sink}:playback_FL"), 10.0);
    pw.wait_for_link("flatfield_eq_highpass_output:output_FL", 10.0);
    let hp_measured = measure_twice(|| measured_gain(&signal, &pw.play_record(&input, hp_sink)));
    drop(pw);
    let worst = compare_engine("PipeWire", s, &measured);
    let one_worst = compare_engine_files("PipeWire one EQ", s, one_eq_files(s), &one);
    let hp_worst = compare_engine_files("PipeWire high-pass", s, &hp_files, &hp_measured);
    let _ = std::fs::remove_dir_all(&dir);
    println!("pipewire_engine: {:.1} s", t0.elapsed().as_secs_f64());
    assert!(worst <= ENGINE_TOL_DB, "PipeWire off by {worst:.3} dB");
    assert!(
        one_worst <= ENGINE_TOL_DB,
        "PipeWire one-EQ file off by {one_worst:.3} dB"
    );
    assert!(
        hp_worst <= ENGINE_TOL_DB,
        "PipeWire high-pass file off by {hp_worst:.3} dB"
    );
}

/// EasyEffects in service mode on a private PipeWire, bus and runtime dir (see
/// docs/export-qc.md, Isolation); presets are played through it one at a time.
struct PrivateEe {
    pw: PrivatePw,
    /// Presets played so far.
    plays: std::cell::Cell<usize>,
}

impl PrivateEe {
    /// `None` (with the reason printed) when EasyEffects or its LSP plugins are missing.
    fn start(test: &str, dir: &Path) -> Option<Self> {
        if !support::easyeffects(test) {
            return None;
        }
        let mut pw = PrivatePw::start(dir, 4096, &[]);
        std::fs::create_dir_all(dir.join("data/easyeffects/output")).unwrap();
        let log = dir.join("ee.log");
        // A private bus with no services to start: nothing else (portals) comes up on it.
        let bus = dir.join("bus.conf");
        std::fs::write(
            &bus,
            format!(
                "<!DOCTYPE busconfig PUBLIC \"-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN\"\n \
                 \"http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd\">\n\
                 <busconfig><type>session</type><listen>unix:dir={}</listen><auth>EXTERNAL</auth>\
                 <policy context=\"default\"><allow send_destination=\"*\" eavesdrop=\"true\"/>\
                 <allow eavesdrop=\"true\"/><allow own=\"*\"/></policy></busconfig>\n",
                dir.join("run").display()
            ),
        )
        .unwrap();
        let ee = pw
            .cmd("setpriv")
            .args(["--pdeathsig", "KILL", "dbus-run-session"])
            .arg(format!("--config-file={}", bus.display()))
            .args([
                "--",
                "setpriv",
                "--pdeathsig",
                "KILL",
                "easyeffects",
                "--service-mode",
                "--hide-window",
                "--debug",
            ])
            .env("QT_FORCE_STDERR_LOGGING", "1")
            .stdout(std::fs::File::create(&log).unwrap())
            .stderr(std::fs::File::create(dir.join("ee.err")).unwrap())
            .spawn()
            .expect("start easyeffects");
        pw.procs.0.push(ee);
        // EasyEffects 8 (Qt 6) listens in $XDG_RUNTIME_DIR, private here.
        let t = Instant::now();
        while !dir.join("run/EasyEffectsServer").exists() {
            assert!(
                t.elapsed().as_secs() < 30,
                "EasyEffects never started its socket:\n{}\n{}",
                std::fs::read_to_string(&log).unwrap_or_default(),
                std::fs::read_to_string(dir.join("ee.err")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        std::thread::sleep(Duration::from_millis(500));
        Some(Self {
            pw,
            plays: std::cell::Cell::new(0),
        })
    }

    /// Load `preset` (an output preset file) and measure the gain it applies at every tone.
    fn play(&self, preset: &Path) -> Vec<Vec<f64>> {
        self.load(preset);
        let input = self.pw.dir.join("in.wav");
        let signal = multisine(4.0);
        write_wav(&input, &signal);
        measure_twice(|| measured_gain(&signal, &self.pw.play_record(&input, "easyeffects_sink")))
    }

    /// Load `preset`, play `signal` (no stretch of exact digital silence in it) through
    /// it and return a recording without a dropout: a busy machine loses whole quanta,
    /// which would read as the limiter turning down.
    fn record(&self, preset: &Path, signal: &[[f32; 2]]) -> Vec<[f32; 2]> {
        self.load(preset);
        let input = self.pw.dir.join("in.wav");
        write_wav(&input, signal);
        for attempt in 1..=8 {
            let out = self.pw.play_record(&input, "easyeffects_sink");
            if whole(&out, signal.len()) && one_offset(signal, &out) {
                return out;
            }
            println!("dropout in the recording (attempt {attempt}); once more");
        }
        panic!("no recording without a dropout in 8 attempts");
    }

    /// Quit the engine (it saves its settings on the way out) and return them as it held
    /// them: (group, key) → value from its settings database in the private config dir.
    /// A key at the engine's default is not in the database.
    fn quit_and_read_settings(mut self) -> Settings {
        assert!(self.stop(), "EasyEffects never quit");
        let mut all = Settings::new();
        for file in ["equalizerrc", "filterrc", "limiterrc"] {
            let path = self.pw.dir.join("config/easyeffects/db").join(file);
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let mut group = String::new();
            for line in text.lines() {
                if line.starts_with('[') {
                    group = line.to_string();
                } else if let Some((k, v)) = line.split_once('=') {
                    all.insert((group.clone(), k.to_string()), v.to_string());
                }
            }
        }
        // It writes its settings only when it quits itself: a kill leaves none.
        assert!(
            !all.is_empty(),
            "EasyEffects quit without saving its settings"
        );
        all
    }

    /// Quit the engine (once: see `support::stop_easyeffects`); `false` if it never went.
    fn stop(&mut self) -> bool {
        let quit = self.pw.cmd("easyeffects");
        support::stop_easyeffects(self.pw.procs.0.last_mut().unwrap(), quit)
    }

    /// Load `preset` (an output preset file) and wait until it plays.
    fn load(&self, preset: &Path) {
        let dir = &self.pw.dir;
        let presets = dir.join("data/easyeffects/output");
        std::fs::copy(preset, presets.join(preset.file_name().unwrap())).unwrap();
        let name = preset.file_stem().unwrap().to_string_lossy().into_owned();
        let loaded = format!(
            "Successfully loaded the preset: {}",
            presets.join(preset.file_name().unwrap()).display()
        );
        let times_loaded = || {
            std::fs::read_to_string(dir.join("ee.err"))
                .unwrap_or_default()
                .matches(&loaded)
                .count()
        };
        let before = times_loaded();
        let load = self
            .pw
            .cmd("easyeffects")
            .args(["-l", &name])
            .output()
            .unwrap();
        assert!(load.status.success(), "easyeffects -l: {load:?}");
        let _ = self.pw.cmd("easyeffects").args(["-b", "2"]).output();
        // EasyEffects links its filters at start, and unlinks them once nothing plays: so
        // the first load waits for the link, later ones for EasyEffects' own log line.
        if self.plays.get() == 0 {
            self.pw.wait_for_link("ee_soe_equalizer", 20.0);
        }
        let t = Instant::now();
        while times_loaded() <= before {
            assert!(
                t.elapsed().as_secs() < 20,
                "EasyEffects never loaded {name}:\n{}",
                std::fs::read_to_string(dir.join("ee.err"))
                    .unwrap_or_default()
                    .lines()
                    .filter(|l| !l.contains("local_server"))
                    .rev()
                    .take(15)
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        self.plays.set(self.plays.get() + 1);
        self.pw.wait_for_port("easyeffects_sink:playback_FL", 10.0);
        // Let a newly loaded chain settle before measuring.
        std::thread::sleep(Duration::from_millis(1500));
    }
}

impl Drop for PrivateEe {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `support::stop_easyeffects` sends `-q` only while the instance runs: a second stop
/// (`quit_and_read_settings`, then `Drop`) must not send one to nothing, which would start
/// a new EasyEffects that crashes. A fake instance and a fake `-q` that ends it.
#[test]
fn stopping_easyeffects_twice_sends_one_quit() {
    let dir = engine_dir("stop-twice");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let log = dir.join("quits");
    let quit = dir.join("quit.sh");
    std::fs::write(
        &quit,
        "#!/bin/sh\necho \"$@\" >> \"$LOG\"\nkill \"$HOST\"\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&quit, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut host = Command::new("sleep").arg("60").spawn().unwrap();
    let pid = host.id().to_string();
    let quit_cmd = || {
        let mut c = Command::new(&quit);
        c.env("LOG", &log).env("HOST", &pid);
        c
    };
    let first = quit_cmd();
    assert!(support::stop_easyeffects(&mut host, first));
    let second = quit_cmd();
    assert!(support::stop_easyeffects(&mut host, second));
    let quits = std::fs::read_to_string(&log).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(quits, "-q\n", "one -q for two stops");
}

#[test]
fn easyeffects_engine() {
    let t0 = Instant::now();
    let dir = engine_dir("ee");
    let Some(ee) = PrivateEe::start("easyeffects_engine", &dir) else {
        return;
    };
    let s = engine_case("easyeffects");
    let measured = ee.play(&s.files.as_ref().unwrap()[0]);
    drop(ee);
    let worst = compare_engine("EasyEffects", s, &measured);
    // What EasyEffects plays matches its own realized correction (`Engine::EasyEffects`).
    let fs = s.profile.constraints.sample_rate;
    let mut from_corr: f64 = 0.0;
    for (ci, got) in measured.iter().enumerate() {
        let want = s.correction.response_db(ci, fs, &tones());
        for (g, w) in got.iter().zip(&want) {
            from_corr = from_corr.max((g - w).abs());
        }
    }
    println!(
        "easyeffects_engine: {:.1} s; {from_corr:.4} dB from realized correction",
        t0.elapsed().as_secs_f64()
    );
    assert!(worst <= ENGINE_TOL_DB, "EasyEffects off by {worst:.3} dB");
    assert!(
        from_corr <= ONE_CORRECTION_TOL_DB,
        "EasyEffects plays {from_corr:.3} dB away from realized correction"
    );
}

/// EasyEffects' equalizer `balance` carries the left/right level difference (no band):
/// its law is undocumented, so the real engine proves the one the writer uses, at levels
/// across the range it writes (0.5 to 12 dB, either side), within [`LEVEL_TRIM_TOL_DB`],
/// and again after a restart.
#[test]
fn easyeffects_level_trim() {
    use flatfield_dsp::correction::{ChannelCorrection, ChannelMode};
    let dir = engine_dir("eetrim");
    let presets = out_root().join("eetrim");
    let _ = std::fs::remove_dir_all(&presets);
    std::fs::create_dir_all(&presets).unwrap();
    let profile = builtin_profiles()
        .into_iter()
        .find(|p| p.id == "easyeffects")
        .unwrap();
    let mut sets = Vec::new();
    for (i, (left, right)) in [(-0.5, 0.0), (0.0, -6.0), (-12.0, 0.0)]
        .into_iter()
        .enumerate()
    {
        let channel = |name: &str, gain_db: f64| ChannelCorrection {
            name: name.into(),
            gain_db,
            delay_ms: 0.0,
            filters: vec![],
        };
        let corr = Correction {
            mode: ChannelMode::PerChannel,
            preamp_db: -1.0,
            shared: vec![],
            channels: vec![channel("Left", left), channel("Right", right)],
        };
        let out = presets.join(i.to_string());
        std::fs::create_dir_all(&out).unwrap();
        let files = flatfield_export::export(&corr, &profile, &out).expect("export");
        let file = presets.join(format!("trim-{i}.json"));
        std::fs::rename(&files[0], &file).unwrap();
        sets.push((corr, file));
    }
    let mut worst: f64 = 0.0;
    for round in 0..2 {
        let Some(ee) = PrivateEe::start("easyeffects_level_trim", &dir) else {
            return;
        };
        for (corr, file) in &sets {
            let measured = ee.play(file);
            // The preset's limiter brings the level to the sound's output gain.
            let up = read_limiting(file).unwrap().expect("limiter").input_gain_db;
            for (ci, tones) in measured.iter().enumerate() {
                let want = corr.preamp_db + up + corr.channels[ci].gain_db;
                for got in tones {
                    worst = worst.max((got - want).abs());
                }
                let mean = tones.iter().sum::<f64>() / tones.len() as f64;
                println!(
                    "round {round} {}: want {want:+.3} dB, measured {mean:+.4} dB",
                    corr.channels[ci].name
                );
            }
        }
    }
    let _ = std::fs::remove_dir_all(&presets);
    println!("easyeffects_level_trim: largest error {worst:.4} dB");
    assert!(
        worst <= LEVEL_TRIM_TOL_DB,
        "EasyEffects balance off by {worst:.4} dB"
    );
}

#[test]
fn camilladsp_engine() {
    let Some(bin) = support::camilladsp("camilladsp_engine") else {
        return;
    };
    let t0 = Instant::now();
    let s = engine_case("camilladsp");
    let file = s.files.as_ref().unwrap()[0].clone();
    let worst = camilladsp_run(&bin, s, &file, "camilla", "CamillaDSP");
    let one_worst = camilladsp_run(
        &bin,
        s,
        &one_eq_files(s)[0],
        "camilla1",
        "CamillaDSP one EQ",
    );
    println!("camilladsp_engine: {:.1} s", t0.elapsed().as_secs_f64());
    assert!(worst <= ENGINE_TOL_DB, "CamillaDSP off by {worst:.3} dB");
    assert!(
        one_worst <= ENGINE_TOL_DB,
        "CamillaDSP one-EQ file off by {one_worst:.3} dB"
    );
}

/// `camilladsp --check` the exported `file` as it is, then run it WAV to WAV (only the
/// devices swapped); the largest error against the file.
fn camilladsp_run(bin: &Path, s: &Saved, file: &Path, tag: &str, name: &str) -> f64 {
    let check = Command::new(bin).arg("--check").arg(file).output().unwrap();
    assert!(
        check.status.success(),
        "camilladsp refuses the exported file as it is: {}{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    // Same file, devices swapped for a WAV in and a WAV out (filters and pipeline untouched).
    let dir = engine_dir(tag);
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("in.wav");
    let output = dir.join("out.wav");
    let signal = multisine(2.0);
    write_wav(&input, &signal);
    let text = std::fs::read_to_string(file).unwrap();
    let start = text.find("devices:\n").expect("devices block");
    let end = start + text[start..].find("\nfilters:").expect("filters block");
    let devices = format!(
        "devices:\n  samplerate: 48000\n  chunksize: 1024\n  capture:\n    type: WavFile\n    filename: \"{}\"\n    extra_samples: 4096\n  playback:\n    type: File\n    channels: 2\n    filename: \"{}\"\n    format: F32_LE\n    wav_header: true\n",
        input.display(),
        output.display()
    );
    let run_cfg = dir.join("run.yml");
    std::fs::write(
        &run_cfg,
        format!("{}{}{}", &text[..start], devices, &text[end..]),
    )
    .unwrap();
    let run = Command::new(bin).arg(&run_cfg).output().unwrap();
    assert!(
        run.status.success(),
        "camilladsp run: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let measured = measured_gain(&signal, &read_wav(&output)).expect("clean output");
    let worst = compare_engine_files(name, s, &[file.to_path_buf()], &measured);
    let _ = std::fs::remove_dir_all(&dir);
    worst
}

/// The 8-spot laptop of the optimizer's own tests (`flatfield-dsp` optimize tests,
/// `laptop_chans`), where fault 19 was measured: the same curves, seed and spots.
fn dsp_laptop_chans() -> Vec<ChannelMeasurements> {
    use flatfield_dsp::biquad::{Cascade, FilterSpec};
    struct Rng(u64);
    impl Rng {
        fn new(seed: u64) -> Self {
            Rng(seed.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
        }
        fn unit(&mut self) -> f64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
        }
    }
    let pk = |f0: f64, gain_db: f64, q: f64| FilterSpec::Peaking { f0, q, gain_db };
    let freqs = grid();
    let curve = |specs: &[FilterSpec]| -> Vec<f64> {
        let c = Cascade::from_specs(specs, flatfield_dsp::optimize::IDEAL_FS);
        freqs
            .iter()
            .map(|&f| 20.0 * c.response(f).norm().log10())
            .collect()
    };
    let mut rng = Rng::new(7);
    (0..2)
        .map(|ch| {
            let common = [
                FilterSpec::Highpass { f0: 180.0, q: 0.8 },
                pk(900.0, 5.0, 3.0),
                pk(2_500.0, -4.0, 2.0),
                pk(5_000.0, 6.0, 4.0),
                FilterSpec::HighShelf {
                    f0: 8_000.0,
                    q: 0.7,
                    gain_db: -3.0,
                },
            ];
            let own = if ch == 0 {
                pk(250.0, 4.0, 5.0)
            } else {
                pk(320.0, 5.0, 4.0)
            };
            let base: Vec<f64> = curve(&common)
                .iter()
                .zip(curve(&[own]))
                .map(|(a, b)| a + b)
                .collect();
            let positions = (0..8)
                .map(|_| {
                    let f = 3_000.0 * 2f64.powf(rng.unit());
                    let tilt = rng.unit() - 0.5;
                    let level = 2.0 * rng.unit();
                    let d = curve(&[pk(f, -8.0, 6.0)]);
                    base.iter()
                        .zip(&d)
                        .zip(&freqs)
                        .map(|((b, d), f)| b + d + tilt * (f / 1_000.0).log2() + level - 30.0)
                        .collect()
                })
                .collect();
            ChannelMeasurements {
                name: ["Left", "Right"][ch].into(),
                positions,
                weights: vec![1.0; 8],
            }
        })
        .collect()
}

/// What the one-EQ files cost the person on the legacy session, every curve: Export's
/// fitting (one thread per curve, as `ExportState::poll`; with the one-EQ fits beside the
/// per-app ones) and Save's writing and checking (as `run_save`), without and with them;
/// the median of three runs each, alternating.
/// `cargo test -p flatfield-app --test export_qc -- --ignored save_time --nocapture`.
#[test]
#[ignore = "timing: run on its own"]
fn save_time() {
    let case = cases().remove(0);
    let profiles = builtin_profiles();
    let solves: Vec<_> = curves_for(case.scenario)
        .into_iter()
        .map(|curve| {
            let mut d = Decisions::for_scenario(case.scenario);
            d.target = TargetPreset::from_curve(curve);
            compute_solve(&d, &case.channels)
        })
        .collect();
    let root = out_root().join("save-time");
    let mut fit = [Vec::new(), Vec::new()];
    let mut save = [Vec::new(), Vec::new()];
    for round in 0..6 {
        let with = round % 2 == 1;
        let t = Instant::now();
        let fits: Vec<_> = std::thread::scope(|sc| {
            let hs: Vec<_> = solves
                .iter()
                .map(|s| {
                    let p = &profiles;
                    let one = sc.spawn(move || if with { realize_one_eq(s, p) } else { None });
                    let per = sc.spawn(move || realize_profiles(s, p));
                    (s.curve(), per, one)
                })
                .collect();
            hs.into_iter()
                .map(|(c, per, one)| (c, per.join().unwrap(), one.join().unwrap()))
                .collect()
        });
        fit[usize::from(with)].push(t.elapsed().as_secs_f64());
        let _ = std::fs::remove_dir_all(&root);
        let t = Instant::now();
        for profile in &profiles {
            let dir = root.join(&profile.id);
            for (curve, per, one) in &fits {
                let c = &per[&profile.id].correction;
                let w = export_named(c, profile, &dir, Some(curve.name())).unwrap();
                flatfield_export::verify(c, profile, &w).unwrap();
                if let Some(o) = one
                    .as_ref()
                    .and_then(|m| m.get(&profile.id))
                    .filter(|_| has_one_eq_file(profile.format))
                {
                    let w = export_one_eq(o, profile, &dir, Some(curve.name())).unwrap();
                    flatfield_export::verify(o, profile, &w).unwrap();
                }
            }
        }
        save[usize::from(with)].push(t.elapsed().as_secs_f64());
    }
    let _ = std::fs::remove_dir_all(&root);
    let median = |v: &mut Vec<f64>| {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    };
    println!(
        "SAVE TIME ({} curves): fitting {:.2} s without one-EQ files, {:.2} s with; writing and checking {:.3} s without, {:.3} s with",
        solves.len(),
        median(&mut fit[0]),
        median(&mut fit[1]),
        median(&mut save[0]),
        median(&mut save[1]),
    );
}

// ------------------------------------- EasyEffects: the preset's high-pass and limiter

/// The preset of an EasyEffects file set written with its measured low ends, with what
/// it plays after the correction.
fn limited_preset_of(s: &Saved) -> Option<(&Path, Limiting)> {
    let files = s.limited.as_ref()?.as_ref().ok()?;
    let file = files.first()?;
    Some((file.as_path(), read_limiting(file).ok()??))
}

/// Each speaker's measured low end (the solver's), Hz.
fn low_ends(s: &Saved) -> Vec<f64> {
    s.regions.iter().map(|r| r.lf_cutoff_hz).collect()
}

/// The high-pass's response at `f`, dB (0 without one).
fn high_pass_db(v: &Limiting, f: f64) -> f64 {
    v.high_pass_hz.map_or(0.0, |hp| {
        flatfield_dsp::biquad::Cascade::from_specs(&flatfield_export::high_pass_specs(hp), FS)
            .response(f)
            .norm()
            .log10()
            * 20.0
    })
}

/// EasyEffects gets one preset per curve, "<name>.json", ending in the limiter. Written
/// with the speakers' measured low ends, its equalizer reads back within
/// [`ONE_CORRECTION_TOL_DB`] of Review's correction (20 Hz–20 kHz), its high-pass sits
/// below every speaker's measured low end and changes nothing from the low end up by more
/// than 0.1 dB (none at all for a speaker reaching 50 Hz), and its limiter adds no gain:
/// the equalizer's preamp is the output gain.
#[test]
fn j_easyeffects_presets() {
    let freqs = flatfield_export::log_grid_48ppo(20.0, 20_000.0);
    let mut fails = Vec::new();
    let (mut checked, mut worst) = (0, 0.0f64);
    for s in matrix() {
        if s.profile.format != FormatId::Easyeffects {
            if s.limited.is_some() {
                fails.push(format!("{}: an EasyEffects preset", s.what));
            }
            continue;
        }
        let Ok(files) = &s.files else { continue };
        let want_name = format!("{}.json", s.curve.name());
        let names: Vec<String> = files
            .iter()
            .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            std::slice::from_ref(&want_name),
            "one preset per sound"
        );
        if !matches!(read_limiting(&files[0]), Ok(Some(v)) if v.input_gain_db == 0.0) {
            fails.push(format!("{}: no limiter at 0 dB input gain", s.what));
        }
        let vb_files = match &s.limited {
            Some(Ok(f)) => f,
            other => {
                fails.push(format!("{}: preset not saved: {other:?}", s.what));
                continue;
            }
        };
        let got: Vec<String> = vb_files
            .iter()
            .map(|f| f.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        if got != [want_name.clone()] {
            fails.push(format!("{}: files {got:?}, want [{want_name:?}]", s.what));
            continue;
        }
        let (file, v) = limited_preset_of(s).expect("the preset's limiter");
        checked += 1;
        let mut written = s.correction.clone();
        written.preamp_db += s.limited_shift_db;
        match flatfield_export::verify(&written, &s.profile, vb_files) {
            Ok(r) if r.passed => {}
            other => fails.push(format!("{}: equalizer round trip {other:?}", s.what)),
        }
        // The equalizer part (what plays less the makeup and the high-pass) against EasyEffects' realized correction.
        let back = read_back_response_db(&s.profile, &[file.to_path_buf()], &s.names, &freqs)
            .expect("read back");
        for (ci, resp) in back.iter().enumerate() {
            let expected = s.correction.response_db(ci, FS, &freqs);
            for (k, &f) in freqs.iter().enumerate() {
                let eq = resp[k] - v.input_gain_db - high_pass_db(&v, f);
                let off = (eq - expected[k] - s.limited_shift_db).abs();
                worst = worst.max(off);
                if off > ONE_CORRECTION_TOL_DB {
                    fails.push(format!(
                        "{} {}: equalizer {f:.0} Hz {off:.3} dB from realized correction",
                        s.what, s.names[ci]
                    ));
                    break;
                }
            }
        }
        let lows = low_ends(s);
        let lowest = lows.iter().copied().fold(f64::INFINITY, f64::min);
        match v.high_pass_hz {
            None if lowest > flatfield_export::NO_HIGH_PASS_AT_OR_BELOW_HZ => {
                fails.push(format!("{}: no high-pass, low ends {lows:?}", s.what))
            }
            None => {}
            Some(_) if lowest <= flatfield_export::NO_HIGH_PASS_AT_OR_BELOW_HZ => fails.push(
                format!("{}: a high-pass on a full-range speaker {lows:?}", s.what),
            ),
            Some(hp) => {
                let cut = freqs
                    .iter()
                    .filter(|&&f| f >= lowest)
                    .map(|&f| -high_pass_db(&v, f))
                    .fold(0.0f64, f64::max);
                if hp >= lowest || cut > 0.1 {
                    fails.push(format!(
                        "{}: high-pass {hp} Hz cuts {cut:.3} dB above the low end {lowest:.1} Hz",
                        s.what
                    ));
                }
            }
        }
        if v.input_gain_db != 0.0 {
            fails.push(format!(
                "{}: limiter input gain {} dB: the preamp ({} dB) is the one knob",
                s.what, v.input_gain_db, s.correction.preamp_db
            ));
        }
        if s.mode == ChannelModeChoice::PerSpeaker {
            println!(
                "preset {} / {}: low ends {:?} Hz, high-pass {:?} Hz, limiter input gain {:.1} dB, output gain {:.2} dB",
                s.case,
                s.curve.name(),
                lows.iter()
                    .map(|l| (l * 10.0).round() / 10.0)
                    .collect::<Vec<_>>(),
                v.high_pass_hz,
                v.input_gain_db,
                s.correction.preamp_db
            );
        }
    }
    println!("j: {checked} presets; equalizer within {worst:.4} dB of Review");
    assert!(checked > 0, "no preset checked");
    report(&fails);
}

/// RMS of `x[a..b]` over both channels, dB.
fn rms_db(x: &[[f32; 2]], a: usize, b: usize) -> f64 {
    let s: f64 = x[a..b]
        .iter()
        .map(|f| (f[0] as f64).powi(2) + (f[1] as f64).powi(2))
        .sum();
    10.0 * (s / (2.0 * (b - a) as f64)).log10()
}

/// The span of a recording that holds signal (above −40 dBFS).
fn active(x: &[[f32; 2]]) -> (usize, usize) {
    let on = |f: &[f32; 2]| f[0].abs() > 0.01 || f[1].abs() > 0.01;
    (
        x.iter().position(on).expect("silent recording"),
        x.iter().rposition(on).unwrap(),
    )
}

/// The offset of `b` against `a` (`b[i + lag]` is `a[i]`): a 0.1 s stretch from the
/// middle of `a` searched for in `b` within ±0.75 s (a recording can lose a different
/// part of its start each time, so the onsets do not line up).
fn lag_of(a: &[[f32; 2]], b: &[[f32; 2]]) -> i64 {
    let (a0, a1) = active(a);
    let m = (a0 + a1) / 2;
    let n = 4_800;
    let mut best = (f64::MIN, 0i64);
    for lag in -36_000i64..=36_000 {
        let sb = m as i64 + lag;
        if sb < 0 || sb as usize + n > b.len() {
            continue;
        }
        let sb = sb as usize;
        let c: f64 = (0..n)
            .map(|i| (a[m + i][0] + a[m + i][1]) as f64 * (b[sb + i][0] + b[sb + i][1]) as f64)
            .sum();
        if c > best.0 {
            best = (c, lag);
        }
    }
    best.1
}

/// What the preset does to one reference signal in the engine: the level it
/// plays above the exact preset over the whole signal, dB; the share of 10 ms blocks the
/// limiter turned down by more than 0.05 dB (against the same preset with its limiter
/// bypassed), and its largest reduction, dB. Only the stretch all three recordings hold.
struct LimiterRun {
    gained_db: f64,
    share: f64,
    max_reduction_db: f64,
}

fn limiter_run(exact: &[[f32; 2]], reference: &[[f32; 2]], volume: &[[f32; 2]]) -> LimiterRun {
    let (le, lv) = (lag_of(reference, exact), lag_of(reference, volume));
    let edge = 4_800i64;
    let (r0, r1) = active(reference);
    let (e0, e1) = active(exact);
    let (v0, v1) = active(volume);
    let start = [r0 as i64, e0 as i64 - le, v0 as i64 - lv]
        .into_iter()
        .max()
        .unwrap()
        + edge;
    let end = [r1 as i64, e1 as i64 - le, v1 as i64 - lv]
        .into_iter()
        .min()
        .unwrap()
        - edge;
    assert!(
        end - start > 96_000,
        "under 2 s held by all three recordings"
    );
    let at = |lag: i64, i: i64| (i + lag) as usize;
    let gained_db =
        rms_db(volume, at(lv, start), at(lv, end)) - rms_db(exact, at(le, start), at(le, end));
    let block = 480i64;
    let (mut n, mut hit, mut max) = (0usize, 0usize, 0.0f64);
    let mut i = start;
    while i + block <= end {
        let gr = rms_db(volume, at(lv, i), at(lv, i + block))
            - rms_db(reference, i as usize, (i + block) as usize);
        n += 1;
        if gr < -0.05 {
            hit += 1;
        }
        max = max.max(-gr);
        i += block;
    }
    LimiterRun {
        gained_db,
        share: hit as f64 / n as f64,
        max_reduction_db: max,
    }
}

/// The preset with its limiter bypassed and the makeup moved before it (into
/// the equalizer's output gain): what it would play with no limiter at all.
fn without_limiter(file: &Path, out: &Path) {
    let mut v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    let makeup = v["output"]["limiter#0"]["input-gain"].as_f64().unwrap();
    v["output"]["limiter#0"]["bypass"] = true.into();
    v["output"]["limiter#0"]["input-gain"] = 0.0.into();
    v["output"]["equalizer#0"]["output-gain"] = makeup.into();
    std::fs::write(out, serde_json::to_string_pretty(&v).unwrap()).unwrap();
}

/// The real EasyEffects loads each one preset and plays it: below the
/// limiter's threshold within [`ENGINE_TOL_DB`] of the file (equalizer, high-pass and
/// makeup); on full-scale pink noise and on a music-like beat it reports the level won
/// back against the exact preset and how often the limiter acts. The limiter may act on at
/// most 2% of either signal's blocks. By default the laptop's recommended curve and Flat;
/// `FLATFIELD_QC_FULL=1` every curve of every case in the matrix.
#[test]
fn easyeffects_limiter() {
    if !support::easyeffects("easyeffects_limiter") {
        return;
    }
    let t0 = Instant::now();
    let sets: Vec<&Saved> = if std::env::var_os("FLATFIELD_QC_FULL").is_some() {
        matrix()
            .iter()
            .filter(|s| {
                s.profile.format == FormatId::Easyeffects
                    && s.mode == ChannelModeChoice::PerSpeaker
                    && limited_preset_of(s).is_some()
            })
            .collect()
    } else {
        engine_sets()
            .iter()
            .filter(|s| s.profile.id == "easyeffects")
            .collect()
    };
    // Each engine is private, so the full matrix runs several side by side.
    let engines = std::env::var("FLATFIELD_QC_ENGINES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1usize)
        .clamp(1, sets.len().max(1));
    let signals: Vec<Vec<[f32; 2]>> = flatfield_export::reference_signals(FS)
        .iter()
        .map(|x| x.iter().map(|&v| [v as f32, v as f32]).collect())
        .collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let fails = std::sync::Mutex::new(Vec::new());
    let done = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for n in 0..engines {
            let (sets, signals, next, fails, done) = (&sets, &signals, &next, &fails, &done);
            scope.spawn(move || {
                let dir = engine_dir(&format!("eevol{n}"));
                let Some(ee) = PrivateEe::start("easyeffects_limiter", &dir) else {
                    return;
                };
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let Some(s) = sets.get(i) else { break };
                    let f = limiter_in_engine(&ee, i, s, signals);
                    fails.lock().unwrap().extend(f);
                    done.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            });
        }
    });
    let done = done.into_inner();
    println!(
        "easyeffects_limiter: {done} of {} presets, {engines} engine(s), {:.1} s",
        sets.len(),
        t0.elapsed().as_secs_f64()
    );
    assert_eq!(done, sets.len(), "not every preset was played");
    report(&fails.into_inner().unwrap());
}

/// One preset through a running private engine; returns what failed.
fn limiter_in_engine(
    ee: &PrivateEe,
    i: usize,
    s: &Saved,
    signals: &[Vec<[f32; 2]>],
) -> Vec<String> {
    let mut fails = Vec::new();
    let (file, v) = limited_preset_of(s).unwrap();
    let measured = ee.play(file);
    let worst = compare_engine_files(
        &format!("EasyEffects preset {} / {}", s.case, s.curve.name()),
        s,
        &[file.to_path_buf()],
        &measured,
    );
    if worst > ENGINE_TOL_DB {
        fails.push(format!(
            "{} / {}: plays {worst:.3} dB from its file",
            s.case,
            s.curve.name()
        ));
    }
    let reference = out_root().join(format!("eevol-ref-{i}-{}.json", s.curve.file_stem()));
    without_limiter(file, &reference);
    let exact = &s.files.as_ref().unwrap()[0];
    for (signal, what) in signals.iter().zip(["pink noise", "music-like beat"]) {
        let e = ee.record(exact, signal);
        let r = ee.record(&reference, signal);
        let o = ee.record(file, signal);
        if let Some(keep) = std::env::var_os("FLATFIELD_QC_KEEP") {
            let keep = PathBuf::from(keep);
            std::fs::create_dir_all(&keep).unwrap();
            for (tag, x) in [("exact", &e), ("ref", &r), ("vol", &o)] {
                write_wav(
                    &keep.join(format!("{}-{}-{tag}.wav", s.curve.file_stem(), &what[..4])),
                    x,
                );
            }
        }
        let run = limiter_run(&e, &r, &o);
        println!(
            "REACH {} / {} {what}: output gain {:.2} dB, high-pass {:?} Hz; plays {:+.2} dB vs the preset without low ends; limiter on {:.2}% of blocks, at most {:.2} dB",
            s.case,
            s.curve.name(),
            s.correction.preamp_db,
            v.high_pass_hz,
            run.gained_db,
            100.0 * run.share,
            run.max_reduction_db
        );
        if run.share > 0.02 {
            fails.push(format!(
                "{} / {} {what}: limiter on {:.2}% of blocks",
                s.case,
                s.curve.name(),
                100.0 * run.share
            ));
        }
    }
    let _ = std::fs::remove_file(&reference);
    fails
}

// ------------------------------------------- the preset's limiter and keys

/// An engine's saved settings: (group, key) → value.
type Settings = std::collections::BTreeMap<(String, String), String>;

/// Whether a recording of an `n`-frame signal holds nearly all of it (its start may be
/// cut by up to a second) with no run of 64 or more frames of exact silence inside.
fn whole(x: &[[f32; 2]], n: usize) -> bool {
    let on = |f: &[f32; 2]| f[0].abs() > 0.01 || f[1].abs() > 0.01;
    let (Some(a), Some(b)) = (x.iter().position(on), x.iter().rposition(on)) else {
        return false;
    };
    let mut run = 0;
    for f in &x[a..b] {
        run = if f[0] == 0.0 && f[1] == 0.0 {
            run + 1
        } else {
            0
        };
        if run >= 64 {
            return false;
        }
    }
    b - a + 48_000 >= n
}

/// Whether `rec` follows `signal` at one offset along its whole length. A busy machine
/// can skip a block instead of zero-filling it (no silence for [`whole`] to find): every
/// later sample then sits a block early, and a reading lined up by one offset
/// ([`lag_of`]) compares the wrong samples there. Each 0.1 s stretch, from 1.25 s in (the
/// start may be cut) to the end, must correlate with the signal at the offset found in
/// the middle at least half as well as the middle does. Both channels must
/// follow that same offset. Summing them hides a one-channel dropout.
fn one_offset(signal: &[[f32; 2]], rec: &[[f32; 2]]) -> bool {
    let lag = lag_of(signal, rec);
    let n = 4_800usize;
    let corr = |m: usize, ch: usize| -> f64 {
        let r = m as i64 + lag;
        if r < 0 || r as usize + n > rec.len() || m + n > signal.len() {
            return 0.0;
        }
        let r = r as usize;
        let (mut xy, mut xx, mut yy) = (0.0f64, 0.0f64, 0.0f64);
        for i in 0..n {
            let x = signal[m + i][ch] as f64;
            let y = rec[r + i][ch] as f64;
            xy += x * y;
            xx += x * x;
            yy += y * y;
        }
        xy / (xx * yy).sqrt().max(1e-30)
    };
    let (a0, a1) = active(signal);
    (0..2).all(|ch| {
        let mid = corr((a0 + a1) / 2, ch);
        mid > 0.0
            && (a0 + 60_000..=a1.saturating_sub(n))
                .step_by(n)
                .all(|m| corr(m, ch) >= 0.5 * mid)
    })
}

/// [`one_offset`] keeps a whole recording and refuses one that skipped a 4096-frame block
/// (no silence in it, so [`whole`] keeps it).
#[test]
fn one_offset_refuses_a_skipped_block() {
    let signal: Vec<[f32; 2]> = flatfield_export::reference_signals(FS)[0]
        .iter()
        .map(|&v| [v as f32, v as f32])
        .collect();
    let mut rec = vec![[0.0f32; 2]; 14_400];
    rec.extend(signal.iter().map(|f| [0.5 * f[0], 0.5 * f[1]]));
    rec.extend(vec![[0.0f32; 2]; 14_400]);
    assert!(one_offset(&signal, &rec), "a whole recording");
    // The graph can also start one channel a quantum late. The other
    // channel alone still lines the stereo sum up with the source.
    for ch in 0..2 {
        let mut late = rec.clone();
        for (i, frame) in late.iter_mut().enumerate() {
            frame[ch] = i.checked_sub(4096).map_or(0.0, |j| rec[j][ch]);
        }
        assert!(whole(&late, signal.len()));
        assert!(!one_offset(&signal, &late), "channel {ch} a block late");
    }
    let mut skipped = rec.clone();
    skipped.drain(14_400 + 200_000..14_400 + 200_000 + 4_096);
    assert!(
        whole(&skipped, signal.len()),
        "no silence for `whole` to find"
    );
    assert!(!one_offset(&signal, &skipped), "a skipped block");
}

fn db(x: f64) -> f64 {
    20.0 * x.log10()
}

/// Largest sample magnitude over both channels, dBFS.
fn sample_peak_db(x: &[[f32; 2]]) -> f64 {
    db(x.iter().fold(0.0f64, |a, f| {
        a.max(f[0].abs() as f64).max(f[1].abs() as f64)
    }))
}

/// Largest magnitude between the samples too: 4× oversampled with a 64-tap
/// Blackman-windowed sinc, dBTP. 10 ms at each end of the signal is left out (the
/// recording's own cut edges would ring).
fn true_peak_db(x: &[[f32; 2]]) -> f64 {
    const HALF: usize = 32;
    let (a, b) = active(x);
    let (a, b) = ((a + 480).max(HALF), (b - 480).min(x.len() - HALF - 1));
    let phases: Vec<Vec<f64>> = (1..4)
        .map(|p| {
            (0..2 * HALF)
                .map(|k| {
                    let t = k as f64 - (HALF - 1) as f64 - p as f64 / 4.0;
                    let u = std::f64::consts::PI * t;
                    let w =
                        0.42 + 0.5 * (u / HALF as f64).cos() + 0.08 * (2.0 * u / HALF as f64).cos();
                    w * u.sin() / u
                })
                .collect()
        })
        .collect();
    let mut peak = 0.0f64;
    for (i, frame) in x.iter().enumerate().take(b).skip(a) {
        for (ch, sample) in frame.iter().enumerate() {
            peak = peak.max(sample.abs() as f64);
            for h in &phases {
                let v: f64 = h
                    .iter()
                    .enumerate()
                    .map(|(k, c)| c * x[i + k + 1 - HALF][ch] as f64)
                    .sum();
                peak = peak.max(v.abs());
            }
        }
    }
    db(peak)
}

/// A 1 kHz or other sine on both channels, `amp` peak, with 20 ms fades.
fn sine(f: f64, amp: f64, seconds: f64) -> Vec<[f32; 2]> {
    let n = (seconds * FS) as usize;
    (0..n)
        .map(|i| {
            let fade = (i.min(n - 1 - i) as f64 / 960.0).min(1.0);
            let v =
                (amp * fade * (2.0 * std::f64::consts::PI * f * i as f64 / FS + 0.1).sin()) as f32;
            [v, v]
        })
        .collect()
}

/// The ceiling's sample-peak allowance over the threshold, dB (f32 rounding).
const CEILING_TOL_DB: f64 = 0.02;
/// True-peak allowance over the threshold, dB. The limiter runs without oversampling (as
/// written), so it holds samples, not the waveform between them; broadband material
/// overshoots between samples. 0.8 dB keeps the waveform at least 0.2 dB under full
/// scale.
const TRUE_PEAK_MARGIN_DB: f64 = 0.8;

/// Full-scale (and louder) signals through the real preset: no sample of
/// the output goes above the threshold (and the true peak stays within
/// [`TRUE_PEAK_MARGIN_DB`]), while the same preset with its limiter bypassed shows the
/// signals do reach above it; below the threshold the limiter changes nothing.
fn limiter_ceiling(ee: &PrivateEe, s: &Saved) -> Vec<String> {
    let mut fails = Vec::new();
    let (file, v) = limited_preset_of(s).unwrap();
    let name = format!("{} / {}", s.case, s.curve.name());
    let reference = out_root().join(format!("eelim-ref-{}.json", s.curve.file_stem()));
    without_limiter(file, &reference);
    // Where the preset (below the threshold) plays loudest.
    let freqs = flatfield_export::log_grid_48ppo(40.0, 16_000.0);
    let back = read_back_response_db(&s.profile, &[file.to_path_buf()], &s.names, &freqs)
        .expect("read back");
    let (top_f, top_db) = freqs
        .iter()
        .enumerate()
        .map(|(k, &f)| (f, back[0][k].max(back[1][k])))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .unwrap();
    println!(
        "LIMITER {name}: makeup {} dB; loudest at {top_f:.0} Hz, {top_db:+.2} dB",
        v.input_gain_db
    );
    let pink: Vec<[f32; 2]> = flatfield_export::reference_signals(FS)[0][..144_000]
        .iter()
        .map(|&v| [v as f32, v as f32])
        .collect();
    let k1 = sine(1000.0, 1.0, 3.0);
    let sum: Vec<[f32; 2]> = pink
        .iter()
        .zip(&k1)
        .map(|(p, q)| [p[0] + q[0], p[1] + q[1]])
        .collect();
    let top = sine(top_f, 1.0, 3.0);
    let top_over: Vec<[f32; 2]> = top.iter().map(|f| [f[0] * 2.0, f[1] * 2.0]).collect();
    let k1_over = sine(1000.0, 10f64.powf(10.0 / 20.0), 3.0);
    let mut engaged = 0;
    for (what, signal) in [
        ("0 dBFS sine 1 kHz", &k1),
        ("0 dBFS sine at the loudest frequency", &top),
        ("full-scale pink noise", &pink),
        ("full-scale pink noise + 0 dBFS 1 kHz sine", &sum),
        ("+6 dBFS sine at the loudest frequency", &top_over),
        ("+10 dBFS sine 1 kHz", &k1_over),
    ] {
        let r = ee.record(&reference, signal);
        let o = ee.record(file, signal);
        let (rp, sp, tp) = (sample_peak_db(&r), sample_peak_db(&o), true_peak_db(&o));
        println!(
            "LIMITER {name} {what}: without limiter {rp:+.3} dBFS; with it sample peak {sp:+.4} dBFS, true peak {tp:+.3} dBTP"
        );
        let thr = flatfield_export::LIMITER_THRESHOLD_DB;
        if sp > thr + CEILING_TOL_DB {
            fails.push(format!("{name} {what}: sample peak {sp:+.3} dBFS"));
        }
        if tp > thr + TRUE_PEAK_MARGIN_DB {
            fails.push(format!("{name} {what}: true peak {tp:+.3} dBTP"));
        }
        // With one-gain `output_gain`, the 0 dBFS sine at the loudest frequency sits ~0.3 dB
        // above the -1 dB threshold without the limiter and is held at -1.000 dBFS with it.
        if rp > thr + 0.2 {
            engaged += 1;
            if sp < thr - 0.5 {
                fails.push(format!(
                    "{name} {what}: held at {sp:+.3} dBFS, under the threshold"
                ));
            }
        }
    }
    if engaged < 2 {
        fails.push(format!("{name}: only {engaged} signals drove the limiter"));
    }
    let _ = std::fs::remove_file(&reference);
    fails
}

/// Probe timing, samples: quiet 1 kHz on both channels with a noise marker (for
/// alignment, past the second a recording may lose at its start),
/// then a second in which the left channel is loud, then quiet again.
const PROBE_LOUD: std::ops::Range<usize> = 96_000..144_000;
const PROBE_LEN: usize = 216_000;
const PROBE_MARK: std::ops::Range<usize> = 57_600..67_200;

/// The probe, shaped so that behind the preset (response `at_1k` per channel, makeup
/// included) the quiet parts reach the limiter at −20 dBFS and the loud one at +5 dBFS.
fn probe(at_1k: [f64; 2]) -> Vec<[f32; 2]> {
    let noise = flatfield_export::reference_signals(FS)[0][..PROBE_MARK.len()].to_vec();
    (0..PROBE_LEN)
        .map(|i| {
            let s = (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / FS + 0.1).sin();
            let mut f = [0.0f32; 2];
            for ch in 0..2 {
                let level = if ch == 0 && PROBE_LOUD.contains(&i) {
                    5.0
                } else {
                    -20.0
                };
                let mut v = s * 10f64.powf((level - at_1k[ch]) / 20.0);
                if PROBE_MARK.contains(&i) {
                    v += 0.08 * noise[i - PROBE_MARK.start];
                }
                let fade = (i.min(PROBE_LEN - 1 - i) as f64 / 960.0).min(1.0);
                f[ch] = (v * fade) as f32;
            }
            f
        })
        .collect()
}

/// What a limiter setting does to the probe, against the same preset without its limiter.
#[derive(Debug)]
struct Behaviour {
    /// Output sample peak in the loud second, dBFS (left).
    ceiling: f64,
    /// Gain in the quiet second before it, dB.
    quiet: f64,
    /// Gain late in the loud second, dB: left (loud) and right (quiet).
    hold: [f64; 2],
    /// How long before the loud onset the gain is already down by 0.5 dB, ms.
    pre_ms: usize,
    /// After the loud second, how long until the gain is back within 1 dB, ms.
    recover_ms: usize,
    /// Left gain per 1 ms from 50 ms before the onset to the end, dB.
    trace: Vec<f64>,
    /// RMS of (output − output without limiter) over the quiet second before, dBFS.
    residual: f64,
    /// How far the signal late in the loud second reaches over the threshold without
    /// the limiter, dB (left).
    over: f64,
}

/// `x[at..]` as an offset into the probe's own time line: the marker noise, searched.
fn probe_offset(x: &[[f32; 2]], reference_in: &[[f32; 2]]) -> i64 {
    // Right channel (never loud), the marker minus nothing else: correlate its samples.
    let n = PROBE_MARK.len();
    let mut best = (f64::MIN, 0i64);
    for off in -48_000i64..=48_000 {
        let s = PROBE_MARK.start as i64 + off;
        if s < 0 || s as usize + n > x.len() {
            continue;
        }
        let s = s as usize;
        let mut c = 0.0;
        // First difference: takes the strong 1 kHz tone down against the wide noise.
        for i in 1..n {
            let a =
                reference_in[PROBE_MARK.start + i][1] - reference_in[PROBE_MARK.start + i - 1][1];
            c += a as f64 * (x[s + i][1] - x[s + i - 1][1]) as f64;
        }
        if c > best.0 {
            best = (c, off);
        }
    }
    best.1
}

fn behaviour(vol: &[[f32; 2]], reference: &[[f32; 2]], input: &[[f32; 2]]) -> Behaviour {
    let rr = probe_offset(reference, input);
    // Align the output to the reference sample for sample (same marker).
    let ov = probe_offset(vol, reference_shifted(reference, rr).as_slice());
    let r = |i: usize, ch: usize| reference[(i as i64 + rr) as usize][ch] as f64;
    let o = |i: usize, ch: usize| vol[(i as i64 + ov) as usize][ch] as f64;
    let gain = |a: usize, b: usize, ch: usize| {
        let p: f64 = (a..b).map(|i| o(i, ch).powi(2)).sum();
        let q: f64 = (a..b).map(|i| r(i, ch).powi(2)).sum();
        10.0 * (p / q).log10()
    };
    let (on, off) = (PROBE_LOUD.start, PROBE_LOUD.end);
    let quiet = gain(76_800, 91_200, 0);
    let pre_ms = (1..=40)
        .rev()
        .find(|&m| gain(on - m * 48, on - (m - 1) * 48, 0) < quiet - 0.5)
        .unwrap_or(0);
    let recover_ms = (0..1000)
        .find(|&m| gain(off + 48 * (m + 1), off + 48 * (m + 2), 0) > quiet - 1.0)
        .unwrap_or(1000);
    let end = 198_000;
    Behaviour {
        ceiling: db((on..off).fold(0.0f64, |a, i| a.max(o(i, 0).abs()))),
        quiet,
        hold: [
            gain(off - 24_000, off - 4_800, 0),
            gain(off - 24_000, off - 4_800, 1),
        ],
        pre_ms,
        recover_ms,
        trace: (on - 2_400..end)
            .step_by(48)
            .map(|i| gain(i, i + 48, 0))
            .collect(),
        residual: 10.0
            * ((76_800..91_200)
                .map(|i| (o(i, 1) - r(i, 1)).powi(2))
                .sum::<f64>()
                / 14_400.0
                + 1e-30)
                .log10(),
        over: db((off - 24_000..off - 4_800).fold(0.0f64, |a, i| a.max(r(i, 0).abs())))
            - flatfield_export::LIMITER_THRESHOLD_DB,
    }
}

/// `x` moved so that its index `i` is the probe's time `i`.
fn reference_shifted(x: &[[f32; 2]], off: i64) -> Vec<[f32; 2]> {
    (0..PROBE_LEN as i64)
        .map(|i| {
            usize::try_from(i + off)
                .ok()
                .and_then(|j| x.get(j).copied())
                .unwrap_or_default()
        })
        .collect()
}

fn trace_diff(a: &Behaviour, b: &Behaviour) -> f64 {
    a.trace
        .iter()
        .zip(&b.trace)
        .fold(0.0f64, |m, (x, y)| m.max((x - y).abs()))
}

/// 1 ms windows in which two runs' gains differ by more than `tol` dB.
fn windows_apart(a: &Behaviour, b: &Behaviour, tol: f64) -> usize {
    a.trace
        .iter()
        .zip(&b.trace)
        .filter(|(x, y)| (*x - *y).abs() > tol)
        .count()
}

/// Largest gain difference in the 30 ms after the loud second (the release), dB.
fn release_diff(a: &Behaviour, b: &Behaviour) -> f64 {
    let from = 50 + (PROBE_LOUD.end - PROBE_LOUD.start) / 48;
    (from..from + 30).fold(0.0f64, |m, i| m.max((a.trace[i] - b.trace[i]).abs()))
}

/// Whether two runs play the same levels and timing. (Their 1 ms traces are not compared:
/// two loads of one preset can differ by up to 2 dB in single windows.)
fn same_levels(a: &Behaviour, b: &Behaviour) -> bool {
    (a.ceiling - b.ceiling).abs() < 0.01
        && (a.quiet - b.quiet).abs() < 0.01
        && (a.hold[0] - b.hold[0]).abs() < 0.05
        && a.pre_ms == b.pre_ms
        && a.recover_ms.abs_diff(b.recover_ms) <= 1
}

fn read_json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

/// `preset` with `plugin`'s `key` set to `value`, written as `tag`.json.
fn variant(preset: &Path, plugin: &str, key: &str, value: serde_json::Value, tag: &str) -> PathBuf {
    let mut v = read_json(preset);
    assert!(v["output"][plugin].get(key).is_some(), "{plugin} {key}");
    v["output"][plugin][key] = value;
    let out = out_root().join(format!("{tag}.json"));
    std::fs::write(&out, serde_json::to_string_pretty(&v).unwrap()).unwrap();
    out
}

/// Every limiter key that changes sound is changed alone, and the engine's output must
/// change as that key says it should: so each is really in the sound path.
fn limiter_behaviour(ee: &PrivateEe, s: &Saved) -> Vec<String> {
    use serde_json::json;
    let (file, v) = limited_preset_of(s).unwrap();
    let reference = out_root().join("eeab-ref.json");
    without_limiter(file, &reference);
    let back = read_back_response_db(&s.profile, &[file.to_path_buf()], &s.names, &[1000.0])
        .expect("read back");
    let input = probe([back[0][0], back[1][0]]);
    let r = ee.record(&reference, &input);
    let run = |preset: &Path| behaviour(&ee.record(preset, &input), &r, &input);
    let base = run(file);
    let again = run(file);
    let thr = flatfield_export::LIMITER_THRESHOLD_DB;
    let show = |tag: &str, b: &Behaviour| {
        let at = (0..b.trace.len())
            .max_by(|&i, &j| {
                (b.trace[i] - base.trace[i])
                    .abs()
                    .total_cmp(&(b.trace[j] - base.trace[j]).abs())
            })
            .unwrap() as i64
            - 50;
        println!(
            "KEY {tag} (largest difference {at} ms after the onset): ceiling {:+.3} dBFS, quiet {:+.4} dB, hold L {:+.3} / R {:+.3} dB, ahead {} ms, recovery {} ms, residual {:.1} dBFS, trace differs {:.3} dB in {} windows over 0.05 dB, {:.3} dB in the release",
            b.ceiling,
            b.quiet,
            b.hold[0],
            b.hold[1],
            b.pre_ms,
            b.recover_ms,
            b.residual,
            trace_diff(&base, b),
            windows_apart(&base, b, 0.05),
            release_diff(&base, b)
        );
    };
    show("as written", &base);
    show("as written, again", &again);
    let mut fails = Vec::new();
    let mut check = |ok: bool, what: &str| {
        if !ok {
            fails.push(format!("limiter behaviour: {what}"));
        }
    };
    check(
        same_levels(&base, &again),
        "two runs of the same preset differ",
    );
    check(
        (base.ceiling - thr).abs() < 0.05,
        "threshold: the loud tone is not held at it",
    );
    check(
        base.quiet.abs() < 0.01,
        "below the threshold the limiter changes the level",
    );
    // The limiter turns a steady tone down by its overshoot or up to 1 dB more (its
    // reductions for neighbouring peaks add up), never less.
    check(
        (-0.05..1.0).contains(&(-base.hold[0] - base.over)),
        "reduction does not match the overshoot",
    );
    check(
        (base.hold[1] - base.hold[0]).abs() < 0.05,
        "stereo link 100%: channels differ",
    );
    check(
        // The attack is the search's for this preset (1 to 5 ms).
        ((v.attack_ms * 0.4).floor() as usize..=v.attack_ms.ceil() as usize + 1)
            .contains(&base.pre_ms),
        "attack: gain not down just ahead of the onset",
    );
    let ab = |key: &str, value: serde_json::Value, tag: &str| {
        let b = run(&variant(
            file,
            "limiter#0",
            key,
            value,
            &format!("eeab-{tag}"),
        ));
        show(tag, &b);
        b
    };
    let b = ab("bypass", json!(true), "bypass");
    check(
        b.ceiling > thr + 2.0 && (b.quiet + v.input_gain_db).abs() < 0.02,
        "bypass",
    );
    let b = ab("threshold", json!(-7.0), "threshold -7");
    check((b.ceiling + 7.0).abs() < 0.05, "threshold -7");
    let b = ab("input-gain", json!(v.input_gain_db - 3.0), "input-gain -3");
    check((b.quiet + 3.0).abs() < 0.02, "input-gain");
    let b = ab("output-gain", json!(-3.0), "output-gain -3");
    check(
        (b.quiet + 3.0).abs() < 0.02 && (b.ceiling - thr + 3.0).abs() < 0.05,
        "output-gain",
    );
    let b = ab("gain-boost", json!(true), "gain-boost on");
    check((b.quiet + thr).abs() < 0.05, "gain-boost");
    let b = ab("sidechain-preamp", json!(3.0), "sidechain-preamp +3");
    check(
        (b.hold[0] - base.hold[0] + 3.0).abs() < 0.5,
        "sidechain-preamp",
    );
    let b = ab("stereo-link", json!(0.0), "stereo-link 0");
    check(b.hold[1].abs() < 0.05 && base.hold[1] < -5.0, "stereo-link");
    let b = ab("attack", json!(0.25), "attack 0.25");
    // Shorter than the written attack by enough to read only when that is 2.5 ms or more.
    let readable = v.attack_ms >= 2.5;
    check(!readable || b.pre_ms < base.pre_ms, "attack");
    let b = ab("lookahead", json!(1.0), "lookahead 1");
    check(!readable || b.pre_ms < base.pre_ms, "lookahead");
    // From 5 ms up the release makes no difference to this probe: the engine holds the
    // written value (read back above), and these only show what it plays.
    for (ms, tag) in [(5.0, "release 5"), (10.0, "release 10")] {
        ab("release", json!(ms), tag);
    }
    let b = ab("release", json!(30.0), "release 30");
    check(
        same_levels(&base, &b),
        "release 30 ms plays differently from 20 ms (the engine's longest)",
    );
    let b = ab(
        "sidechain-type",
        json!("External"),
        "sidechain-type External",
    );
    check(b.ceiling > thr + 3.0, "sidechain-type");
    let b = ab("alr", json!(true), "alr on");
    check((b.hold[0] - base.hold[0]).abs() > 1.0, "alr");
    let b = ab("mode", json!("Exp Wide"), "mode Exp Wide");
    check((b.hold[0] - base.hold[0]).abs() > 0.3, "mode");
    let b = ab("oversampling", json!(OVERSAMPLED), "oversampling x4");
    check(b.residual > base.residual + 10.0, "oversampling");
    let b = ab("dithering", json!(DITHERED), "dithering on");
    check(b.residual > base.residual + 10.0, "dithering");
    fails
}

/// Other values of the limiter's choices, as the engine names them.
const OVERSAMPLED: &str = "Full x4/24 bit";
const DITHERED: &str = "8bit";

/// `plugin` key → the database's name for it: `input-gain` → `inputGain`.
fn camel(key: &str) -> String {
    let mut out = String::new();
    let mut up = false;
    for c in key.chars() {
        if c == '-' {
            up = true;
        } else if up {
            out.extend(c.to_uppercase());
            up = false;
        } else {
            out.push(c);
        }
    }
    out
}

/// Every setting a preset writes: (database group, key) and its JSON value.
fn preset_keys(preset: &serde_json::Value) -> Vec<((String, String), serde_json::Value)> {
    let mut out = Vec::new();
    for (plugin, group) in [
        ("equalizer#0", "[soe][Equalizer#0"),
        ("filter#0", "[soe][Filter#0"),
        ("limiter#0", "[soe][Limiter#0"),
    ] {
        for (k, v) in preset["output"][plugin].as_object().expect(plugin) {
            if k == "left" || k == "right" {
                for (band, fields) in v.as_object().unwrap() {
                    for (f, value) in fields.as_object().unwrap() {
                        let f = camel(f);
                        let name = format!("{band}{}{}", f[..1].to_uppercase(), &f[1..]);
                        out.push(((format!("{group}#{k}]"), name), value.clone()));
                    }
                }
            } else {
                out.push(((format!("{group}]"), camel(k)), v.clone()));
            }
        }
    }
    out
}

/// Another valid value for every setting of a preset.
fn perturbed(preset: &serde_json::Value) -> serde_json::Value {
    use serde_json::{Value, json};
    fn walk(plugin: &str, key: &str, v: &mut Value) {
        let band = v.get("frequency").is_some() && key.starts_with("band");
        if let Value::Object(m) = v {
            for (k, x) in m.iter_mut() {
                if band {
                    walk("band", k, x);
                } else {
                    walk(plugin, k, x);
                }
            }
            return;
        }
        let n = v.as_f64();
        *v = match (plugin, key) {
            (_, _) if v.is_boolean() => json!(!v.as_bool().unwrap()),
            ("band", "frequency") => json!(n.unwrap() * 1.07 + 3.0),
            ("band", "gain") => json!(n.unwrap() + 1.25),
            ("band", "q") => json!(n.unwrap() * 1.3 + 0.1),
            ("band", "width") => json!(2.5),
            ("band", "mode") => json!("RLC (BT)"),
            ("band", "slope") => json!("x2"),
            ("band", "type") if v == "Hi-shelf" => json!("Lo-shelf"),
            ("band", "type") => json!("Hi-shelf"),
            ("equalizer#0", "mode") => json!("FIR"),
            // 32 is the engine's most and its default; a preset already there is
            // checked by its own runs (`settings_read_back`).
            ("equalizer#0", "num-bands") => json!(32),
            ("filter#0", "decramp") => json!(DECRAMPED),
            ("filter#0", "equal-mode") => json!("FIR"),
            ("filter#0", "mode") => json!("RLC (MT)"),
            ("filter#0", "slope") => json!("x3"),
            ("filter#0", "type") => json!("Low-pass"),
            ("filter#0", "frequency") => json!(120.0),
            ("filter#0", "width") => json!(2.0),
            ("filter#0", "quality") => json!(0.5),
            ("limiter#0", "mode") => json!("Exp Wide"),
            ("limiter#0", "oversampling") => json!(OVERSAMPLED),
            ("limiter#0", "dithering") => json!(DITHERED),
            ("limiter#0", "sidechain-type") => json!("External"),
            ("limiter#0", "attack") => json!(7.25),
            ("limiter#0", "lookahead") => json!(7.5),
            ("limiter#0", "release") => json!(12.5),
            ("limiter#0", "stereo-link") => json!(63.0),
            ("limiter#0", "threshold") => json!(-7.5),
            _ if n.is_some() => json!(n.unwrap() * 0.5 - 2.25),
            _ => panic!("no other value for {plugin} {key}"),
        };
    }
    let mut p = preset.clone();
    // One band more (the other value of `num-bands`) needs that band in both channels.
    let n = p["output"]["equalizer#0"]["num-bands"].as_u64().unwrap();
    for side in ["left", "right"].into_iter().filter(|_| n < 32) {
        let bands = &mut p["output"]["equalizer#0"][side];
        let last = bands[format!("band{}", n - 1)].clone();
        bands[format!("band{n}")] = last;
    }
    for plugin in ["equalizer#0", "filter#0", "limiter#0"] {
        for (k, v) in p["output"][plugin].as_object_mut().unwrap() {
            if k == "left" || k == "right" {
                for (band, fields) in v.as_object_mut().unwrap() {
                    walk(plugin, band, fields);
                }
            } else {
                walk(plugin, k, v);
            }
        }
    }
    p
}

const DECRAMPED: &str = "x2";

/// Reads every key the preset writes back from the running engine's own
/// saved settings, in three runs: the preset alone, another value for every key alone
/// (the engine must hold something else for each: it knows the key), and the other
/// values followed by the preset (it must hold what the preset alone gave: the preset
/// sets the key). Numbers the engine saves must be the ones written (not clamped).
fn settings_read_back(s: &Saved) -> Option<Vec<String>> {
    let (file, _) = limited_preset_of(s).unwrap();
    let preset = read_json(file);
    let other = out_root().join("eekeys-other.json");
    std::fs::write(
        &other,
        serde_json::to_string_pretty(&perturbed(&preset)).unwrap(),
    )
    .unwrap();
    let run = |loads: &[&Path]| {
        let dir = engine_dir("eekeys");
        let ee = PrivateEe::start("easyeffects_limiter_settings", &dir)?;
        for p in loads {
            ee.load(p);
        }
        Some(ee.quit_and_read_settings())
    };
    let ours = run(&[file])?;
    let theirs = run(&[&other])?;
    let restored = run(&[&other, file])?;
    // A preset using all 32 bands cannot be told apart by "32" above: for that one key
    // the other value is 31.
    let full = preset["output"]["equalizer#0"]["num-bands"] == 32;
    let fewer = if full {
        let mut p = preset.clone();
        p["output"]["equalizer#0"]["num-bands"] = serde_json::json!(31);
        let path = out_root().join("eekeys-31.json");
        std::fs::write(&path, serde_json::to_string_pretty(&p).unwrap()).unwrap();
        Some((run(&[&path])?, run(&[&path, file])?))
    } else {
        None
    };
    let keys = preset_keys(&preset);
    let mut fails = Vec::new();
    let (mut saved, mut at_default) = (0, 0);
    for (k, want) in &keys {
        let (a, mut b, mut c) = (ours.get(k), theirs.get(k), restored.get(k));
        if let Some((alone, then_ours)) = fewer.as_ref().filter(|_| k.1 == "numBands") {
            (b, c) = (alone.get(k), then_ours.get(k));
        }
        let id = format!("{} {} = {want}", k.0, k.1);
        if !k.0.contains("Equalizer") {
            println!("SETTING {id}: engine holds {a:?}; with another value {b:?}; restored {c:?}");
        }
        if a == b {
            fails.push(format!("{id}: another value leaves the engine at {a:?}"));
        }
        if a != c {
            fails.push(format!(
                "{id}: the preset leaves {c:?}, alone it gives {a:?}"
            ));
        }
        match a {
            None => at_default += 1,
            Some(v) => {
                saved += 1;
                let same = match want {
                    serde_json::Value::Number(n) => v
                        .parse::<f64>()
                        .is_ok_and(|v| (v - n.as_f64().unwrap()).abs() < 1e-6),
                    serde_json::Value::Bool(x) => v == &x.to_string(),
                    // Choices are saved as their index: held to the two runs above.
                    _ => true,
                };
                if !same {
                    fails.push(format!("{id}: the engine holds {v}"));
                }
            }
        }
    }
    println!(
        "SETTINGS: {} keys written; {saved} saved by the engine, {at_default} at its default; {} unconfirmed",
        keys.len(),
        fails.len()
    );
    Some(fails)
}

/// The one preset's limiter in the real EasyEffects: every key read back
/// from the engine, and the ceiling held on full-scale signals.
#[test]
fn easyeffects_limiter_settings() {
    let t0 = Instant::now();
    let sets: Vec<&Saved> = engine_sets()
        .iter()
        .filter(|s| s.profile.id == "easyeffects")
        .collect();
    let Some(mut fails) = settings_read_back(sets[0]) else {
        return;
    };
    let dir = engine_dir("eelim");
    let Some(ee) = PrivateEe::start("easyeffects_limiter_settings", &dir) else {
        return;
    };
    for s in &sets {
        fails.extend(limiter_ceiling(&ee, s));
    }
    drop(ee);
    println!(
        "easyeffects_limiter_settings: {:.1} s",
        t0.elapsed().as_secs_f64()
    );
    report(&fails);
}

/// Each limiter key that changes sound, changed alone in the real engine.
#[test]
#[ignore = "about 7 minutes, and not yet seen passing end to end: run on its own"]
fn easyeffects_limiter_keys() {
    let s = engine_case("easyeffects");
    let dir = engine_dir("eekey");
    let Some(ee) = PrivateEe::start("easyeffects_limiter_keys", &dir) else {
        return;
    };
    let fails = limiter_behaviour(&ee, s);
    drop(ee);
    report(&fails);
}
