//! Build-time checks of the correction filters for convolvers (docs/export-formats.md,
//! docs/export-qc.md): sessions solved through the app's own path (`compute_solve` →
//! `realize_profiles` → `export_named`, as Export's Save does), then:
//!
//! - `a_convolver_gets_reviews_correction`: the convolver profile is realized to exactly
//!   the correction Review shows (PipeWire's);
//! - `b_every_filter_file_holds_reviews_correction`: every filter file, per sound, size
//!   and rate, reads back speaker by speaker within [`FILE_TOL_DB`] of Review's correction
//!   from that speaker's measured low end to 20 kHz (and prints the error from 20 Hz);
//! - `c_app_files_name_files_beside_them`: `verify` passes on every app file (each names
//!   a filter file that is beside it);
//! - `pipewire_convolver_engine`, `easyeffects_convolver_engine`,
//!   `camilladsp_conv_engine`: the real programs, isolated from the person's own audio,
//!   play the exported files within [`ENGINE_TOL_DB`] of Review's correction (the
//!   EasyEffects preset: of the correction with the preset's high-pass and limiter
//!   input gain). Each skips with a printed reason when its program is not installed.

use flatfield_app::ChannelModeChoice;
use flatfield_app::Decisions;
use flatfield_app::TargetPreset;
use flatfield_app::review::{compute_solve, curves_for, realize_profiles};
use flatfield_dsp::correction::Correction;
use flatfield_dsp::curves::HouseCurve;
use flatfield_dsp::response::log_grid;
use flatfield_dsp::sim::SimSystem;
use flatfield_dsp::target::{ChannelMeasurements, grid};
use flatfield_export::convolver::{RATES, SIZES, wav_name};
use flatfield_export::{
    FormatId, Limiting, Profile, builtin_profiles, export_preset, read_limiting, with_output_gain,
};
use flatfield_session::model::ScenarioKind;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Largest difference between a filter file and Review's correction, dB.
const FILE_TOL_DB: f64 = 0.05;
/// Largest difference between a real engine's measured response and Review's correction, dB.
const ENGINE_TOL_DB: f64 = 0.1;

// ---------------------------------------------------------------- cases

struct Case {
    label: String,
    scenario: ScenarioKind,
    channels: Vec<ChannelMeasurements>,
}

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// Read a channels file (`name<TAB>weight<TAB>dB dB ...` on [`grid`]), as export_qc does.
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

/// Left and right differing in shape and level.
fn stereo(sys: &SimSystem, right_db: f64) -> Vec<ChannelMeasurements> {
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
        simulated(sys, "Left", 0.0, 3),
        simulated(&right, "Right", right_db, 3),
    ]
}

/// A room speaker with real bass (export_qc's room).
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
        flatfield_dsp::sim::Reflection {
            delay_s: 4.2e-3,
            gain: 0.5,
        },
        flatfield_dsp::sim::Reflection {
            delay_s: 9.5e-3,
            gain: 0.35,
        },
    ];
    s
}

fn cases() -> Vec<Case> {
    let fs = 48_000.0;
    let laptop = SimSystem::laptop(fs);
    let mut car = SimSystem::laptop(fs);
    // A full-range speaker in a car: deep bass and a strong cabin mode.
    car.speaker = flatfield_dsp::biquad::Cascade::from_specs(
        &[flatfield_dsp::biquad::FilterSpec::Highpass { f0: 28.0, q: 0.7 }],
        fs,
    );
    car.room_modes = flatfield_dsp::biquad::Cascade::from_specs(
        &[flatfield_dsp::biquad::FilterSpec::Peaking {
            f0: 45.0,
            q: 4.0,
            gain_db: 9.0,
        }],
        fs,
    );
    vec![
        Case {
            label: "recorded laptop".into(),
            scenario: ScenarioKind::Laptop,
            channels: read_channels(
                &fixture_dir().join("export_qc/old_session_2spot.channels.txt"),
            ),
        },
        Case {
            label: "laptop".into(),
            scenario: ScenarioKind::Laptop,
            channels: stereo(&laptop, -1.25),
        },
        Case {
            label: "car".into(),
            scenario: ScenarioKind::Car,
            channels: stereo(&car, -4.0),
        },
        Case {
            label: "stereo room".into(),
            scenario: ScenarioKind::StereoRoom,
            channels: stereo(&room(fs), -2.0),
        },
        Case {
            label: "home theater".into(),
            scenario: ScenarioKind::HomeTheater,
            channels: stereo(&room(fs), -3.0),
        },
        Case {
            label: "one speaker".into(),
            scenario: ScenarioKind::Laptop,
            channels: vec![simulated(&laptop, "Speaker", 0.0, 3)],
        },
    ]
}

