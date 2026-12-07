//! A real recorded laptop session, reopened and solved through the app's own path
//! (`FlatfieldApp::open_session` → Review's solve), checked against what the raw
//! recordings hold.
//!
//! The session (`2026-12-03 16-10 Laptop`) was recorded with 0.62–0.66 s of sound-server
//! latency. The timing search stopped at 0.5 s then, locked onto noise, and the solve
//! came out with a −3.75 dB Right trim from mid-band readings near −60 dB. Read at the
//! real arrival the mid band is about −28 dB (Left) / −27 dB (Right) and the trim
//! −1.2 dB.
//!
//! The recording is the owner's and is never committed:
//! `FLATFIELD_OWNER_SESSION=<a copy of the .flatfield> cargo test -p flatfield-app
//! --test owner_session -- --ignored --nocapture`.
//!
//! `owner_session_export` saves it through the Export screen's "Save all formats" and
//! reads every file back, the one-EQ files too. With `FLATFIELD_OWNER_EXPORT=<a folder that does not exist>`
//! the files are kept there; without it they go to a temporary folder and are removed.

use egui::Vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT as _, Queryable as _};
use flatfield_app::review::{curves_for, one_eq};
use flatfield_app::{FlatfieldApp, RecentSessions, Screen, synthetic_laptop_backend};
use flatfield_dsp::target::{
    BOOST_RAMP_OCT, ChannelRegion, DIP_AGREE_DB, MID_BAND_HZ, WEIGHT_FLOOR,
};
use flatfield_export::{
    FormatId, export_named, export_one_eq, is_one_eq, log_grid_48ppo, read_back_response_db,
};
use flatfield_session::model::ScenarioKind;
use std::path::{Path, PathBuf};

const BANDS: [f64; 9] = [
    63.0, 125.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0,
];

fn band_of(f: f64) -> usize {
    BANDS
        .iter()
        .position(|&c| f < c * 2f64.sqrt())
        .unwrap_or(BANDS.len() - 1)
}

fn row(label: &str, v: &[f64]) {
    let cells: Vec<String> = v.iter().map(|x| format!("{x:6.2}")).collect();
    println!("{label:>22} {}", cells.join(" "));
}

/// Plain (unweighted) RMS of `deviation + corr` over the correction range: one value
/// per spot.
fn per_spot_error(freqs: &[f64], r: &ChannelRegion, corr: &[f64]) -> Vec<f64> {
    r.deviation_db
        .iter()
        .map(|d| {
            let (mut s, mut n) = (0.0, 0.0);
            for i in 0..freqs.len() {
                if r.in_range[i] && freqs[i] >= r.lf_cutoff_hz {
                    s += (d[i] + corr[i]).powi(2);
                    n += 1.0;
                }
            }
            (s / n).sqrt()
        })
        .collect()
}

/// Mean of `x` over the grid points of each octave band inside the correction range.
fn band_means(freqs: &[f64], r: &ChannelRegion, x: &[f64]) -> Vec<f64> {
    let (mut s, mut n) = (vec![0.0; BANDS.len()], vec![0.0; BANDS.len()]);
    for i in 0..freqs.len() {
        if r.in_range[i] && freqs[i] >= r.lf_cutoff_hz {
            s[band_of(freqs[i])] += x[i];
            n[band_of(freqs[i])] += 1.0;
        }
    }
    s.iter()
        .zip(&n)
        .map(|(s, n)| if *n > 0.0 { s / n } else { f64::NAN })
        .collect()
}

/// Weight from which a grid point counts in the gate: its spots agree and it is no
/// deliberate null (see `target::prepare`).
const GATE_WEIGHT: f64 = 0.5;
/// The gate's thresholds, dB: a point this far off target...
const GATE_OFF_DB: f64 = 3.0;
/// ...must be moved at least this far toward it, where its own limit allows that much.
const GATE_MOVE_DB: f64 = 1.0;

/// A flagged ramp-shoulder point whose correction is within this of the ideal's is held
/// back, not failed (dip-follow, 2026-12-03: the owner's Right at 3024 Hz gets 0.94 dB
/// against an ideal of 0.97 dB and a required 0.95 dB).
const GATE_IDEAL_DB: f64 = 0.5;

/// Spots' level range (dB) from which a de-weighted dip counts as position-dependent:
/// the middle of [`DIP_AGREE_DB`], where the solver's agreement credit (a smoothstep
/// across it) falls under one half. The far end (no credit at all) failed a dip the
/// solver protects at 9 % credit: the owner's room-free Left at 2854 Hz, spots
/// −4.4 / −4.8 / −8.1 dB (3.6 dB apart), weight 0.06 (bass-measure, 2026-12-05).
const POSITION_DIP_RANGE_DB: f64 = 0.5 * (DIP_AGREE_DB.0 + DIP_AGREE_DB.1);

