//! The played range on Review's chart (Measure draws the same `speaker_card`): lit where
//! the speaker plays, both edges named with the solver's numbers, no numbered pins or
//! gap reason descriptions, the score's "counted where it plays" range, and the
//! Correction lane's proven-lift line wherever a band measured clean above 0 dB; at
//! phone width and desktop width, and with the card's height unchanged by a reflow.
//!
//! `range_screenshots` (ignored: writes files) saves offscreen wgpu renders, never a
//! window, at 360 and 1280 wide into `$FLATFIELD_SHOTS` (else `target/chart-shots/`).

use egui::Vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT as _, Queryable as _};
use flatfield_app::chart::{drawn_words, lane_label_rects, painted};
use flatfield_app::review::SpeakerReviewPlot;
use flatfield_app::{FlatfieldApp, RecentSessions, Screen, synthetic_laptop_backend};
use flatfield_dsp::curves::HouseCurve;
use std::path::{Path, PathBuf};

fn step_until(h: &mut Harness<'_, FlatfieldApp>, what: &str, done: impl Fn(&FlatfieldApp) -> bool) {
    let started = std::time::Instant::now();
    while !done(h.state()) {
        h.step();
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(started.elapsed().as_secs() < 900, "{what} did not finish");
    }
    h.run_steps(2);
}

fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("flatfield-range-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Review of the recorded two-spot session with the Laptop curve, `size` wide.
fn review(size: Vec2, wgpu: bool, dir: &Path) -> Harness<'static, FlatfieldApp> {
    let (sessions, recents) = (
        dir.join("sessions"),
        RecentSessions::at(dir.join("recent.json")),
    );
    let b = Harness::builder().with_size(size).with_render_cursor(false);
    let b = if wgpu { b.wgpu() } else { b };
    let mut h = b.build_eframe(move |cc| {
        let mut a = FlatfieldApp::new(cc, synthetic_laptop_backend(), true);
        a.set_session_store(Some(sessions), Some(recents));
        a.set_countdown_s(0.0);
        a
    });
    step_until(&mut h, "devices", |s| !s.devices_loading());
    let path = dir.join("old.flatfield");
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/old_session_2spot.flatfield");
    std::fs::copy(fixture, &path).unwrap();
    h.state_mut().open_session(&path);
    h.step();
    h.state_mut().set_screen(Screen::Review);
    step_until(&mut h, "every curve", |a| {
        !a.is_solving() && a.review_state().all_curves_ready()
    });
    if h.state().solved_review().unwrap().curve() != HouseCurve::Laptop {
        h.get_all_by_role(egui::Role::Button)
            .find(|n| {
                n.accesskit_node()
                    .label()
                    .is_some_and(|l| l.starts_with("Laptop"))
            })
            .expect("Laptop curve button")
            .click();
        h.run_steps(3);
    }
    h
}

/// An edge as the chart writes it, from the solver's number: `249 Hz`, `13.7 kHz`.
fn edge(f: f64) -> String {
    if f < 1_000.0 {
        format!("{f:.0} Hz")
    } else {
        let k = format!("{:.1}", f / 1_000.0);
        format!("{} kHz", k.trim_end_matches(".0"))
    }
}

/// The low edge the chart lights from: the playable edge, or the sweep's start.
fn low(sp: &SpeakerReviewPlot) -> f64 {
    let from = sp.target_curve.first().map_or(0.0, |p| 10f64.powf(p.x));
    sp.lf_cutoff_hz.max(from)
}

/// Every speaker card's rect (the card fill, taller than 300 px).
fn cards(h: &Harness<'_, FlatfieldApp>) -> Vec<egui::Rect> {
    let card = flatfield_app::theme::Tokens::dark().surface_card;
    h.output()
        .shapes
        .iter()
        .filter_map(|s| match &s.shape {
            egui::Shape::Rect(r) if r.fill == card && r.rect.height() > 300.0 => Some(r.rect),
            _ => None,
        })
        .collect()
}