/// One sound saved as convolver files.
struct Set {
    what: String,
    profile: Profile,
    /// The correction Review shows (PipeWire's realization).
    review: Correction,
    /// The convolver profile's realization.
    realized: Correction,
    /// Each speaker's measured low end, Hz.
    low_ends: Vec<f64>,
    files: Vec<PathBuf>,
    /// The EasyEffects convolver preset among `files` (two speakers only).
    ee_presets: Vec<PathBuf>,
    curve: HouseCurve,
    case: String,
    mode: ChannelModeChoice,
}

fn out_root() -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("export-conv-{}", std::process::id()))
}

fn sets() -> &'static [Set] {
    static S: OnceLock<Vec<Set>> = OnceLock::new();
    S.get_or_init(|| {
        let root = out_root();
        let _ = std::fs::remove_dir_all(&root);
        let profiles = builtin_profiles();
        let pw = profiles
            .iter()
            .find(|p| p.id == "pipewire")
            .unwrap()
            .clone();
        let conv = profiles
            .iter()
            .find(|p| p.format == FormatId::Convolver)
            .expect("a convolver profile")
            .clone();
        let mut jobs = Vec::new();
        for (ci, case) in cases().into_iter().enumerate() {
            let curves = if ci == 0 || case.label.contains("room") || case.label.contains("theater")
            {
                curves_for(case.scenario)
            } else {
                vec![curves_for(case.scenario)[0]]
            };
            for curve in curves {
                let modes: &[ChannelModeChoice] = if case.channels.len() > 1 && ci < 2 {
                    &ChannelModeChoice::ALL
                } else {
                    &[ChannelModeChoice::PerSpeaker]
                };
                for &mode in modes {
                    jobs.push((
                        case.label.clone(),
                        case.scenario,
                        case.channels.clone(),
                        curve,
                        mode,
                    ));
                }
            }
        }
        let started = Instant::now();
        let out = std::sync::Mutex::new(Vec::new());
        let next = std::sync::Mutex::new(jobs.into_iter().enumerate());
        std::thread::scope(|s| {
            for _ in 0..2 {
                s.spawn(|| {
                    loop {
                        let job = next.lock().unwrap().next();
                        let Some((i, (label, scenario, channels, curve, mode))) = job else {
                            break;
                        };
                        let mut d = Decisions::for_scenario(scenario);
                        d.target = TargetPreset::from_curve(curve);
                        d.channel_mode = mode;
                        // Every band proved clean to the 12 dB ceiling: the largest
                        // boosts the measure loop can hand to an export.
                        d.set_proven(&proven_to_ceiling(&channels), false);
                        let solved = compute_solve(&d, &channels);
                        let realized = realize_profiles(&solved, &[pw.clone(), conv.clone()]);
                        let dir = root.join(format!("{i:03}"));
                        let low_ends: Vec<f64> =
                            solved.regions.iter().map(|r| r.lf_cutoff_hz).collect();
                        // As Save writes it: at the sound's output gain. Review's
                        // correction is compared at the same level.
                        let raw = &realized[&conv.id].correction;
                        let correction = with_output_gain(raw, &conv, &low_ends, None);
                        let mut review = realized[&pw.id].correction.clone();
                        review.preamp_db += correction.preamp_db - raw.preamp_db;
                        let files = export_preset(
                            &correction,
                            &conv,
                            &dir,
                            Some(curve.name()),
                            &low_ends,
                            None,
                        )
                        .unwrap_or_else(|e| panic!("{label} {}: {e}", curve.name()));
                        let ee_presets: Vec<PathBuf> = files
                            .iter()
                            .filter(|f| matches!(read_limiting(f), Ok(Some(_))))
                            .cloned()
                            .collect();
                        out.lock().unwrap().push((
                            i,
                            Set {
                                what: format!("{label}, {}, {mode:?}", curve.name()),
                                profile: conv.clone(),
                                review,
                                realized: correction,
                                low_ends,
                                files,
                                ee_presets,
                                curve,
                                case: label,
                                mode,
                            },
                        ));
                    }
                });
            }
        });
        let mut all = out.into_inner().unwrap();
        all.sort_by_key(|(i, _)| *i);
        println!(
            "export_conv: {} sounds saved in {:.1} s",
            all.len(),
            started.elapsed().as_secs_f64()
        );
        all.into_iter().map(|(_, s)| s).collect()
    })
}