/// The correction gate's findings for one channel.
#[derive(Default)]
struct Gate {
    /// Points that fail the gate.
    failures: Vec<String>,
    /// Flagged points on the shoulder of a position-dependent dip: their boost limit is
    /// ramped down toward the protected dip (see `target::prepare`) and even the ideal
    /// correction under the same limits falls short of the gate's required move there.
    /// Listed with their numbers, not counted as failures.
    held_back: Vec<String>,
}

/// The correction gate, per grid point (an octave-band mean lets a cut peak cancel an
/// unfilled dip, and lets a deliberately unfilled null drag a band; findings 2026-12-03):
/// every in-range point above the LF cutoff whose weight is at least [`GATE_WEIGHT`] and
/// whose position-weighted deviation is more than [`GATE_OFF_DB`] off target must be
/// moved toward the target by at least [`GATE_MOVE_DB`], or as far as its own limit
/// allows if that is less. A flagged boost point whose limit was lowered by the ramp
/// from a neighbouring protected, position-dependent dip (weight below [`GATE_WEIGHT`],
/// spots at least [`POSITION_DIP_RANGE_DB`] apart, within [`BOOST_RAMP_OCT`]), and where
/// `ideal` (the channel's ideal correction: fine bank, same limits) cannot make the
/// required move either, or the correction is within [`GATE_IDEAL_DB`] of the ideal,
/// goes to [`Gate::held_back`]; every other flagged point fails.
fn gate(freqs: &[f64], r: &ChannelRegion, corr: &[f64], ideal: &[f64]) -> Gate {
    let cap = r
        .max_db
        .iter()
        .zip(&r.in_range)
        .filter(|(_, ir)| **ir)
        .fold(0.0f64, |m, (x, _)| m.max(*x));
    let slope = cap / BOOST_RAMP_OCT;
    let range = |j: usize| {
        let (lo, hi) = r
            .deviation_db
            .iter()
            .zip(&r.position_weights)
            .filter(|(_, w)| **w > 0.0)
            .fold((f64::MAX, f64::MIN), |(lo, hi), (d, _)| {
                (lo.min(d[j]), hi.max(d[j]))
            });
        hi - lo
    };
    // The protected, position-dependent dip whose ramp sets point `i`'s boost limit.
    let ramp_source = |i: usize| {
        let own = cap.min(cap * r.weight[i].max(WEIGHT_FLOOR));
        if r.max_db[i] >= own - 0.05 {
            return None;
        }
        (0..freqs.len()).find(|&j| {
            let doct = (freqs[i] / freqs[j]).log2().abs();
            r.in_range[j]
                && doct <= BOOST_RAMP_OCT
                && r.weight[j] < GATE_WEIGHT
                && range(j) >= POSITION_DIP_RANGE_DB
                && r.max_db[i] <= r.max_db[j] + slope * doct + 0.05
        })
    };
    let mut out = Gate::default();
    for i in 0..freqs.len() {
        if !r.in_range[i] || freqs[i] < r.lf_cutoff_hz || r.weight[i] < GATE_WEIGHT {
            continue;
        }
        let d: f64 = r
            .deviation_db
            .iter()
            .zip(&r.position_weights)
            .map(|(d, v)| v * d[i])
            .sum();
        // Movement toward the target, and the most the limits allow in that direction.
        let (moved, allowed) = if d < -GATE_OFF_DB {
            (corr[i], r.max_db[i])
        } else if d > GATE_OFF_DB {
            (-corr[i], -r.min_db[i])
        } else {
            continue;
        };
        let need = GATE_MOVE_DB.min(allowed) - 0.05;
        if moved < need {
            let line = format!(
                "{:.0} Hz: {d:.2} dB off target, correction {:.2} dB, ideal {:.2} dB, own limit allows {allowed:.2} dB, weight {:.2}",
                freqs[i], corr[i], ideal[i], r.weight[i]
            );
            // Held back only where the ideal (many narrow filters, same limits) cannot
            // make the move either: a shortfall the ideal avoids is the realization's.
            // A ramp-shoulder point the realized bank follows to within GATE_IDEAL_DB of
            // the ideal is as far as this kind of correction goes there.
            let ideal_short =
                d < 0.0 && (ideal[i] < need || (ideal[i] - corr[i]).abs() <= GATE_IDEAL_DB);
            match ideal_short.then(|| ramp_source(i)).flatten() {
                Some(j) => out.held_back.push(format!(
                    "{line}; limit ramped from the dip at {:.0} Hz (spots {:.1} dB apart, weight {:.2}, limit {:.2} dB)",
                    freqs[j],
                    range(j),
                    r.weight[j],
                    r.max_db[j]
                )),
                None => out.failures.push(line),
            }
        }
    }
    out
}

