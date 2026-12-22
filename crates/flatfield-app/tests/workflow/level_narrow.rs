//! The Level step on a phone-width (420 px) window: the whole flow from Home gets through
//! it to Measure, its buttons are reachable, the band tiles wrap into rows and nothing
//! runs past the window's edge.

use egui::{Rect, Vec2};
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::theme::{BOTTOM_BAR_HEIGHT, RADIUS_CHIP, Tokens};
use flatfield_app::{FlatfieldApp, Screen, ThemeMode};
use flatfield_audio::FakeBackend;
use std::path::PathBuf;
use std::sync::Arc;

const CAL: &str = include_str!("../fixtures/umik2_8107550.txt");
const W: f32 = 420.0;
const H: f32 = 860.0;

/// A speaker the mic hears 20 dB down, in a room with steady noise.
fn room() -> Arc<FakeBackend> {
    let mut b = FakeBackend::delay_gain(240, 0.092);
    b.ambient = (0..48_000)
        .map(|i| 1e-4 * ((i * 7919 % 1000) as f64 / 500.0 - 1.0))
        .collect();
    Arc::new(b)
}

fn app(size: Vec2, wgpu: bool) -> Harness<'static, FlatfieldApp> {
    let backend = room();
    let b = Harness::builder().with_size(size).with_render_cursor(false);
    let b = if wgpu { b.wgpu() } else { b };
    let mut h = b.build_eframe(move |cc| {
        let mut a = FlatfieldApp::new(cc, backend, true);
        a.set_countdown_s(0.0);
        a.set_session_store(None, None);
        a.set_theme_mode(ThemeMode::Dark);
        a
    });
    wait(&mut h, "devices", |s| !s.devices_loading());
    h
}

fn wait(h: &mut Harness<'_, FlatfieldApp>, what: &str, done: impl Fn(&FlatfieldApp) -> bool) {
    let started = std::time::Instant::now();
    while !done(h.state()) {
        h.step();
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert!(
            started.elapsed().as_secs() < 300,
            "never got to: {what} (on {:?}, error {:?})",
            h.state().screen(),
            h.state().error_message()
        );
    }
    h.step();
    h.step();
}

/// Where the button named `label` is.
fn button(h: &Harness<'_, FlatfieldApp>, label: &str) -> Rect {
    h.get_all_by_label(label)
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no {label} button"))
        .rect()
}

/// A real pointer click on the button named `label`, which must be wholly on screen:
/// inside the window, and above the bottom bar unless it is one of the bar's own.
fn click(h: &mut Harness<'_, FlatfieldApp>, label: &str) {
    let r = button(h, label);
    let window = h.ctx.content_rect();
    let bar_top = window.bottom() - BOTTOM_BAR_HEIGHT;
    assert!(
        window.expand(0.5).contains_rect(r),
        "{label} is off screen: {r:?}"
    );
    // Only the bottom bar's own "Next: …" may be down in the bar.
    assert!(
        label.starts_with("Next: ") || r.bottom() <= bar_top,
        "{label} is under the bottom bar: {r:?}"
    );
    h.get_all_by_label(label)
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .expect("button")
        .click();
    h.step();
    h.step();
}

/// Every painted text, with where its ink is and whether it was cut short with "…".
fn texts(h: &Harness<'_, FlatfieldApp>) -> Vec<(String, Rect, bool)> {
    fn walk(s: &egui::Shape, out: &mut Vec<(String, Rect, bool)>) {
        match s {
            egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
            egui::Shape::Text(t) => out.push((
                t.galley.text().to_string(),
                t.galley.mesh_bounds.translate(t.pos.to_vec2()),
                t.galley.elided,
            )),
            _ => {}
        }
    }
    let mut out = Vec::new();
    for c in &h.output().shapes {
        walk(&c.shape, &mut out);
    }
    out
}

/// The band tiles painted: the small input-coloured boxes of the Level page.
fn tiles(h: &Harness<'_, FlatfieldApp>) -> Vec<Rect> {
    let fill = Tokens::dark().surface_input;
    h.output()
        .shapes
        .iter()
        .filter_map(|s| match &s.shape {
            egui::Shape::Rect(r)
                if r.fill == fill
                    && r.corner_radius == egui::CornerRadius::same(RADIUS_CHIP)
                    && (60.0..=80.0).contains(&r.rect.height()) =>
            {
                Some(r.rect)
            }
            _ => None,
        })
        .collect()
}

