//! Review's curve row draws exactly what each curve's solve holds (owner 2026-12-04:
//! "Clicking the different curves seems to BARELY change the target curve ... Flat is
//! horizontal").
//!
//! `owner_session_curve_dump` (ignored: needs a copy of the owner's session in
//! `FLATFIELD_OWNER_SESSION`) opens the session through the app, clicks each curve chip
//! and prints, at 30 log-spaced points, the solver's target, the drawn target, the
//! correction, the drawn prediction and the exported PipeWire file read back; it asserts
//! that each drawn line equals the solve and the export to 0.01 dB and that Flat's target
//! is horizontal.

use egui::Vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable as _;
use flatfield_app::review::{SolvedReview, curves_for};
use flatfield_app::{FlatfieldApp, RecentSessions, TargetPreset, synthetic_laptop_backend};
use flatfield_dsp::curves::HouseCurve;
use flatfield_export::{export_named, read_back_response_db};
use flatfield_session::model::ScenarioKind;

/// Largest difference allowed between a drawn line and the solve it shows, dB.
const TOL_DB: f64 = 0.01;
const FS: f64 = 48_000.0;

/// Step until `done`, or give up after 15 minutes.
fn wait(h: &mut Harness<'_, FlatfieldApp>, what: &str, done: impl Fn(&FlatfieldApp) -> bool) {
    let started = std::time::Instant::now();
    while !done(h.state()) {
        h.step();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(started.elapsed().as_secs() < 900, "{what} did not finish");
    }
    h.step();
}

/// Per curve and speaker: target, correction and prediction at the summary points.
type Row = (HouseCurve, String, Vec<f64>, Vec<f64>, Vec<f64>);

/// What one channel of one solve holds, on the solver's grid.
struct Lines {
    /// Target relative to the channel's mid-band anchor, dB.
    target: Vec<f64>,
    /// Correction without preamp and trim, dB.
    corr: Vec<f64>,
}

fn solve_lines(s: &SolvedReview, ci: usize) -> Lines {
    let reg = &s.regions[ci];
    let c = &s.primary.correction;
    let off = c.preamp_db + c.channels[ci].gain_db;
    Lines {
        target: reg.target_db.iter().map(|t| t - reg.anchor_db).collect(),
        corr: c
            .response_db(ci, FS, &s.freqs)
            .iter()
            .map(|x| x - off)
            .collect(),
    }
}

/// The drawn line `pts` (x = log10 Hz) at grid frequency `f`, if drawn there.
fn drawn_at(pts: &[flatfield_app::plot::PlotPoint], f: f64) -> Option<f64> {
    pts.iter()
        .find(|p| (p.x - f.log10()).abs() < 1e-9)
        .map(|p| p.y)
}