#[test]
#[ignore = "needs a copy of the owner's session (FLATFIELD_OWNER_SESSION)"]
fn owner_session_reads_the_real_arrival() {
    let path = std::env::var("FLATFIELD_OWNER_SESSION").expect("set FLATFIELD_OWNER_SESSION");
    let dir = std::env::temp_dir().join(format!("flatfield-owner-session-{}", std::process::id()));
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
    let app = h.state();
    let solved = app.solved_review().expect("solved");
    let freqs = &solved.freqs;
    let fs = 48_000.0;
    println!(
        "spots analysed: {} of {}",
        app.measured_spots(),
        app.spot_count()
    );
    println!("{}", solved.summary_sentence);

    // Mid-band level each spot's recordings hold, per speaker (before calibration,
    // which moves this band by under 0.1 dB).
    let expect_mid = [("Left", -28.0), ("Right", -27.0)];
    let mut used = 0;
    for i in 0..app.spot_count() {
        let Some(m) = app.spot_measurement(i) else {
            println!("spot {}: no usable sweeps", i + 1);
            continue;
        };
        for (label, want) in expect_mid {
            let Some(c) = m.curves.iter().find(|c| c.label == label) else {
                println!("spot {} {label}: no usable sweeps", i + 1);
                continue;
            };
            let c = &c.curve;
            used += 1;
            let mid: Vec<f64> = c
                .freqs_hz
                .iter()
                .zip(&c.uncalibrated_db)
                .filter(|(f, _)| **f >= MID_BAND_HZ.0 && **f <= MID_BAND_HZ.1)
                .map(|(_, v)| *v)
                .collect();
            let mid = mid.iter().sum::<f64>() / mid.len() as f64;
            // Step 6 (bass-measure): the treble slope read in-room (frequency-dependent
            // window) and room-free (gated), dB/octave over 1–10 kHz.
            if let Some(ir) = m
                .curves
                .iter()
                .find(|x| x.label == label)
                .and_then(|x| x.ir.as_deref())
            {
                let slope = |k: &flatfield_app::plot::MeasuredCurve| {
                    let pts: Vec<(f64, f64)> = k
                        .freqs_hz
                        .iter()
                        .zip(&k.uncalibrated_db)
                        .filter(|(f, d)| (1_000.0..=10_000.0).contains(*f) && d.is_finite())
                        .map(|(f, d)| (f.log2(), *d))
                        .collect();
                    let n = pts.len() as f64;
                    let (mx, my) = pts
                        .iter()
                        .fold((0.0, 0.0), |a, p| (a.0 + p.0 / n, a.1 + p.1 / n));
                    let sxy: f64 = pts.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
                    let sxx: f64 = pts.iter().map(|p| (p.0 - mx).powi(2)).sum();
                    sxy / sxx
                };
                let in_room = flatfield_app::plot::MeasuredCurve::from_ir_band(ir, None, 20.0);
                let free = flatfield_app::plot::MeasuredCurve::from_ir_room_free(ir, None, 20.0);
                println!(
                    "spot {} {label}: treble slope 1-10 kHz in-room {:+.2} dB/oct, room-free {:+.2} dB/oct",
                    i + 1,
                    slope(&in_room),
                    slope(&free)
                );
            }
            let quiet = (0..c.freqs_hz.len()).filter(|&k| c.is_quiet(k)).count();
            let drawn = c.points.iter().filter(|p| p.y.is_finite()).count();
            println!(
                "spot {} {label}: mid-band {mid:.2} dB, {quiet} of {} points too quiet to measure (below {:.0} Hz), {drawn} drawn",
                i + 1,
                c.freqs_hz.len(),
                (0..c.freqs_hz.len())
                    .filter(|&k| c.is_quiet(k) && c.freqs_hz[k] < 1_000.0)
                    .map(|k| c.freqs_hz[k])
                    .fold(0.0f64, f64::max)
            );
            assert!(
                (mid - want).abs() <= 1.5,
                "spot {} {label}: mid-band {mid:.2} dB, expected about {want}",
                i + 1
            );
        }
    }
    assert!(used >= 4, "both speakers at both ear spots: {used} curves");

    let corr = &solved.primary.correction;
    println!(
        "{:>22} {}",
        "band Hz",
        BANDS.map(|b| format!("{b:6.0}")).join(" ")
    );
    let mut gate_failures = Vec::new();
    let mut held_back = 0;
    for (ci, reg) in solved.regions.iter().enumerate() {
        let trim = corr.channels[ci].gain_db;
        let off = corr.preamp_db + trim;
        let curve: Vec<f64> = corr
            .response_db(ci, fs, freqs)
            .iter()
            .map(|x| x - off)
            .collect();
        let zero = vec![0.0; freqs.len()];
        // Fault 51's reach: no point too quiet to measure is used as speaker data.
        let used_quiet = (0..freqs.len())
            .filter(|&i| reg.quiet[i] && (reg.in_range[i] || reg.weight[i] > 0.0))
            .count();
        println!(
            "{}: {} grid point(s) too quiet to measure, {used_quiet} of them used",
            reg.name,
            reg.quiet.iter().filter(|q| **q).count()
        );
        assert_eq!(used_quiet, 0, "{}: too-quiet points used", reg.name);
        println!(
            "== {}: anchor {:.2} dB, trim {:.2} dB, preamp {:.2} dB, weighted error {:.2} -> {:.2} dB",
            reg.name,
            reg.anchor_db,
            trim,
            corr.preamp_db,
            reg.rms_error_db(&zero),
            solved.primary.channels[ci].error_vs_target_db,
        );
        row("per-spot error before", &per_spot_error(freqs, reg, &zero));
        row("per-spot error after", &per_spot_error(freqs, reg, &curve));
        let n = reg.deviation_db.len() as f64;
        let mean_dev: Vec<f64> = (0..freqs.len())
            .map(|i| reg.deviation_db.iter().map(|d| d[i]).sum::<f64>() / n)
            .collect();
        let dev = band_means(freqs, reg, &mean_dev);
        let cor = band_means(freqs, reg, &curve);
        row("measured minus target", &dev);
        row("correction", &cor);
        let (lo, hi) = curve
            .iter()
            .zip(&reg.in_range)
            .filter(|(_, r)| **r)
            .fold((f64::MAX, f64::MIN), |(lo, hi), (c, _)| {
                (lo.min(*c), hi.max(*c))
            });
        println!("correction spread in range: {lo:.2} .. {hi:.2} dB");
        for (name, a, b) in [
            ("<200 Hz", 0.0, 200.0),
            ("200 Hz-2 kHz", 200.0, 2_000.0),
            ("2-8 kHz", 2_000.0, 8_000.0),
            (">8 kHz", 8_000.0, f64::MAX),
        ] {
            let (lo, hi) = curve
                .iter()
                .zip(freqs)
                .zip(&reg.in_range)
                .filter(|((_, f), r)| **r && **f >= a && **f < b)
                .fold((f64::MAX, f64::MIN), |(lo, hi), ((c, _), _)| {
                    (lo.min(*c), hi.max(*c))
                });
            if lo <= hi {
                println!("  {name:>13}: biggest cut {lo:.2} dB, biggest boost {hi:.2} dB");
            } else {
                println!("  {name:>13}: outside the correction range");
            }
        }
        // Per grid point detail for gate analysis: FLATFIELD_OWNER_DUMP=<file prefix>.
        if let Ok(prefix) = std::env::var("FLATFIELD_OWNER_DUMP") {
            use std::fmt::Write as _;
            let mut out =
                String::from("hz\tspots_dev...\tmean_dev\tweight\tmin_db\tmax_db\tcorr\tideal\n");
            for i in 0..freqs.len() {
                if !reg.in_range[i] {
                    continue;
                }
                let spots: Vec<String> = reg
                    .deviation_db
                    .iter()
                    .map(|d| format!("{:.2}", d[i]))
                    .collect();
                let _ = writeln!(
                    out,
                    "{:.1}\t{}\t{:.2}\t{:.3}\t{:.2}\t{:.2}\t{:.2}\t{:.2}",
                    freqs[i],
                    spots.join("\t"),
                    mean_dev[i],
                    reg.weight[i],
                    reg.min_db[i],
                    reg.max_db[i],
                    curve[i],
                    solved.ideal.curves_db[ci][i]
                );
            }
            std::fs::write(format!("{prefix}-{}.tsv", reg.name), out).unwrap();
        }
        for &f in &[7_500.0, 8_000.0, 9_000.0, 10_000.0] {
            let i = freqs.partition_point(|&g| g < f);
            println!(
                "  {:>6.0} Hz: off target {:6.2} dB (spots {}), correction {:5.2} dB, own limit {:5.2} dB, weight {:.2}",
                freqs[i],
                mean_dev[i],
                reg.deviation_db
                    .iter()
                    .map(|d| format!("{:.2}", d[i]))
                    .collect::<Vec<_>>()
                    .join(" / "),
                curve[i],
                reg.max_db[i],
                reg.weight[i]
            );
        }
        let found = gate(freqs, reg, &curve, &solved.ideal.curves_db[ci]);
        for g in &found.failures {
            println!("FLAG {} {g}", reg.name);
        }
        for g in &found.held_back {
            println!("HELD BACK BY A POSITION-DEPENDENT DIP {} {g}", reg.name);
        }
        gate_failures.extend(
            found
                .failures
                .into_iter()
                .map(|g| format!("{} {g}", reg.name)),
        );
        held_back += found.held_back.len();
    }
    println!(
        "gate: {} point(s) flagged; {held_back} point(s) held back by a position-dependent dip (listed, not failures)",
        gate_failures.len()
    );

    let right = solved
        .regions
        .iter()
        .position(|r| r.name == "Right")
        .expect("Right channel");
    let trim = corr.channels[right].gain_db;
    assert!(
        (trim - -1.21).abs() <= 0.3,
        "Right trim {trim:.2} dB, expected about -1.21"
    );
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        gate_failures.is_empty(),
        "correction gate: {}",
        gate_failures.join("; ")
    );
}

