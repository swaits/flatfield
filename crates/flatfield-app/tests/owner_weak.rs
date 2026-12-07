//! The correction must do something: every 1/3-octave band from 240 Hz to 10 kHz that
//! measures more than 3 dB off the house curve is moved at least 1 dB toward it, unless
//! the measurements give a physical reason (below the speaker's low end, or a dip that
//! moves between the spots), and a treble droop is lifted.
//!
//! Owner 2026-12-07 (Framework 13, UMIK-2, three spots, Laptop curve): the correction was
//! one −2.9 dB cut and one +1.0 dB lift per speaker, with the treble 10–20 dB under the
//! curve from 5 kHz left alone. The Level step had ended 1 dB under the output ceiling,
//! and that 1 dB of room to play *louder* had become every band's limit on a *lift*
//! (`decisions.json`: `clean_db: 1.0` in every band).
//!
//! `a_session_saved_with_one_db_of_room_is_still_corrected` runs always, on a made-up
//! speaker with the owner's saved limits. The real recording is never committed:
//! `FLATFIELD_OWNER_SESSION=<a copy of the .flatfield> cargo test -p flatfield-app
//! --test owner_weak -- --ignored --nocapture`.

use egui::Vec2;
use egui_kittest::Harness;
use flatfield_app::review::{SolvedReview, compute_solve};
use flatfield_app::{Decisions, FlatfieldApp, RecentSessions, synthetic_laptop_backend};
use flatfield_dsp::push;
use flatfield_dsp::target::{ChannelMeasurements, grid};
use flatfield_export::{FormatId, export_named, read_back_response_db};

/// A band this far off the curve, dB...
const OFF_DB: f64 = 3.0;
/// ...is moved at least this far toward it, dB.
const MOVE_DB: f64 = 1.0;
/// Mean weight under which a band's dip moves between the spots (the solve leaves it).
const POSITION_WEIGHT: f64 = 0.5;
/// The saved EasyEffects preset, applied to the measured curve, lands this close to
/// Review's after-correction curve in every band, dB.
const PRESET_DB: f64 = 0.5;

struct Band {
    hz: f64,
    /// Measured minus target, mean over the band (the spots' weighted mean), dB.
    off: f64,
    /// The correction's shape (preamp and trim left out), mean over the band, dB.
    corr: f64,
    /// The ideal correction under the same limits, dB.
    ideal: f64,
    /// The boost limit, mean over the band, dB.
    limit: f64,
    weight: f64,
    /// Highest minus lowest spot, mean over the band, dB.
    spots_apart: f64,
    /// Each spot's measured minus target, mean over the band, dB.
    spots: Vec<f64>,
    below_low_end: bool,
}

impl Band {
    fn moved(&self) -> f64 {
        if self.off < 0.0 {
            self.corr
        } else {
            -self.corr
        }
    }

    /// The measured reason a band more than [`OFF_DB`] off is not moved [`MOVE_DB`].
    fn reason(&self) -> Option<String> {
        if self.below_low_end {
            Some("below the speaker's low end".to_string())
        } else if self.weight < POSITION_WEIGHT {
            Some(format!(
                "moves with the head: spots {:.1} dB apart, weight {:.2}",
                self.spots_apart, self.weight
            ))
        } else {
            None
        }
    }
}

/// Speaker `ci`'s correction shape on the solve's grid (preamp and trim left out).
fn shape(s: &SolvedReview, ci: usize) -> Vec<f64> {
    let c = &s.primary.correction;
    let off = c.preamp_db + c.channels[ci].gain_db;
    c.response_db(ci, 48_000.0, &s.freqs)
        .iter()
        .map(|v| v - off)
        .collect()
}