/// Each speaker's limits, every band proved clean to [`flatfield_dsp::push::CEILING_DB`].
fn proven_to_ceiling(
    channels: &[ChannelMeasurements],
) -> Vec<(String, flatfield_dsp::push::Limits)> {
    channels
        .iter()
        .map(|c| {
            let mut l = flatfield_dsp::push::Limits::new();
            for b in &mut l.bands {
                b.clean_db = flatfield_dsp::push::CEILING_DB;
                b.why = flatfield_dsp::push::Why::Ceiling;
            }
            (c.name.clone(), l)
        })
        .collect()
}

/// No sample of any filter file (every size and rate) is over
/// full scale, with every band boosted as far as the measure loop allows.
#[test]
fn d_no_filter_file_sample_over_full_scale() {
    let (mut files, mut worst) = (0, 0.0f32);
    // The output gain takes at least the largest boost off the top: with the correction
    // no frequency is played louder than without it (at the same volume setting).
    let freqs = log_grid(20.0, 20_000.0, 48);
    let mut top = f64::NEG_INFINITY;
    for s in sets() {
        for c in [&s.review, &s.realized] {
            for ch in 0..c.channels.len() {
                let m = c
                    .response_db(ch, 48_000.0, &freqs)
                    .into_iter()
                    .fold(f64::NEG_INFINITY, f64::max);
                assert!(
                    m <= 0.01,
                    "{}: speaker {ch} played {m:+.2} dB louder",
                    s.what
                );
                top = top.max(m);
            }
        }
    }
    println!("largest gain of any correction with its preamp: {top:+.2} dB");
    for s in sets() {
        for path in &s.files {
            if path.extension().and_then(|e| e.to_str()) != Some("wav") {
                continue;
            }
            let (_, chans) = flatfield_export::fir::read_wav(path).unwrap();
            let peak = chans
                .iter()
                .flatten()
                .fold(0.0f32, |m, v| m.max(v.abs() as f32));
            assert!(peak <= 1.0, "{}: {path:?} peaks at {peak}", s.what);
            worst = worst.max(peak);
            files += 1;
        }
    }
    println!(
        "{files} filter files, largest sample {:.2} dBFS",
        20.0 * f64::from(worst).log10()
    );
    assert!(files > 0);
}

fn report(failures: &[String]) {
    if !failures.is_empty() {
        panic!("{} failure(s):\n{}", failures.len(), failures.join("\n"));
    }
}

// ---------------------------------------------------------------- file checks

#[test]
fn a_convolver_gets_reviews_correction() {
    let failures: Vec<String> = sets()
        .iter()
        .filter(|s| s.realized != s.review)
        .map(|s| {
            format!(
                "{}: the convolver files hold a correction other than Review's",
                s.what
            )
        })
        .collect();
    report(&failures);
}