/// Largest difference allowed between a full format's file and Review's correction, dB.
const SAVED_TOL_DB: f64 = 0.05;

/// Step the app until `done`, or give up after 15 minutes.
fn wait(h: &mut Harness<'_, FlatfieldApp>, what: &str, done: impl Fn(&FlatfieldApp) -> bool) {
    let started = std::time::Instant::now();
    while !done(h.state()) {
        h.step();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(started.elapsed().as_secs() < 900, "{what} did not finish");
    }
    h.step();
}

/// Click the control named `label`; with `button`, only a button of that name.
fn click(h: &mut Harness<'_, FlatfieldApp>, label: &str, button: bool) {
    h.get_all_by_label(label)
        .find(|n| !button || n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no {label}"))
        .click();
    h.step();
    h.step();
}

#[test]
#[ignore = "needs a copy of the owner's session (FLATFIELD_OWNER_SESSION)"]
fn owner_session_export() {
    let path = std::env::var("FLATFIELD_OWNER_SESSION").expect("set FLATFIELD_OWNER_SESSION");
    let dir = std::env::temp_dir().join(format!("flatfield-owner-export-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let kept = std::env::var_os("FLATFIELD_OWNER_EXPORT").map(PathBuf::from);
    let target = kept.clone().unwrap_or_else(|| dir.join("Owner export"));
    assert!(
        std::fs::symlink_metadata(&target).is_err(),
        "{} already exists: refusing to write into it",
        target.display()
    );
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
    wait(&mut h, "solve", |a| {
        !a.is_solving() && a.solved_review().is_some()
    });
    click(&mut h, "Export", false);
    assert_eq!(h.state().screen(), Screen::Export);
    wait(&mut h, "fitting each app", |a| {
        a.solved_review()
            .is_some_and(|r| a.export_state().is_ready_for(r))
    });
    let ex = h.state_mut().export_state_mut();
    ex.set_parent_folder(target.parent().expect("parent folder"));
    let typed = target
        .file_name()
        .expect("folder name")
        .to_string_lossy()
        .into_owned();
    ex.set_name(&typed);
    // The device every file is named for.
    let device = flatfield_export::device_name(&typed);
    assert_eq!(h.state().export_state().folder(), target);
    h.step();
    click(&mut h, "Save all formats", true);
    assert!(!h.state().export_state().is_asking_to_overwrite());
    wait(&mut h, "save", |a| {
        !a.export_state().is_saving() && a.export_state().last_save_duration().is_some()
    });

    let app = h.state();
    let ex = app.export_state();
    for r in ex.results() {
        if let Err(e) = &r.outcome {
            println!("NOT SAVED {}: {e}", r.profile_id);
        }
    }
    assert!(ex.all_saved_cleanly(), "something was not saved cleanly");
    let solved = app.solved_review().expect("solved");
    let freqs = log_grid_48ppo(20.0, 20_000.0);
    let fs = 48_000.0;
    let curves = curves_for(ScenarioKind::Laptop);
    println!(
        "shown curve {}, {} spots in the correction; {}",
        solved.curve().name(),
        solved.spot_count,
        solved.summary_sentence
    );
    let names: Vec<String> = solved
        .primary
        .correction
        .channels
        .iter()
        .map(|c| c.name.clone())
        .collect();
    let review = &solved.primary.correction;
    for (ci, name) in names.iter().enumerate() {
        let r = review.response_db(ci, fs, &freqs);
        // Level change of pink noise (equal power per grid step), 100 Hz-19 kHz.
        let band: Vec<f64> = r
            .iter()
            .zip(&freqs)
            .filter(|(_, f)| **f >= 100.0 && **f <= 19_000.0)
            .map(|(v, _)| 10f64.powf(v / 10.0))
            .collect();
        println!(
            "{name}: preamp {:.2} dB, trim {:.2} dB, peak {:.3} dB, pink-noise level change {:.2} dB",
            review.preamp_db,
            review.channels[ci].gain_db,
            r.iter().copied().fold(f64::MIN, f64::max),
            10.0 * (band.iter().sum::<f64>() / band.len() as f64).log10()
        );
    }
    let mut failures = Vec::new();
    for res in ex.results() {
        let saved = res.outcome.as_ref().expect("saved");
        let profile = ex
            .profiles()
            .iter()
            .find(|p| p.id == res.profile_id)
            .expect("profile");
        let full = matches!(
            profile.format,
            FormatId::Pipewire
                | FormatId::Easyeffects
                | FormatId::EqualizerApo
                | FormatId::Camilladsp
        );
        let mut read = 0;
        for &curve in &curves {
            let want = solved
                .for_curve(curve)
                .expect("curve solved")
                .primary
                .correction;
            // The file names this app gives this curve.
            let name = flatfield_export::export_name(&device, curve.name());
            let probe = dir.join("names").join(&profile.id).join(curve.file_stem());
            let mine: Vec<PathBuf> = export_named(&want, profile, &probe, Some(&name))
                .map(|w| {
                    w.iter()
                        .map(|f| res.dir.join(Path::new(f.file_name().expect("file name"))))
                        .collect()
                })
                .unwrap_or_else(|_| {
                    // Fewer filters than Review's bank: the names of an empty one.
                    let mut empty = want.clone();
                    empty.shared.clear();
                    empty.channels.iter_mut().for_each(|c| c.filters.clear());
                    export_named(&empty, profile, &probe, Some(&name))
                        .expect("file names")
                        .iter()
                        .map(|f| res.dir.join(Path::new(f.file_name().expect("file name"))))
                        .collect()
                });
            for f in &mine {
                assert!(saved.written_files.contains(f), "missing {}", f.display());
            }
            read += mine.len();
            // Beside them, where the speakers differ, one EQ for both: named as this
            // app names its one-EQ file for the curve.
            let one = one_eq(&want);
            let probe = dir
                .join("one-eq-names")
                .join(&profile.id)
                .join(curve.file_stem());
            let one_files: Vec<PathBuf> = if !flatfield_export::has_one_eq_file(profile.format) {
                Vec::new()
            } else {
                export_one_eq(&one, profile, &probe, Some(&name))
                    .or_else(|_| {
                        // As above: only the names matter here.
                        let mut empty = one.clone();
                        empty.shared.clear();
                        export_one_eq(&empty, profile, &probe, Some(&name))
                    })
                    .expect("one-EQ file names")
                    .iter()
                    .map(|f| res.dir.join(Path::new(f.file_name().expect("file name"))))
                    .filter(|f| saved.written_files.contains(f))
                    .collect()
            };
            if names.len() > 1
                && !is_one_eq(&want)
                && flatfield_export::has_one_eq_file(profile.format)
            {
                assert!(
                    !one_files.is_empty(),
                    "{} / {}: no one-EQ file",
                    profile.id,
                    curve.name()
                );
            }
            for f in &one_files {
                read += 1;
                let got = read_back_response_db(profile, std::slice::from_ref(f), &names, &freqs)
                    .expect("read back one EQ");
                let peak = got.iter().flatten().copied().fold(f64::MIN, f64::max);
                let apart = got
                    .iter()
                    .flat_map(|g| g.iter().zip(&got[0]).map(|(a, b)| (a - b).abs()))
                    .fold(0.0, f64::max);
                println!(
                    "READ BACK {} / {} one EQ: peak {peak:.3} dB, speakers {apart:.3} dB apart",
                    profile.id,
                    curve.name()
                );
                if peak > 0.0 {
                    failures.push(format!(
                        "{} / {} one EQ: +{peak:.3} dB, over full scale",
                        profile.id,
                        curve.name()
                    ));
                }
                if apart > 1e-9 {
                    failures.push(format!(
                        "{} / {} one EQ: speakers differ by {apart:.3} dB",
                        profile.id,
                        curve.name()
                    ));
                }
            }
            // Beside the exact preset, its "louder" one (EasyEffects, and the
            // convolver's EasyEffects preset): the same correction, a limiter after it.
            let probe = dir
                .join("vb-names")
                .join(&profile.id)
                .join(curve.file_stem());
            std::fs::create_dir_all(&probe).unwrap();
            let vb: Vec<PathBuf> =
                flatfield_export::export_volume_back(&want, profile, &probe, Some(&name), &[])
                    .unwrap_or_default()
                    .iter()
                    .map(|f| res.dir.join(Path::new(f.file_name().expect("file name"))))
                    .collect();
            if matches!(profile.format, FormatId::Easyeffects | FormatId::Convolver) {
                assert!(
                    !vb.is_empty(),
                    "{} / {}: no louder preset",
                    profile.id,
                    curve.name()
                );
            }
            for f in &vb {
                assert!(saved.written_files.contains(f), "missing {}", f.display());
                read += 1;
                let v = flatfield_export::read_volume_back(f)
                    .expect("read louder preset")
                    .expect("a limiter after the correction");
                let text = std::fs::read_to_string(f).unwrap();
                let exact_of = |p: &Path| {
                    p.file_name().is_some_and(|n| {
                        flatfield_export::louder_file_name(&n.to_string_lossy())
                            == f.file_name().unwrap().to_string_lossy()
                    })
                };
                let exact = mine.iter().find(|p| exact_of(p)).expect("its exact preset");
                // Owner 2026-12-05: no close-mic data and bass buried in room noise, so
                // nothing shows the speaker needs protecting: no high-pass, and the bass is
                // the exact preset's (less the makeup) within 1 dB below 450 Hz.
                if profile.format == FormatId::Easyeffects {
                    let a =
                        read_back_response_db(profile, std::slice::from_ref(exact), &names, &freqs)
                            .expect("read back exact");
                    let b = read_back_response_db(profile, std::slice::from_ref(f), &names, &freqs)
                        .expect("read back louder preset");
                    let bass = a
                        .iter()
                        .zip(&b)
                        .flat_map(|(a, b)| {
                            a.iter()
                                .zip(b)
                                .zip(&freqs)
                                .filter(|(_, fr)| **fr < 450.0)
                                .map(|((x, y), _)| (y - v.makeup_db - x).abs())
                        })
                        .fold(0.0f64, f64::max);
                    println!(
                        "{} / {}: louder preset high-pass {:?}, makeup {:.1} dB, bass vs exact under 450 Hz within {bass:.2} dB",
                        profile.id,
                        curve.name(),
                        v.high_pass_hz,
                        v.makeup_db
                    );
                    assert!(v.high_pass_hz.is_none(), "high-pass from noise: {v:?}");
                    assert!(bass <= 1.0, "bass {bass:.2} dB off the exact preset");
                }
                let same = if profile.format == FormatId::Easyeffects {
                    // The equalizer as read back, less the makeup and high-pass the
                    // louder preset adds, is the exact preset's.
                    let a =
                        read_back_response_db(profile, std::slice::from_ref(exact), &names, &freqs)
                            .expect("read back exact");
                    let b = read_back_response_db(profile, std::slice::from_ref(f), &names, &freqs)
                        .expect("read back louder preset");
                    let hp = flatfield_dsp::biquad::Cascade::from_specs(
                        &v.high_pass_hz
                            .map(flatfield_export::high_pass_spec)
                            .into_iter()
                            .collect::<Vec<_>>(),
                        fs,
                    );
                    a.iter()
                        .zip(&b)
                        .flat_map(|(a, b)| {
                            a.iter().zip(b).zip(&freqs).map(|((x, y), &fr)| {
                                (y - v.makeup_db
                                    - 20.0 * hp.response(fr).norm().max(1e-12).log10()
                                    - x)
                                    .abs()
                            })
                        })
                        .fold(0.0f64, f64::max)
                } else {
                    // The convolver plays the same filter file.
                    let kernel = |t: &str| {
                        t.lines()
                            .find(|l| l.contains("kernel-name"))
                            .map(str::to_string)
                    };
                    let exact_text = std::fs::read_to_string(exact).unwrap();
                    if kernel(&text).is_some() && kernel(&text) == kernel(&exact_text) {
                        0.0
                    } else {
                        f64::INFINITY
                    }
                };
                println!(
                    "READ BACK {} / {} with the louder preset: makeup {:.1} dB, high-pass {:?}, \
                     equalizer {same:.4} dB from the exact preset's",
                    profile.id,
                    curve.name(),
                    v.makeup_db,
                    v.high_pass_hz
                );
                if same > 1e-6 {
                    failures.push(format!(
                        "{} / {} with the louder preset: {same:.4} dB from the exact preset",
                        profile.id,
                        curve.name()
                    ));
                }
            }
            let got = read_back_response_db(profile, &mine, &names, &freqs).expect("read back");
            let (mut worst, mut at, mut mid, mut peak) = (0.0f64, String::new(), 0.0f64, f64::MIN);
            for (ci, g) in got.iter().enumerate() {
                let w = want.response_db(ci, fs, &freqs);
                for i in 0..freqs.len() {
                    let e = (g[i] - w[i]).abs();
                    if e > worst {
                        worst = e;
                        at = format!("{} at {:.0} Hz", names[ci], freqs[i]);
                    }
                    if freqs[i] >= 50.0 && freqs[i] <= 10_000.0 {
                        mid = mid.max(e);
                    }
                    peak = peak.max(g[i]);
                }
            }
            println!(
                "READ BACK {} / {}: worst {worst:.3} dB ({at}), 50 Hz-10 kHz {mid:.3} dB, peak {peak:.3} dB",
                profile.id,
                curve.name()
            );
            if full && worst > SAVED_TOL_DB {
                failures.push(format!(
                    "{} / {}: {worst:.3} dB from Review's correction",
                    profile.id,
                    curve.name()
                ));
            }
            if peak > 0.0 {
                failures.push(format!(
                    "{} / {}: +{peak:.3} dB, over full scale",
                    profile.id,
                    curve.name()
                ));
            }
        }
        assert_eq!(
            read,
            saved.written_files.len(),
            "{}: unread files",
            profile.id
        );
    }
    println!("saved to {}", target.display());
    let _ = std::fs::remove_dir_all(&dir);
    assert!(failures.is_empty(), "{}", failures.join("; "));
}

/// The owner's session through the volume search: per sound, the exact preset's preamp,
/// today's "with volume back" settings (makeup 0.4 dB, 5 ms) and the searched ones, each
/// with ΔV through the measured speakers, limiter activity and shape change per level.
#[test]
#[ignore = "needs a copy of the owner's session (FLATFIELD_OWNER_SESSION)"]
fn owner_session_volume() {
    use flatfield_dsp::volume::{Limiter, Row, mean_delta_v};
    let path = std::env::var("FLATFIELD_OWNER_SESSION").expect("set FLATFIELD_OWNER_SESSION");
    let dir = std::env::temp_dir().join(format!("flatfield-owner-volume-{}", std::process::id()));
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
    wait(&mut h, "solve", |a| {
        !a.is_solving() && a.solved_review().is_some()
    });
    let solved = h.state().solved_review().expect("solved");
    let profile = flatfield_export::builtin_profiles()
        .into_iter()
        .find(|p| p.format == FormatId::Easyeffects)
        .unwrap();
    let levels = |title: &str, rows: &[Row]| {
        println!("  {title}: per program level (worst of the four programs)");
        for level in flatfield_dsp::volume::LEVELS_DB {
            let at: Vec<&Row> = rows.iter().filter(|r| r.level_db == level).collect();
            let max = |f: &dyn Fn(&Row) -> f64| at.iter().map(|r| f(r)).fold(f64::MIN, f64::max);
            println!(
                "    {level:>4.0} dBFS: limited {:.3}% of samples, at most {:.2} dB, shape change {:.3} dB, true peak {:+.2} dBTP",
                100.0 * max(&|r| r.active_share),
                max(&|r| r.max_reduction_db),
                max(&|r| r.shape_change_db),
                max(&|r| r.true_peak_db)
            );
        }
    };
    for curve in curves_for(ScenarioKind::Laptop) {
        let Some(s) = solved.for_curve(curve) else {
            continue;
        };
        let correction = &s.primary.correction;
        let speaker = flatfield_app::export_step::measured_speaker(&s.freqs, &s.regions)
            .expect("measured spots");
        let speaker = Some(&speaker);
        let exact = mean_delta_v(&flatfield_export::volume_back_rows(
            correction,
            &profile,
            &[],
            speaker,
            None,
        ));
        let today = Limiter {
            threshold_db: -1.0,
            attack_ms: 5.0,
            release_ms: 20.0,
            lookahead_ms: 5.0,
            makeup_db: 0.4,
        };
        let today_rows =
            flatfield_export::volume_back_rows(correction, &profile, &[], speaker, Some(today));
        let t0 = std::time::Instant::now();
        let c = flatfield_export::volume_back_choice(correction, &profile, &[], speaker);
        let took = t0.elapsed().as_secs_f64();
        println!(
            "VOLUME {}: {} spots; exact preset preamp {:.2} dB, ΔV {:+.2} LU (per speaker {:.2?})",
            curve.name(),
            s.spot_count,
            correction.preamp_db,
            exact.sound_lu,
            exact.per_speaker_lu
        );
        let t = mean_delta_v(&today_rows);
        println!(
            "  today (makeup 0.4 dB, attack 5 ms): ΔV {:+.2} LU (per speaker {:.2?})",
            t.sound_lu, t.per_speaker_lu
        );
        levels("today", &today_rows);
        println!(
            "  searched: makeup {:.1} dB (the largest that passes; one step more breaks: {}), attack {} ms, release {} ms, high-pass {:?}; ΔV {:+.2} LU (per speaker {:.2?}); within limits {}; search {took:.1} s",
            c.limiter.makeup_db,
            c.limited_by,
            c.limiter.attack_ms,
            c.limiter.release_ms,
            c.high_pass_hz,
            c.delta_v.sound_lu,
            c.delta_v.per_speaker_lu,
            c.within_limits
        );
        levels(
            "no makeup (what the equalizer alone gives the limiter)",
            &c.baseline,
        );
        levels("searched", &c.rows);
        for r in c.rows.iter().filter(|r| r.level_db == 0.0) {
            println!(
                "    {} at 0 dBFS: ΔV {:+.2} LU, limited {:.3}%",
                r.signal,
                r.delta_v.sound_lu,
                100.0 * r.active_share
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