/// Speaker `ci`'s bands from `from` to `to` Hz.
fn bands(s: &SolvedReview, ci: usize, from: f64, to: f64) -> Vec<Band> {
    let r = &s.regions[ci];
    let corr = shape(s, ci);
    let edge = 2f64.powf(1.0 / 6.0);
    push::centres()
        .into_iter()
        .filter(|c| (from..=to).contains(c))
        .filter_map(|hz| {
            let idx: Vec<usize> = (0..s.freqs.len())
                .filter(|&i| r.in_range[i] && s.freqs[i] >= hz / edge && s.freqs[i] < hz * edge)
                .collect();
            if idx.is_empty() {
                return None;
            }
            let mean = |f: &dyn Fn(usize) -> f64| {
                idx.iter().map(|&i| f(i)).sum::<f64>() / idx.len() as f64
            };
            let used = || {
                r.deviation_db
                    .iter()
                    .zip(&r.position_weights)
                    .filter(|(_, w)| **w > 0.0)
            };
            Some(Band {
                hz,
                off: mean(&|i| used().map(|(d, w)| w * d[i]).sum()),
                corr: mean(&|i| corr[i]),
                ideal: mean(&|i| s.ideal.curves_db[ci][i]),
                limit: mean(&|i| r.max_db[i]),
                weight: mean(&|i| r.weight[i]),
                spots_apart: mean(&|i| {
                    let (lo, hi) = used().fold((f64::MAX, f64::MIN), |(lo, hi), (d, _)| {
                        (lo.min(d[i]), hi.max(d[i]))
                    });
                    hi - lo
                }),
                spots: used()
                    .map(|(d, _)| idx.iter().map(|&i| d[i]).sum::<f64>() / idx.len() as f64)
                    .collect(),
                below_low_end: hz <= r.lf_cutoff_hz,
            })
        })
        .collect()
}