#[test]
fn b_every_filter_file_holds_reviews_correction() {
    let mut failures = Vec::new();
    // Worst error per (size, rate): from the speakers' low ends, and from 20 Hz.
    let mut worst = vec![(0.0f64, 0.0f64); SIZES.len() * RATES.len()];
    let fs = 48_000.0;
    for s in sets() {
        let speakers = s.review.channels.len().max(1);
        for (si, size) in SIZES.iter().enumerate() {
            for (ri, &rate) in RATES.iter().enumerate() {
                let path =
                    s.files[0]
                        .parent()
                        .unwrap()
                        .join(wav_name(Some(s.curve.name()), rate, *size));
                assert!(s.files.contains(&path), "{}: {path:?} not written", s.what);
                let (got_rate, chans) = flatfield_export::fir::read_wav(&path).unwrap();
                assert_eq!(got_rate, rate, "{}: {path:?} rate", s.what);
                assert_eq!(chans.len(), speakers, "{}: {path:?} channels", s.what);
                assert!(chans.iter().all(|c| c.len() == size.taps));
                for (ch, h) in chans.iter().enumerate() {
                    let low = s.low_ends.get(ch).copied().unwrap_or_else(|| {
                        s.low_ends.iter().copied().fold(f64::INFINITY, f64::min)
                    });
                    let freqs = log_grid(20.0, 20_000.0, 48);
                    let want_eq = s.review.response_db(ch, fs, &freqs);
                    let hp_db: Vec<f64> = match flatfield_export::high_pass_for(&s.low_ends) {
                        Some(f0) => {
                            let c = flatfield_dsp::biquad::Cascade::from_specs(
                                &flatfield_export::high_pass_specs(f0),
                                f64::from(rate),
                            );
                            freqs
                                .iter()
                                .map(|&f| 20.0 * c.response(f).norm().max(1e-30).log10())
                                .collect()
                        }
                        None => vec![0.0; freqs.len()],
                    };
                    let got = flatfield_export::fir::response_db(h, f64::from(rate), &freqs);
                    let (mut from_low, mut from_20) = (0.0f64, 0.0f64);
                    for (((f, eq), hp), b) in freqs.iter().zip(&want_eq).zip(&hp_db).zip(&got) {
                        from_20 = from_20.max((eq + hp - b).abs());
                        if *f >= low {
                            from_low = from_low.max((eq - b).abs());
                        }
                    }
                    let w = &mut worst[si * RATES.len() + ri];
                    w.0 = w.0.max(from_low);
                    w.1 = w.1.max(from_20);
                    if from_low > FILE_TOL_DB {
                        failures.push(format!(
                            "{}: {} channel {ch} is {from_low:.3} dB from Review's correction (from its low end, {low:.0} Hz)",
                            s.what,
                            path.file_name().unwrap().to_string_lossy()
                        ));
                    }
                }
            }
        }
    }
    for (si, size) in SIZES.iter().enumerate() {
        for (ri, rate) in RATES.iter().enumerate() {
            let (low, all) = worst[si * RATES.len() + ri];
            println!(
                "filter files, {} taps at {rate} Hz: worst {low:.4} dB from the low end, {all:.4} dB from 20 Hz",
                size.taps
            );
        }
    }
    report(&failures);
}

#[test]
fn c_app_files_name_files_beside_them() {
    let mut failures = Vec::new();
    for s in sets() {
        for f in &s.files {
            match flatfield_export::verify_with_high_pass(
                &s.realized,
                &s.profile,
                std::slice::from_ref(f),
                &s.low_ends,
            ) {
                Ok(r) if r.passed => {}
                Ok(r) => failures.push(format!(
                    "{}: {} reads back {:.3} dB off",
                    s.what,
                    f.display(),
                    r.max_error_db
                )),
                Err(e) => failures.push(format!("{}: {}: {e}", s.what, f.display())),
            }
        }
        let two = s.review.channels.len() == 2;
        let has_ee = s
            .files
            .iter()
            .any(|f| f.extension().is_some_and(|e| e == "json"));
        if two != has_ee || two != (s.ee_presets.len() == 1) {
            failures.push(format!(
                "{}: one EasyEffects preset, only for two speakers (have {}, with a limiter {})",
                s.what,
                has_ee,
                s.ee_presets.len()
            ));
        }
    }
    report(&failures);
}