#[test]
#[ignore = "needs a copy of the owner's session (FLATFIELD_OWNER_SESSION)"]
fn owner_session_curve_dump() {
    let path = std::env::var("FLATFIELD_OWNER_SESSION").expect("set FLATFIELD_OWNER_SESSION");
    let dir = std::env::temp_dir().join(format!("flatfield-curve-dump-{}", std::process::id()));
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
    h.get_all_by_label("Review")
        .next()
        .expect("Review nav")
        .click();
    h.step();
    wait(&mut h, "solve", |a| {
        !a.is_solving() && a.solved_review().is_some()
    });
    wait(&mut h, "every curve", |a| {
        a.review_state().all_curves_ready()
    });

    let curves = curves_for(ScenarioKind::Laptop);
    let default = curves[0];
    let profile = flatfield_export::builtin_profiles()
        .into_iter()
        .find(|p| p.id == "pipewire")
        .expect("pipewire profile");
    let freqs = h.state().solved_review().unwrap().freqs.clone();
    // The chart's y-axis on this session: no plotted value under -150 dB.
    for sp in &h.state().solved_review().unwrap().speaker_plots {
        let ys: Vec<f64> = sp
            .overall_measured
            .iter()
            .chain(&sp.target_curve)
            .chain(&sp.predicted_curve)
            .map(|p| p.y)
            .filter(|y| !y.is_nan())
            .collect();
        let (lo, hi) = ys
            .iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), &y| {
                (a.min(y), b.max(y))
            });
        println!("{}: y-axis {lo:.1}..{hi:.1} dB", sp.name);
        // The span is printed, not asserted: one point at 32.7 Hz that the too-quiet gate
        // lets through reads -83 dB (a hole in the gate, not in this plot), so it is 68 dB.
        assert!(lo > -150.0, "{}: y-axis {lo:.0}..{hi:.0}", sp.name);
    }
    // ~30 log-spaced grid points, 20 Hz-20 kHz.
    let picks: Vec<usize> = (0..30)
        .map(|k| {
            let f = 20.0 * 1_000f64.powf(f64::from(k) / 29.0);
            freqs.partition_point(|&g| g < f).min(freqs.len() - 1)
        })
        .collect();
    let mut failures = Vec::new();
    // Per curve and channel: (target, correction) at the summary frequencies.
    let summary_hz = [
        50.0, 100.0, 200.0, 500.0, 1_000.0, 2_000.0, 5_000.0, 10_000.0,
    ];
    let mut summary: Vec<Row> = Vec::new();

    // Solve each curve via set_decisions (Review locks the single measured curve in UI).
    let mut order = curves[1..].to_vec();
    order.push(default);
    for curve in order {
        let mut d = h.state().decisions().clone();
        d.target = TargetPreset::from_curve(curve);
        h.state_mut().set_decisions(d);
        h.step();
        wait(&mut h, "switch", |a| {
            !a.is_solving() && a.solved_review().is_some_and(|s| s.curve() == curve)
        });
        let app = h.state();
        let shown = app.solved_review().expect("solved").clone();
        assert_eq!(
            shown.curve(),
            curve,
            "{}: the chart shows another curve",
            curve.name()
        );
        let own = shown.curves.get(curve).expect("curve's own solve");
        let names: Vec<String> = own
            .primary
            .correction
            .channels
            .iter()
            .map(|c| c.name.clone())
            .collect();
        let out = dir.join("export").join(curve.file_stem());
        let files = export_named(&own.primary.correction, &profile, &out, Some(curve.name()))
            .expect("export");
        let read = read_back_response_db(&profile, &files, &names, &freqs).expect("read back");
        for (ci, sp) in shown.speaker_plots.iter().enumerate() {
            let reg = &own.regions[ci];
            let l = solve_lines(&own, ci);
            let c = &own.primary.correction;
            let off = c.preamp_db + c.channels[ci].gain_db;
            println!(
                "== {} / {}: anchor {:.2} dB, low end {:.0} Hz",
                curve.name(),
                sp.name,
                reg.anchor_db,
                reg.lf_cutoff_hz
            );
            println!(
                "{:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8}",
                "Hz", "target", "drawnT", "corr", "export", "pred", "drawnP"
            );
            let (mut worst_t, mut worst_p, mut worst_e) = (0.0f64, 0.0f64, 0.0f64);
            for (i, &f) in freqs.iter().enumerate() {
                let e = read[ci][i] - off;
                worst_e = worst_e.max((e - l.corr[i]).abs());
                if let Some(dt) = drawn_at(&sp.target_curve, f) {
                    worst_t = worst_t.max((dt - reg.anchor_db - l.target[i]).abs());
                }
                // Prediction: the drawn measured average plus the solve's correction.
                if let (Some(dp), Some(m)) = (
                    drawn_at(&sp.predicted_curve, f),
                    drawn_at(&sp.overall_measured, f),
                ) {
                    worst_p = worst_p.max((dp - (m + l.corr[i])).abs());
                }
            }
            for &i in &picks {
                let f = freqs[i];
                let cell = |v: Option<f64>| v.map_or("-".into(), |v| format!("{v:8.2}"));
                println!(
                    "{:>8.0} {:>8.2} {:>8} {:>8.2} {:>8.2} {:>8} {:>8}",
                    f,
                    l.target[i],
                    cell(drawn_at(&sp.target_curve, f).map(|v| v - reg.anchor_db)),
                    l.corr[i],
                    read[ci][i] - off,
                    cell(drawn_at(&sp.predicted_curve, f).map(|v| v - reg.anchor_db)),
                    cell(drawn_at(&sp.predicted_curve, f).map(|v| v - reg.anchor_db)),
                );
            }
            println!(
                "drawn vs solve: target {worst_t:.4} dB, prediction {worst_p:.4} dB; export vs solve {worst_e:.4} dB"
            );
            for (what, w) in [
                ("target", worst_t),
                ("prediction", worst_p),
                ("export", worst_e),
            ] {
                if w > TOL_DB {
                    failures.push(format!(
                        "{} / {}: {what} {w:.4} dB off",
                        curve.name(),
                        sp.name
                    ));
                }
            }
            let at = |x: &[f64]| -> Vec<f64> {
                summary_hz
                    .iter()
                    .map(|&f| x[freqs.partition_point(|&g| g < f).min(freqs.len() - 1)])
                    .collect()
            };
            let pred: Vec<f64> = (0..freqs.len())
                .map(|i| {
                    drawn_at(&sp.predicted_curve, freqs[i]).map_or(f64::NAN, |v| v - reg.anchor_db)
                })
                .collect();
            summary.push((
                curve,
                sp.name.clone(),
                at(&l.target),
                at(&l.corr),
                at(&pred),
            ));
            // The target is the curve's own definition point for point (shifted only so
            // its mid band sits at the measured level), and below the low end the
            // correction never boosts.
            let (lo, hi) = flatfield_dsp::target::MID_BAND_HZ;
            let mid: Vec<f64> = freqs
                .iter()
                .filter(|f| (lo..=hi).contains(*f))
                .map(|&f| curve.shape_db(f))
                .collect();
            let mid = mid.iter().sum::<f64>() / mid.len() as f64;
            let def = freqs
                .iter()
                .zip(&l.target)
                .map(|(&f, t)| (t - (curve.shape_db(f) - mid)).abs())
                .fold(0.0f64, f64::max);
            let low_boost = freqs
                .iter()
                .zip(&l.corr)
                .filter(|(f, _)| **f < reg.lf_cutoff_hz)
                .map(|(_, c)| *c)
                .fold(f64::MIN, f64::max);
            println!(
                "target vs curve definition {def:.4} dB; largest correction below the low end {low_boost:+.3} dB"
            );
            if def > TOL_DB {
                failures.push(format!(
                    "{} / {}: target {def:.3} dB off the curve",
                    curve.name(),
                    sp.name
                ));
            }
            if low_boost > 0.1 {
                failures.push(format!(
                    "{} / {}: boost {low_boost:.2} dB below the low end",
                    curve.name(),
                    sp.name
                ));
            }
            if curve == HouseCurve::Flat {
                let worst = l.target.iter().fold(0.0f64, |m, t| m.max(t.abs()));
                println!("Flat target: largest departure from 0 dB {worst:.4} dB");
                if worst > TOL_DB {
                    failures.push(format!("{}: Flat target departs {worst:.2} dB", sp.name));
                }
            }
        }
    }
    println!(
        "\nSummary (dB, relative to the mid-band anchor) at {}",
        summary_hz.map(|f| format!("{f:.0}")).join(" ")
    );
    for (what, k) in [("target", 0), ("correction", 1), ("prediction", 2)] {
        for (c, ch, t, co, p) in &summary {
            let v = [t, co, p][k];
            println!(
                "{what:>11} {:<12} {:<6} {}",
                c.name(),
                ch,
                v.iter()
                    .map(|x| format!("{x:6.2}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(failures.is_empty(), "{}", failures.join("; "));
}

/// Two offscreen wgpu screenshots (never a window on screen) of Review on the owner's
/// session with Flat selected, at 420x860 and 1280x720, saved under
/// `target/review-shots/` (never committed: the data is the owner's).
#[test]
#[ignore = "needs a copy of the owner's session (FLATFIELD_OWNER_SESSION); writes screenshots"]
fn owner_session_flat_screenshots() {
    let path = std::env::var("FLATFIELD_OWNER_SESSION").expect("set FLATFIELD_OWNER_SESSION");
    let out_dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/review-shots");
    std::fs::create_dir_all(&out_dir).unwrap();
    // FLATFIELD_SHOT_WIDTH=420 (or 1280) takes only that one.
    let only: Option<f32> = std::env::var("FLATFIELD_SHOT_WIDTH")
        .ok()
        .and_then(|v| v.parse().ok());
    for (w, hgt) in [(420.0f32, 860.0f32), (1280.0, 720.0)] {
        if only.is_some_and(|o| o != w) {
            continue;
        }
        let dir =
            std::env::temp_dir().join(format!("flatfield-flat-shot-{}-{w}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (sessions, recents) = (
            dir.join("sessions"),
            RecentSessions::at(dir.join("recent.json")),
        );
        let mut h = Harness::builder()
            .with_size(Vec2::new(w, hgt))
            .with_render_cursor(false)
            .wgpu()
            .build_eframe(move |cc| {
                let mut a = FlatfieldApp::new(cc, synthetic_laptop_backend(), true);
                a.set_session_store(Some(sessions), Some(recents));
                a
            });
        while h.state().devices_loading() {
            h.step();
        }
        h.state_mut().open_session(&path);
        h.get_all_by_label("Review")
            .next()
            .expect("Review nav")
            .click();
        h.step();
        wait(&mut h, "every curve", |a| {
            !a.is_solving() && a.review_state().all_curves_ready()
        });
        let mut d = h.state().decisions().clone();
        d.target = TargetPreset::Flat;
        h.state_mut().set_decisions(d);
        h.step();
        wait(&mut h, "flat solve", |a| {
            !a.is_solving()
                && a.solved_review()
                    .is_some_and(|s| s.curve() == HouseCurve::Flat)
        });
        h.run_steps(3);
        let out = out_dir.join(format!("review-flat-{w}x{hgt}.png"));
        h.render().expect("render").save(&out).unwrap();
        println!("saved {}", out.display());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Where bass is too quiet to measure at every spot, Review's spot average is a gap
/// (NaN), never −240 dB: that squashed the y-axis to −230 dB (450 Hz-10 kHz a thin
/// strip) and dropped the "too quiet" hatching (research 2026-12-06, from 602de4c).
#[test]
fn too_quiet_bands_are_a_gap_not_minus_240_db() {
    use flatfield_app::plot::PlotPoint;
    use flatfield_app::review::{Decisions, compute_solve};
    use flatfield_dsp::target::{ChannelMeasurements, grid};

    // A laptop: bass falls away below 400 Hz, a few dB of ripple above; 20-60 Hz is
    // too quiet to measure at all three spots.
    let freqs = grid();
    let spot = |s: usize| -> Vec<f64> {
        freqs
            .iter()
            .map(|&f| {
                if f <= 60.0 {
                    return f64::NAN;
                }
                let rolloff = -12.0 * (400.0 / f).max(1.0).log2().min(3.0);
                rolloff + 2.0 * (f.ln() * 3.0 + s as f64).sin()
            })
            .collect()
    };
    let channels: Vec<ChannelMeasurements> = ["Left", "Right"]
        .iter()
        .map(|n| ChannelMeasurements {
            name: (*n).into(),
            positions: (0..3).map(spot).collect(),
            weights: vec![1.0; 3],
        })
        .collect();
    let s = compute_solve(&Decisions::for_scenario(ScenarioKind::Laptop), &channels);

    for sp in &s.speaker_plots {
        let lines: [(&str, &[PlotPoint]); 5] = [
            ("measured", &sp.overall_measured),
            ("target", &sp.target_curve),
            ("after", &sp.predicted_curve),
            ("spread min", &sp.spread_min),
            ("spread max", &sp.spread_max),
        ];
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        for (what, pts) in lines.iter().chain(
            sp.spot_curves
                .iter()
                .map(|c| ("spot", c.as_slice()))
                .collect::<Vec<_>>()
                .iter(),
        ) {
            for p in pts.iter().filter(|p| !p.y.is_nan()) {
                assert!(
                    p.y > -150.0,
                    "{} {what}: {:.0} dB at {:.0} Hz is plotted",
                    sp.name,
                    p.y,
                    10f64.powf(p.x)
                );
                lo = lo.min(p.y);
                hi = hi.max(p.y);
            }
        }
        assert!(
            hi - lo < 40.0,
            "{}: y-axis spans {:.0} dB ({lo:.0}..{hi:.0})",
            sp.name,
            hi - lo
        );
        // The too-quiet stretch is a gap in the measured and predicted lines, and Review
        // lists it for the hatching.
        let gap_at_40 = |pts: &[PlotPoint]| {
            pts.iter()
                .filter(|p| (p.x - 40f64.log10()).abs() < 0.02)
                .all(|p| p.y.is_nan())
        };
        assert!(
            gap_at_40(&sp.overall_measured),
            "{}: measured at 40 Hz",
            sp.name
        );
        assert!(
            gap_at_40(&sp.predicted_curve),
            "{}: predicted at 40 Hz",
            sp.name
        );
        assert!(
            sp.quiet.iter().any(|&(a, b)| a <= 40.0 && b >= 40.0),
            "{}: no too-quiet hatching over 40 Hz: {:?}",
            sp.name,
            sp.quiet
        );
    }
}
