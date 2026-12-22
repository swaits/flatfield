//! Measure + tune and Review show one chart per speaker drawn by one function
//! (`chart::speaker_card`) from the same solve: for the same session state the chart
//! input each screen hands the shared chart ([`flatfield_app::chart::shown_input`], every
//! field but the id, bit for bit) is identical, for an opened session and after a spot
//! is measured live.
//!
//! `measure_chart_shots` (ignored: writes files) saves two offscreen wgpu renders of
//! Measure + tune, never a window, under `target/chart-shots/`.

use egui::Vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT as _, Queryable as _};
use flatfield_app::chart::shown_input;
use flatfield_app::{FlatfieldApp, RecentSessions, Screen, synthetic_laptop_backend};
use std::path::{Path, PathBuf};

const SPEAKERS: [&str; 2] = ["Left", "Right"];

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
    let d = std::env::temp_dir().join(format!("flatfield-same-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn harness(size: Vec2, wgpu: bool, dir: &Path) -> Harness<'static, FlatfieldApp> {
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
    h
}

/// The recorded two-spot session, opened, with Review's solve landed.
fn open_session(h: &mut Harness<'_, FlatfieldApp>, dir: &Path) {
    let path = dir.join("old.flatfield");
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/old_session_2spot.flatfield");
    std::fs::copy(fixture, &path).unwrap();
    h.state_mut().open_session(&path);
    h.step();
    step_until(h, "Review's solve", |a| {
        !a.is_solving() && a.solved_review().is_some()
    });
}

/// Each speaker's chart input as `screen` showed it last frame.
fn inputs(h: &mut Harness<'_, FlatfieldApp>, screen: Screen, prefix: &str) -> Vec<Option<u64>> {
    h.state_mut().set_screen(screen);
    h.run_steps(3);
    SPEAKERS
        .iter()
        .map(|s| shown_input(&h.ctx, &format!("{prefix}:{s}")))
        .collect()
}

fn assert_same(h: &mut Harness<'_, FlatfieldApp>, when: &str) {
    let review = inputs(h, Screen::Review, "review");
    let measure = inputs(h, Screen::Measure, "measure");
    eprintln!("{when}: review {review:x?} measure {measure:x?}");
    assert!(
        review.iter().all(Option::is_some),
        "{when}: Review drew no chart"
    );
    assert_eq!(
        measure, review,
        "{when}: Measure + tune's chart input differs from Review's"
    );
}

/// An opened session: Measure + tune shows Review's chart input, speaker for speaker.
#[test]
fn opened_session_measure_shows_reviews_chart() {
    let dir = temp("open");
    let mut h = harness(Vec2::new(1280.0, 720.0), false, &dir);
    open_session(&mut h, &dir);
    assert_same(&mut h, "opened");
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

/// Measured live: mid-spot Measure + tune draws the loop's latest solve (the live feed);
/// once measuring finishes and Review has solved it, both screens show the same input.
#[test]
fn measured_spot_measure_shows_reviews_chart() {
    let dir = temp("live");
    let mut h = harness(Vec2::new(1280.0, 720.0), false, &dir);
    click_button(&mut h, "New measurement");
    click_button(&mut h, "Next: Connect");
    click_button(&mut h, "Next: Level");
    h.state_mut()
        .assume_level_reading(flatfield_app::safe_level::LevelReading {
            bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
            calibrated: false,
        });
    h.step();
    click_button(&mut h, "Next: Measure");
    assert_eq!(h.state().screen(), Screen::Measure);
    click_button(&mut h, "Measure spot 1");
    step_until(&mut h, "a solve during the spot", |s| {
        s.is_measuring() && s.loop_view_of(0).is_some_and(|v| v.solve.is_some())
    });
    let live = SPEAKERS.map(|s| shown_input(&h.ctx, &format!("measure:{s}")));
    assert!(live.iter().all(Option::is_some), "no live chart: {live:x?}");
    step_until(&mut h, "the spot", |s| !s.is_measuring());
    for spot in 2..=h.state().spot_count() {
        click_button(&mut h, "Next spot");
        click_button(&mut h, &format!("Measure spot {spot}"));
        step_until(&mut h, &format!("spot {spot}"), |s| {
            s.measured_spots() == spot && !s.is_measuring()
        });
    }
    while let Some(label) = h.state().close_mic_next() {
        click_button(
            &mut h,
            &format!("Measure {} speaker up close", label.to_lowercase()),
        );
        step_until(&mut h, "close-mic", |s| !s.is_measuring());
    }
    click_button(&mut h, "Next: Review");
    assert_eq!(h.state().screen(), Screen::Review);
    step_until(&mut h, "Review's solve", |a| {
        !a.is_solving() && a.solved_review().is_some()
    });
    assert_same(&mut h, "measured");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Offscreen wgpu renders of Measure + tune on the opened session (never a window): 360
/// px and 1280 px wide, under `target/chart-shots/`; and the charts' height stays put
/// through a reflow back to the same width.
#[test]
#[ignore = "writes screenshots to target/chart-shots"]
fn measure_chart_shots() {
    let out = std::env::var_os("FLATFIELD_SHOTS").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/chart-shots"),
        PathBuf::from,
    );
    std::fs::create_dir_all(&out).unwrap();
    for (w, hgt) in [(360.0f32, 2200.0f32), (1280.0, 1800.0)] {
        let dir = temp(&format!("shot-{w}"));
        let mut h = harness(Vec2::new(w, hgt), true, &dir);
        open_session(&mut h, &dir);
        h.state_mut().set_screen(Screen::Measure);
        h.run_steps(4);
        let before = h.state().measure_charts_rect().expect("charts");
        h.set_size(Vec2::new(w + 300.0, hgt));
        h.run_steps(3);
        h.set_size(Vec2::new(w, hgt));
        h.run_steps(3);
        let after = h.state().measure_charts_rect().expect("charts");
        assert!(
            (before.height() - after.height()).abs() < 0.5,
            "{w}: charts {before:?} -> {after:?} on reflow"
        );
        let img = h.render().expect("offscreen render");
        let path = out.join(format!("measure-same-{w}.png"));
        img.save(&path).unwrap();
        eprintln!("{w}: charts {after:?} -> {}", path.display());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