#[test]
fn played_range_edges_score_and_limit_line_without_pins_at_phone_and_desktop_width() {
    let mut failures = Vec::new();
    for w in [360.0f32, 1280.0] {
        let dir = temp(&format!("w{w}"));
        let mut h = review(Vec2::new(w, 1600.0), false, &dir);
        let s = h.state().solved_review().unwrap().clone();
        let mut fail = |m: String| failures.push(format!("{w}: {m}"));
        for sp in &s.speaker_plots {
            let id = &sp.chart_id;
            let layers = painted(&h.ctx, id);
            let words = drawn_words(&h.ctx, id);
            let (lo, hi) = (edge(low(sp)), edge(sp.high_edge_hz));
            println!(
                "{w} {}: plays {lo} – {hi}, scored to {}, proven {:?}",
                sp.name,
                edge(sp.upper_limit_hz),
                sp.proven.iter().map(|p| (p.x, p.y)).collect::<Vec<_>>()
            );
            if !layers.contains(&"Range") {
                fail(format!("{}: no Range layer in {layers:?}", sp.name));
            }
            // Edge labels carry the solver's edges; whole words where they fit (desktop).
            let (long_lo, long_hi) = (
                format!("lowest it plays · {lo}"),
                format!("highest it plays · {hi}"),
            );
            let has = |t: &str| words.iter().any(|x| x == t);
            let lo_ok = has(&long_lo) || (w < 600.0 && has(&lo));
            let hi_ok = has(&long_hi) || (w < 600.0 && has(&hi));
            if !(lo_ok && hi_ok) {
                fail(format!(
                    "{}: edges {lo}/{hi} not drawn in {words:?}",
                    sp.name
                ));
            }
            // No numbered pin markers and no numbered reason descriptions below the chart.
            if layers.contains(&"Pins") {
                fail(format!("{}: Pins layer still drawn in {layers:?}", sp.name));
            }
            for n in ["1", "2", "3", "4"] {
                if has(n) {
                    fail(format!("{}: numbered pin {n} drawn in {words:?}", sp.name));
                }
            }
            for forbidden in [
                "can't play this low",
                "too quiet to measure, left as it is",
                "the filters can't follow it closer",
                "distorts above +",
                "gets no louder above +",
            ] {
                if h.query_all_by_label_contains(forbidden).next().is_some() {
                    fail(format!(
                        "{}: gap note {forbidden:?} still rendered",
                        sp.name
                    ));
                }
            }
            // The score's range is the counted range.
            let counted = format!("counted where it plays: {lo} – {}", edge(sp.upper_limit_hz));
            if h.query_all_by_label(&counted).next().is_none() {
                fail(format!("{}: {counted:?} not shown", sp.name));
            }
            // The Correction lane's five labels never overlap each other.
            let lane = lane_label_rects(&h.ctx, id);
            let names: Vec<&str> = lane.iter().map(|(t, _)| t.as_str()).collect();
            for want in ["Correction", "boost ↑", "cut ↓"] {
                if !names.contains(&want) {
                    fail(format!(
                        "{}: lane label {want:?} missing in {names:?}",
                        sp.name
                    ));
                }
            }
            if !names
                .iter()
                .any(|t| t.ends_with(" dB") && t.starts_with('+'))
            {
                fail(format!("{}: no boost value in {names:?}", sp.name));
            }
            if !names
                .iter()
                .any(|t| t.ends_with(" dB") && t.starts_with('−'))
            {
                fail(format!("{}: no cut value in {names:?}", sp.name));
            }
            for (i, (ta, ra)) in lane.iter().enumerate() {
                for (tb, rb) in &lane[i + 1..] {
                    if ra.expand(1.0).intersects(*rb) {
                        fail(format!(
                            "{}: lane labels {ta:?} {ra:?} and {tb:?} {rb:?} overlap",
                            sp.name
                        ));
                    }
                }
            }
            // The proven-lift line where any band measured clean above 0 dB.
            let proven = sp.proven.iter().any(|p| p.y > 0.0);
            if layers.contains(&"ProvenLift") != proven {
                fail(format!("{}: ProvenLift drawn ≠ proven {proven}", sp.name));
            }
        }
        // A reflow (narrower, wider, back) leaves every card's height as it was.
        let before = cards(&h);
        if before.is_empty() {
            fail("no speaker card".into());
        }
        if let Some(c) = before.iter().find(|c| c.right() > w + 0.5) {
            fail(format!("a card ends at {:.0}", c.right()));
        }
        for other in [w * 0.8, w * 1.3, w] {
            h.set_size(Vec2::new(other, 1600.0));
            h.run_steps(4);
        }
        let after = cards(&h);
        let hs = |v: &[egui::Rect]| v.iter().map(|r| r.height().round()).collect::<Vec<_>>();
        if hs(&before) != hs(&after) {
            fail(format!(
                "card heights {:?} became {:?}",
                hs(&before),
                hs(&after)
            ));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Offscreen wgpu renders (never a window) of Measure after spot 1 (a live solve with
/// measured lift limits) at 360 and 1280 wide.
#[test]
#[ignore = "writes screenshots"]
fn range_screenshots() {
    let out = std::env::var_os("FLATFIELD_SHOTS").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/chart-shots"),
        PathBuf::from,
    );
    std::fs::create_dir_all(&out).unwrap();
    for (w, hgt) in [(360.0f32, 2600.0f32), (1280.0, 1500.0)] {
        let dir = temp(&format!("shot-{w}"));
        let mut h = measure(Vec2::new(w, hgt), true, &dir);
        let file = out.join(format!("range-{w}.png"));
        h.render().expect("render").save(&file).unwrap();
        println!("saved {}", file.display());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Measure draws the same played range from its live solve, with the proven-lift line
/// once the loop has measured a band clean above 0 dB.
#[test]
fn measure_draws_the_same_range_from_its_live_solve() {
    let dir = temp("measure");
    let h = measure(Vec2::new(1280.0, 900.0), false, &dir);
    let v = h.state().loop_view_of(0).unwrap();
    let s = v.solve.as_ref().expect("a solve");
    for sp in &s.speaker_plots {
        let id = format!("measure:{}", sp.name);
        let layers = painted(&h.ctx, &id);
        let words = drawn_words(&h.ctx, &id);
        println!(
            "{}: {layers:?}, plays {} – {}, proven {:?}",
            sp.name,
            edge(low(sp)),
            edge(sp.high_edge_hz),
            sp.proven.iter().map(|p| (p.x, p.y)).collect::<Vec<_>>()
        );
        assert!(layers.contains(&"Range"), "{}: {layers:?}", sp.name);
        assert!(!layers.contains(&"Pins"), "{}: {layers:?}", sp.name);
        let lo = format!("lowest it plays · {}", edge(low(sp)));
        let hi = format!("highest it plays · {}", edge(sp.high_edge_hz));
        assert!(words.contains(&lo) && words.contains(&hi), "{words:?}");
        for n in ["1", "2", "3", "4"] {
            assert!(!words.iter().any(|w| w == n), "{}: pin {n} drawn", sp.name);
        }
        let proven = sp.proven.iter().any(|p| p.y > 0.0);
        assert_eq!(layers.contains(&"ProvenLift"), proven, "{}", sp.name);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn click_button(h: &mut Harness<'_, FlatfieldApp>, label: &str) {
    h.get_all_by_label(label)
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no button {label:?}"))
        .click();
    h.step();
    h.step();
}

/// Measure after spot 1 on the synthetic laptop, `size` wide.
fn measure(size: Vec2, wgpu: bool, dir: &Path) -> Harness<'static, FlatfieldApp> {
    let (sessions, recents) = (
        dir.join("sessions"),
        RecentSessions::at(dir.join("recent.json")),
    );
    let b = Harness::builder().with_size(size).with_render_cursor(false);
    let b = if wgpu { b.wgpu() } else { b };
    let mut h = b.build_eframe(move |cc| {
        let mut a = FlatfieldApp::new(cc, synthetic_laptop_backend(), true);
        a.set_session_store(Some(sessions), Some(recents));
        a.set_countdown_s(0.0);
        a
    });
    step_until(&mut h, "devices", |s| !s.devices_loading());
    click_button(&mut h, "New measurement");
    click_button(&mut h, "Next: Connect");
    click_button(&mut h, "Next: Level");
    click_button(&mut h, "Next: Measure");
    assert_eq!(h.state().screen(), Screen::Measure);
    click_button(&mut h, "Measure spot 1");
    step_until(&mut h, "the spot", |s| {
        s.measured_spots() == 1 && !s.is_measuring()
    });
    h.run_steps(3);
    h
}