/// Nothing on the Level page runs past the window, and all band tiles show whole,
/// wrapped into rows that do not overlap.
fn assert_level_fits(h: &Harness<'_, FlatfieldApp>, state: &str) {
    let page = h.state().page_content_rect().expect("page drawn");
    assert!(page.right() <= W + 0.5, "{state}: page {page:?}");
    for (text, ink, elided) in texts(h) {
        if text.trim().is_empty() {
            continue;
        }
        assert!(
            ink.left() >= -0.5 && ink.right() <= W + 0.5,
            "{state}: {text:?} runs past the window: {ink:?}"
        );
        assert!(!elided, "{state}: {text:?} is cut short");
    }
    let tiles = tiles(h);
    let expected = if h.state().scenario() == flatfield_app::Scenario::Laptop {
        9
    } else {
        10
    };
    assert_eq!(tiles.len(), expected, "{state}: {tiles:?}");
    let mut rows: Vec<i32> = tiles.iter().map(|t| t.top().round() as i32).collect();
    rows.sort_unstable();
    rows.dedup();
    assert!(rows.len() >= 2, "{state}: the tiles wrap: {tiles:?}");
    for (i, a) in tiles.iter().enumerate() {
        assert!(
            a.left() >= page.left() - 0.5 && a.right() <= W + 0.5,
            "{state}: tile {a:?} outside {page:?}"
        );
        for b in &tiles[i + 1..] {
            assert!(
                !a.shrink(0.5).intersects(b.shrink(0.5)),
                "{state}: tiles {a:?} and {b:?} overlap"
            );
        }
    }
}

/// From Home to the Level page of a new measurement of the setup on `card`.
fn to_level(h: &mut Harness<'_, FlatfieldApp>, card: Option<(&str, &str)>) {
    click(h, "New measurement");
    if let Some((card, answer)) = card {
        for label in [card, answer] {
            h.get_all_by_label(label)
                .next()
                .unwrap_or_else(|| panic!("no {label}"))
                .scroll_to_me();
            h.step();
            h.step();
            h.get_all_by_label(label)
                .next()
                .unwrap_or_else(|| panic!("no {label}"))
                .click_accesskit();
            h.step();
            h.step();
        }
        assert!(h.state().has_subwoofer(), "answered");
    }
    click(h, "Next: Connect");
    h.state_mut().load_cal_bytes("8107550.txt", CAL.as_bytes());
    h.step();
    h.step();
    click(h, "Next: Level");
    assert_eq!(h.state().screen(), Screen::Level);
}

fn start_and_settle(h: &mut Harness<'_, FlatfieldApp>) {
    click(h, "Start test sound");
    assert!(h.state().is_level_running(), "the test sound started");
    let stop = button(h, "Stop sound");
    assert!(
        stop.left() >= 0.0 && stop.right() <= W + 0.5 && stop.bottom() <= H,
        "Stop sound {stop:?}"
    );
    wait(h, "a settled level reading", |s| {
        s.level_view()
            .and_then(|v| v.assessment.as_ref())
            .is_some_and(|a| a.instruction.is_settled())
    });
}

/// The flow gets through Level at phone width, with the plain page (a laptop) and with
/// the tallest one (a desk with a subwoofer, which adds the reminder card on top).
#[test]
fn level_leads_on_to_measure_at_phone_width() {
    for card in [None, Some(("Stereo", "Add subwoofer"))] {
        let mut h = app(Vec2::new(W, H), false);
        to_level(&mut h, card);
        assert_level_fits(&h, &format!("{card:?} before the sound"));
        start_and_settle(&mut h);
        assert_level_fits(&h, &format!("{card:?} reading"));
        click(&mut h, "Next: Measure");
        wait(&mut h, "Measure", |s| {
            s.screen() == Screen::Measure && !s.is_level_running()
        });
        assert!(h.state().level_setting().is_some(), "{card:?}: level noted");
        let page = h.state().page_content_rect().expect("page drawn");
        assert!(page.right() <= W + 0.5, "{card:?}: Measure {page:?}");
        let spot = button(&h, "Measure spot 1");
        assert!(spot.right() <= W + 0.5 && spot.bottom() <= H, "{spot:?}");
    }
}

/// The same flow at common desktop window sizes, on the tallest Level page: the test
/// sound's button is in sight without scrolling.
#[test]
fn level_starts_without_scrolling_on_a_desktop_window() {
    for size in [Vec2::new(1280.0, 800.0), Vec2::new(1280.0, 720.0)] {
        let mut h = app(size, false);
        to_level(&mut h, Some(("Stereo", "Add subwoofer")));
        click(&mut h, "Start test sound");
        assert!(h.state().is_level_running(), "{size:?}: started");
    }
}

/// One offscreen wgpu render (never a window) of Level at 420x860 with a reading in,
/// into `$FLATFIELD_SHOTS`.
#[test]
#[ignore = "writes a screenshot to $FLATFIELD_SHOTS"]
fn level_screenshot() {
    let out = PathBuf::from(std::env::var("FLATFIELD_SHOTS").expect("FLATFIELD_SHOTS"));
    std::fs::create_dir_all(&out).unwrap();
    let mut h = app(Vec2::new(W, H), true);
    to_level(&mut h, None);
    start_and_settle(&mut h);
    let file = out.join("level-420x860.png");
    h.render().expect("render").save(&file).unwrap();
    println!("saved {}", file.display());
}