// ---------------------------------------------------------------- engines

/// The engine case: the simulated laptop (left and right differ in shape and level),
/// each speaker separately, its recommended curve.
fn engine_set() -> &'static Set {
    sets()
        .iter()
        .find(|s| {
            s.case == "laptop"
                && s.mode == ChannelModeChoice::PerSpeaker
                && s.curve == curves_for(ScenarioKind::Laptop)[0]
        })
        .expect("engine case")
}

fn file_ending(s: &Set, end: &str) -> PathBuf {
    s.files
        .iter()
        .find(|f| f.to_string_lossy().ends_with(end))
        .unwrap_or_else(|| panic!("no file ending {end}"))
        .clone()
}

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
/// Samples skipped after the output starts: longer than the standard filter.
const SETTLE: usize = 72_000;

/// A stereo multisine (Schroeder phases), peak 0.25, `seconds` long.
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
    b.extend_from_slice(&3u16.to_le_bytes());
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
    while i + 8 <= b.len() {
        let id = &b[i..i + 4];
        let len = u32::from_le_bytes(b[i + 4..i + 8].try_into().unwrap()) as usize;
        let body = i + 8;
        if id == b"data" {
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

/// Measured gain in dB per channel at each tone, from two windows that must agree.
fn measured_gain(input: &[[f32; 2]], output: &[[f32; 2]]) -> Option<Vec<Vec<f64>>> {
    let peak = output
        .iter()
        .fold(0.0f32, |m, f| m.max(f[0].abs()).max(f[1].abs()));
    println!(
        "engine output peak {:.2} dBFS",
        20.0 * f64::from(peak).log10()
    );
    assert!(peak <= 1.0, "an output sample over full scale: {peak}");
    let t = tones();
    let onset = output
        .iter()
        .position(|f| f[0].abs() > 1e-4 || f[1].abs() > 1e-4)?;
    let end = output
        .iter()
        .rposition(|f| f[0].abs() > 1e-4 || f[1].abs() > 1e-4)?;
    let mut start = onset + SETTLE;
    let reference: Vec<Vec<f64>> = (0..2)
        .map(|ch| t.iter().map(|&f| bin(input, ch, 0, f)).collect())
        .collect();
    while start + 2 * WIN + 4_800 <= end {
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
        let (a, b) = (g(start), g(start + WIN));
        if a.iter()
            .zip(&b)
            .all(|(x, y)| x.iter().zip(y).all(|(p, q)| (p - q).abs() < 0.01))
        {
            return Some(a);
        }
        start += WIN / 2;
    }
    None
}

/// Largest difference between `measured` and `want` (per channel, at every tone).
fn worst_of(name: &str, measured: &[Vec<f64>], want: &[Vec<f64>]) -> f64 {
    let mut worst: f64 = 0.0;
    for (ch, (m, w)) in measured.iter().zip(want).enumerate() {
        for ((f, a), b) in tones().iter().zip(m).zip(w) {
            let e = (a - b).abs();
            if e > ENGINE_TOL_DB {
                println!("{name}: channel {ch} at {f} Hz plays {a:.3} dB, want {b:.3}");
            }
            worst = worst.max(e);
        }
    }
    println!("{name}: within {worst:.4} dB");
    worst
}

/// Review's correction at every tone, per speaker, including the steep high-pass baked
/// into the filter files (and with `limiting`, the limiter input gain).
fn want(s: &Set, limiting: Option<Limiting>) -> Vec<Vec<f64>> {
    let hp = flatfield_export::high_pass_for(&s.low_ends);
    (0..s.review.channels.len())
        .map(|ch| {
            let mut c = s.review.clone();
            c.channels[ch]
                .filters
                .extend(hp.into_iter().flat_map(flatfield_export::high_pass_specs));
            if let Some(v) = limiting {
                c.preamp_db += v.input_gain_db;
            }
            c.response_db(ch, FS, &tones())
        })
        .collect()
}

fn which(prog: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(|d| Path::new(d).join(prog))
        .find(|p| p.is_file())
}

fn missing(progs: &[&str]) -> Option<String> {
    let m: Vec<&str> = progs
        .iter()
        .copied()
        .filter(|p| which(p).is_none())
        .collect();
    (!m.is_empty()).then(|| m.join(", "))
}

/// A short private folder for an engine run (a PipeWire socket path must fit 108 bytes).
fn engine_dir(name: &str) -> PathBuf {
    PathBuf::from("/tmp").join(format!("ffcv-{}-{name}", std::process::id()))
}

/// The app files' Linux folder for the filter files, as written (the test's own home).
fn written_folder() -> String {
    format!(
        "{}/{}",
        std::env::var("HOME").unwrap_or_else(|_| "/home/you".into()),
        flatfield_export::convolver::LINUX_FOLDER
    )
}

/// Copy `app_file` to `dest` with only the filter files' folder swapped for `folder`, and
/// copy every filter file into `folder`.
fn install_moved(s: &Set, app_file: &Path, dest: &Path, folder: &Path) {
    std::fs::create_dir_all(folder).unwrap();
    for f in s
        .files
        .iter()
        .filter(|f| f.extension().is_some_and(|e| e == "wav"))
    {
        std::fs::copy(f, folder.join(f.file_name().unwrap())).unwrap();
    }
    let text = std::fs::read_to_string(app_file).unwrap();
    assert!(
        text.contains(&written_folder()),
        "{app_file:?} names no folder"
    );
    std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
    std::fs::write(
        dest,
        text.replace(&written_folder(), &folder.display().to_string()),
    )
    .unwrap();
}

/// Kills its processes (exact PIDs, and everything they started) when dropped, then
/// removes the folder.
struct Private {
    dir: PathBuf,
    procs: Vec<Child>,
}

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

impl Drop for Private {
    fn drop(&mut self) {
        for c in self.procs.iter_mut().rev() {
            for pid in descendants(c.id()).into_iter().rev() {
                let _ = Command::new("kill").arg(pid.to_string()).status();
            }
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Private {
    fn cmd(&self, prog: &str) -> Command {
        let dir = &self.dir;
        let mut c = Command::new(prog);
        c.env_clear()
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
            .env("QT_QPA_PLATFORM", "offscreen")
            .stdin(Stdio::null());
        c
    }

    /// A private PipeWire + WirePlumber (as export_qc's): own runtime dir, config and
    /// socket, no realtime module, no hardware, a null sink to record from.
    fn start(dir: &Path, quantum: u32) -> Self {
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
        std::fs::write(
            dir.join("config/pipewire/client.conf"),
            r#"context.properties = { support.dbus = false }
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
"#,
        )
        .unwrap();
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
        Self {
            dir: dir.to_path_buf(),
            procs: Vec::new(),
        }
    }

    /// Start PipeWire and WirePlumber (after any `pipewire.conf.d` files are in place).
    fn run_pipewire(&mut self) {
        let dir = self.dir.clone();
        let log = |n: &str| std::fs::File::create(dir.join(n)).unwrap();
        let pw = self
            .cmd("pipewire")
            .args(["-c", "pipewire.conf"])
            .stdout(log("pipewire.log"))
            .stderr(log("pipewire.err"))
            .spawn()
            .expect("start pipewire");
        self.procs.push(pw);
        let t = Instant::now();
        while !dir.join("run/flatfield-qc").exists() {
            assert!(
                t.elapsed().as_secs() < 10,
                "private PipeWire never opened its socket"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let wp = self
            .cmd("wireplumber")
            .args(["-p", "qc-headless"])
            .stdout(log("wireplumber.log"))
            .stderr(log("wireplumber.err"))
            .spawn()
            .expect("start wireplumber");
        self.procs.push(wp);
        self.wait_for_port("qc_null_sink:monitor_FL", 10.0);
    }

    fn ports(&self) -> String {
        self.cmd("pw-link")
            .args(["-o", "-i"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    }

    fn wait_for_port(&self, port: &str, secs: f64) {
        let t = Instant::now();
        while !self.ports().lines().any(|l| l.trim() == port) {
            assert!(
                t.elapsed().as_secs_f64() < secs,
                "port {port} never appeared; ports:\n{}\npipewire.err:\n{}",
                self.ports(),
                std::fs::read_to_string(self.dir.join("pipewire.err")).unwrap_or_default()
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
            assert!(
                t.elapsed().as_secs_f64() < secs,
                "{needle} never linked:\n{}\nee.err:\n{}",
                String::from_utf8_lossy(&out.stdout),
                std::fs::read_to_string(self.dir.join("ee.err"))
                    .unwrap_or_default()
                    .lines()
                    .rev()
                    .take(40)
                    .collect::<Vec<_>>()
                    .join("\n")
            );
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
        let _ = Command::new("kill")
            .args(["-INT", &rec.id().to_string()])
            .status();
        let _ = rec.wait();
        read_wav(&out)
    }

    fn measure(&self, target: &str) -> Vec<Vec<f64>> {
        let input = self.dir.join("in.wav");
        let signal = multisine(6.0);
        write_wav(&input, &signal);
        let once = || measured_gain(&signal, &self.play_record(&input, target));
        once()
            .or_else(|| {
                println!("no clean stretch in the recording (a dropout?); once more");
                once()
            })
            .expect("no clean stretch in two recordings")
    }
}

#[test]
fn pipewire_convolver_engine() {
    if let Some(m) = missing(&["pipewire", "wireplumber", "pw-cat", "pw-link"]) {
        println!("SKIP pipewire_convolver_engine: not installed: {m}");
        return;
    }
    let s = engine_set();
    let dir = engine_dir("pw");
    let mut pw = Private::start(&dir, 1024);
    let conf = file_ending(s, " – convolver, for PipeWire.conf");
    install_moved(
        s,
        &conf,
        &dir.join("config/pipewire/pipewire.conf.d")
            .join(conf.file_name().unwrap()),
        &dir.join("home/irs"),
    );
    pw.run_pipewire();
    let tag = s.curve.name().to_lowercase().replace([' ', '-'], "_");
    let sink = format!("flatfield_conv_{tag}_input");
    pw.wait_for_port(&format!("{sink}:playback_FL"), 10.0);
    pw.wait_for_link(&format!("flatfield_conv_{tag}_output:output_FL"), 10.0);
    let measured = pw.measure(&sink);
    drop(pw);
    let worst = worst_of("PipeWire convolver", &measured, &want(s, None));
    assert!(
        worst <= ENGINE_TOL_DB,
        "PipeWire convolver off by {worst:.3} dB"
    );
}

#[test]
fn easyeffects_convolver_engine() {
    if let Some(m) = missing(&[
        "easyeffects",
        "dbus-run-session",
        "pipewire",
        "wireplumber",
        "pw-cat",
        "pw-link",
    ]) {
        println!("SKIP easyeffects_convolver_engine: not installed: {m}");
        return;
    }
    let s = engine_set();
    let dir = engine_dir("ee");
    let mut pw = Private::start(&dir, 4096);
    pw.run_pipewire();
    // Where the steps say the files go (EasyEffects 8: its data folder).
    let irs = dir.join("data/easyeffects/irs");
    let presets = dir.join("data/easyeffects/output");
    std::fs::create_dir_all(&irs).unwrap();
    std::fs::create_dir_all(&presets).unwrap();
    let wav = file_ending(s, " – 48 kHz, for EasyEffects.irs");
    std::fs::copy(&wav, irs.join(wav.file_name().unwrap())).unwrap();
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
        .cmd("dbus-run-session")
        .arg(format!("--config-file={}", bus.display()))
        .args([
            "--",
            "easyeffects",
            "--service-mode",
            "--hide-window",
            "--debug",
        ])
        .env("QT_FORCE_STDERR_LOGGING", "1")
        .stdout(std::fs::File::create(dir.join("ee.log")).unwrap())
        .stderr(std::fs::File::create(dir.join("ee.err")).unwrap())
        .spawn()
        .expect("start easyeffects");
    pw.procs.push(ee);
    let t = Instant::now();
    while !dir.join("run/EasyEffectsServer").exists() {
        assert!(
            t.elapsed().as_secs() < 30,
            "EasyEffects never started its socket"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(500));
    let preset = &s.ee_presets[0];
    let vb = read_limiting(preset)
        .unwrap()
        .expect("a limiter in the preset");
    let mut results = Vec::new();
    {
        let name = preset.file_stem().unwrap().to_string_lossy().into_owned();
        std::fs::copy(preset, presets.join(preset.file_name().unwrap())).unwrap();
        let loaded = format!(
            "Successfully loaded the preset: {}",
            presets.join(preset.file_name().unwrap()).display()
        );
        let times = || {
            std::fs::read_to_string(dir.join("ee.err"))
                .unwrap_or_default()
                .matches(&loaded)
                .count()
        };
        let before = times();
        let load = pw.cmd("easyeffects").args(["-l", &name]).output().unwrap();
        assert!(load.status.success(), "easyeffects -l: {load:?}");
        let _ = pw.cmd("easyeffects").args(["-b", "2"]).output();
        pw.wait_for_link("ee_soe_convolver", 20.0);
        let t = Instant::now();
        while times() <= before {
            assert!(
                t.elapsed().as_secs() < 20,
                "EasyEffects never loaded {name}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        pw.wait_for_port("easyeffects_sink:playback_FL", 10.0);
        std::thread::sleep(Duration::from_millis(2500));
        results.push(pw.measure("easyeffects_sink"));
    }
    let err = std::fs::read_to_string(dir.join("ee.err")).unwrap_or_default();
    let kernel_lines: Vec<&str> = err
        .lines()
        .filter(|l| l.to_lowercase().contains("kernel") || l.to_lowercase().contains("irs"))
        .take(12)
        .collect();
    let _ = pw.cmd("easyeffects").arg("-q").output();
    drop(pw);
    println!(
        "EasyEffects log on the impulse:\n{}",
        kernel_lines.join("\n")
    );
    let worst = worst_of("EasyEffects convolver", &results[0], &want(s, Some(vb)));
    assert!(
        worst <= ENGINE_TOL_DB,
        "EasyEffects convolver off by {worst:.3} dB"
    );
}

#[test]
fn camilladsp_conv_engine() {
    let Some(bin) = std::env::var_os("CAMILLADSP_BIN")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| which("camilladsp"))
    else {
        println!(
            "SKIP camilladsp_conv_engine: camilladsp not installed (put v4 in PATH or set CAMILLADSP_BIN)"
        );
        return;
    };
    let s = engine_set();
    let dir = engine_dir("camilla");
    let _ = std::fs::remove_dir_all(&dir);
    let yml = file_ending(s, " – convolver, for CamillaDSP.yml");
    let moved = dir.join("as-written.yml");
    install_moved(s, &yml, &moved, &dir.join("irs"));
    let check = Command::new(&bin)
        .arg("--check")
        .arg(&moved)
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "camilladsp refuses the exported file: {}{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    let input = dir.join("in.wav");
    let output = dir.join("out.wav");
    let signal = multisine(6.0);
    write_wav(&input, &signal);
    let text = std::fs::read_to_string(&moved).unwrap();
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
    let run = Command::new(&bin).arg(&run_cfg).output().unwrap();
    assert!(
        run.status.success(),
        "camilladsp run: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let measured = measured_gain(&signal, &read_wav(&output)).expect("clean output");
    let _ = std::fs::remove_dir_all(&dir);
    let worst = worst_of("CamillaDSP Conv", &measured, &want(s, None));
    assert!(
        worst <= ENGINE_TOL_DB,
        "CamillaDSP Conv off by {worst:.3} dB"
    );
}