/// Print each speaker's table and return the bands that fail the check.
fn check(s: &SolvedReview) -> Vec<String> {
    let mut failures = Vec::new();
    println!("{}", s.summary_sentence);
    for (ci, r) in s.regions.iter().enumerate() {
        let corr = shape(s, ci);
        let inside = || (0..s.freqs.len()).filter(|&i| r.in_range[i]);
        let (cut, cut_hz) = inside().fold((0.0f64, 0.0), |m, i| {
            if corr[i] < m.0 {
                (corr[i], s.freqs[i])
            } else {
                m
            }
        });
        let (lift, lift_hz) = inside().fold((0.0f64, 0.0), |m, i| {
            if corr[i] > m.0 {
                (corr[i], s.freqs[i])
            } else {
                m
            }
        });
        let sp = &s.speaker_plots[ci];
        println!(
            "== {}: {:.1} dB from target, was {:.1}; largest lift {lift:+.1} dB at {lift_hz:.0} Hz, \
             largest cut {cut:+.1} dB at {cut_hz:.0} Hz; preamp {:.1} dB; low end {:.0} Hz",
            r.name,
            sp.miss_after_db,
            sp.miss_before_db,
            s.primary.correction.preamp_db,
            r.lf_cutoff_hz
        );
        for g in &sp.gaps {
            println!("   note: {g}");
        }
        println!("     Hz    off  limit   corr  ideal  after  weight  apart [each spot off]");
        let mut reached = (0, 0);
        for (label, from, to) in [
            ("240 Hz-10 kHz", 240.0, 10_100.0),
            ("above 10 kHz, broad only", 10_100.0, 20_500.0),
        ] {
            println!("   {label}");
            for b in bands(s, ci, from, to) {
                let checked = from < 1_000.0;
                let short = b.off.abs() > OFF_DB && b.moved() < MOVE_DB;
                let verdict = match (short, b.reason()) {
                    (false, _) => String::new(),
                    (true, Some(why)) => format!("  LEFT: {why}"),
                    (true, None) if checked => {
                        failures.push(format!(
                            "{} {:.0} Hz: {:.1} dB off, moved {:.1} dB (limit {:.1} dB)",
                            r.name,
                            b.hz,
                            b.off,
                            b.moved(),
                            b.limit
                        ));
                        "  FAIL".to_string()
                    }
                    (true, None) => "  (broad only)".to_string(),
                };
                let after = b.off + b.corr;
                if checked && !b.below_low_end {
                    reached.1 += 1;
                    // Within 1 dB of the curve, or of the ideal under the same limits.
                    if after.abs() <= 1.0 || (b.corr - b.ideal).abs() <= 1.0 {
                        reached.0 += 1;
                    }
                }
                println!(
                    "{:7.0} {:6.1} {:6.1} {:6.1} {:6.1} {:6.1} {:7.2} {:6.1} [{}]{verdict}",
                    b.hz,
                    b.off,
                    b.limit,
                    b.corr,
                    b.ideal,
                    after,
                    b.weight,
                    b.spots_apart,
                    b.spots
                        .iter()
                        .map(|x| format!("{x:.1}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                );
            }
        }
        println!(
            "   {} of {} bands from the low end to 10 kHz within 1 dB of the curve or of the \
             ideal under the same limits",
            reached.0, reached.1
        );
        // The treble droop: what is short from 5 kHz up is lifted most of the way the
        // limit allows.
        let treble: Vec<Band> = bands(s, ci, 4_900.0, 10_100.0)
            .into_iter()
            .filter(|b| b.off < -OFF_DB && b.reason().is_none())
            .collect();
        for b in &treble {
            if b.corr < b.ideal - 1.0 {
                failures.push(format!(
                    "{} {:.0} Hz: treble {:.1} dB short, lifted {:.1} dB; the ideal under the \
                     same limits lifts {:.1} dB",
                    r.name, b.hz, -b.off, b.corr, b.ideal
                ));
            }
        }
        // Whatever the reason a band is left, it is never pushed further from the curve.
        for b in bands(s, ci, 240.0, 10_100.0) {
            if b.off.abs() > OFF_DB && !b.below_low_end && b.moved() < -MOVE_DB {
                failures.push(format!(
                    "{} {:.0} Hz: {:.1} dB off and moved {:.1} dB further away",
                    r.name,
                    b.hz,
                    b.off,
                    -b.moved()
                ));
            }
        }
        for f in s.primary.correction.filters_for(ci) {
            println!("   filter {f:?}");
        }
    }
    failures
}

/// The EasyEffects preset as saved for `s`, read back and applied to each speaker's
/// measured curve, against Review's after-correction curve: the worst band, dB.
fn preset_vs_review(s: &SolvedReview, dir: &std::path::Path) -> f64 {
    let profile = flatfield_export::list_profiles()
        .unwrap_or_else(|_| flatfield_export::builtin_profiles())
        .into_iter()
        .find(|p| p.format == FormatId::Easyeffects)
        .expect("an EasyEffects profile");
    let c = &s.primary.correction;
    std::fs::create_dir_all(dir).unwrap();
    let files = export_named(c, &profile, dir, Some(s.curve().name())).expect("export");
    let exact: Vec<_> = files
        .iter()
        .filter(|f| f.extension().is_some_and(|e| e == "json"))
        .cloned()
        .collect();
    println!(
        "EasyEffects preset: {}",
        exact
            .iter()
            .map(|f| f.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    let names: Vec<String> = c.channels.iter().map(|x| x.name.clone()).collect();
    let got = read_back_response_db(&profile, &exact, &names, &s.freqs).expect("read back");
    let edge = 2f64.powf(1.0 / 6.0);
    let mut worst = 0.0f64;
    for (ci, sp) in s.speaker_plots.iter().enumerate() {
        let off = c.preamp_db + c.channels[ci].gain_db;
        let peak = got[ci].iter().copied().fold(f64::MIN, f64::max);
        assert!(peak <= 0.0, "{}: preset peaks at {peak:+.2} dB", sp.name);
        // The lines start where the sweep did, this far up the grid.
        let skip = s.freqs.len() - sp.predicted_curve.len();
        let mut speaker = 0.0f64;
        for hz in push::centres() {
            let d: Vec<f64> = (skip..s.freqs.len())
                .filter(|&i| s.freqs[i] >= hz / edge && s.freqs[i] < hz * edge)
                .map(|i| {
                    let measured = sp.overall_measured[i - skip].y;
                    measured + got[ci][i] - off - sp.predicted_curve[i - skip].y
                })
                .filter(|d| d.is_finite())
                .collect();
            if !d.is_empty() {
                speaker = speaker.max((d.iter().sum::<f64>() / d.len() as f64).abs());
            }
        }
        println!(
            "{}: saved preset applied to the measured curve is within {speaker:.3} dB of Review's \
             after curve in every band (preset peak {peak:+.2} dB)",
            sp.name
        );
        worst = worst.max(speaker);
    }
    worst
}

#[test]
#[ignore = "needs a copy of the owner's session (FLATFIELD_OWNER_SESSION)"]
fn owner_session_is_corrected_where_it_is_off() {
    let path = std::env::var("FLATFIELD_OWNER_SESSION").expect("set FLATFIELD_OWNER_SESSION");
    let dir = std::env::temp_dir().join(format!("flatfield-owner-weak-{}", std::process::id()));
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
    h.state_mut().open_session(&path);
    assert_eq!(h.state().error_message(), None);
    let started = std::time::Instant::now();
    while h.state().is_solving() || h.state().solved_review().is_none() {
        h.step();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(started.elapsed().as_secs() < 900, "solve did not finish");
    }
    let s = h.state().solved_review().expect("solved").clone();
    // What the stored sweeps themselves measured of distortion: per band, the boost at
    // which it would reach the limit (12: none measurable above the noise).
    let opened = flatfield_session::Session::open(&path).expect("open");
    for p in flatfield_app::review::predict_proven(&opened.session.captures) {
        let held: Vec<String> = p
            .bands
            .iter()
            .filter(|b| (240.0..=10_100.0).contains(&b.hz) && b.clean_db < push::CEILING_DB)
            .map(|b| format!("{:.0} Hz: {:.1} dB", b.hz, b.clean_db))
            .collect();
        println!(
            "{}: bands 240 Hz-10 kHz where the stored sweeps measured distortion that would \
             reach the limit under +12 dB: {}",
            p.label,
            if held.is_empty() {
                "none".to_string()
            } else {
                held.join(", ")
            }
        );
    }
    let failures = check(&s);
    let preset = preset_vs_review(&s, &dir.join("preset"));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(failures.is_empty(), "left alone:\n{}", failures.join("\n"));
    assert!(
        preset <= PRESET_DB,
        "saved preset {preset:.2} dB from Review"
    );
}

/// A small speaker on the solve's grid: level with the curve through the mids, falling
/// away above 4 kHz to 14 dB short at 10 kHz, the same at every spot.
fn drooping_speaker(name: &str) -> ChannelMeasurements {
    let freqs = grid();
    let target = Decisions::default().to_target();
    let curve: Vec<f64> = freqs
        .iter()
        .map(|&f| {
            let droop = if f > 4_000.0 {
                -14.0 * (f / 4_000.0).log2() / (10_000.0f64 / 4_000.0).log2()
            } else {
                0.0
            };
            let bass = if f < 200.0 {
                -24.0 * (200.0 / f).log2()
            } else {
                0.0
            };
            -30.0 + target.shape_db(f) + droop + bass
        })
        .collect();
    ChannelMeasurements {
        name: name.to_string(),
        positions: vec![curve.clone(), curve],
        weights: vec![1.0, 1.0],
    }
}

/// The owner's saved limits of 2026-12-07: every band "clean to +1.0 dB", written when
/// the Level step left 1 dB of room under the output ceiling.
fn one_db_of_room() -> Decisions {
    let bands: Vec<String> = push::centres()
        .into_iter()
        .map(|hz| format!(r#"{{"hz":{hz},"clean_db":1.0,"bad_db":null,"why":"open"}}"#))
        .collect();
    let speakers: Vec<String> = ["Left", "Right"]
        .iter()
        .map(|l| format!(r#"{{"label":"{l}","bands":[{}]}}"#, bands.join(",")))
        .collect();
    serde_json::from_str(&format!(
        r#"{{"target":"laptop","bass_db":0.0,"treble_tilt_db_per_oct":0.0,"max_boost_db":12.0,
            "correct_up_to_hz":10000.0,"channel_mode":"linked","proven":[{}]}}"#,
        speakers.join(",")
    ))
    .expect("decisions")
}

#[test]
fn a_session_saved_with_one_db_of_room_is_still_corrected() {
    let channels = [drooping_speaker("Left"), drooping_speaker("Right")];
    let s = compute_solve(&one_db_of_room(), &channels);
    let failures = check(&s);
    let dir = std::env::temp_dir().join(format!("flatfield-weak-fixture-{}", std::process::id()));
    let preset = preset_vs_review(&s, &dir);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(failures.is_empty(), "left alone:\n{}", failures.join("\n"));
    assert!(
        preset <= PRESET_DB,
        "saved preset {preset:.2} dB from Review"
    );
    // The same speaker with nothing saved at all gets the same correction: neither is
    // held under the +12 dB a lift may reach by a number no measurement gave.
    let fresh = compute_solve(&Decisions::default(), &channels);
    for ci in 0..2 {
        let (a, b) = (shape(&s, ci), shape(&fresh, ci));
        let apart = a
            .iter()
            .zip(&b)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0, f64::max);
        assert!(apart < 0.01, "saved and fresh differ by {apart:.2} dB");
        let lift = a.iter().copied().fold(0.0, f64::max);
        assert!(lift > 9.0, "largest lift only {lift:.1} dB");
    }
}
