//! Steady-state frame cost per page, and per-action latency: a rail click or
//! Next/Back shows the new screen on the very next frame. The frame includes
//! UI, layout and tessellation plus kittest's accesskit overhead, so it is an
//! upper bound on `update()`. Run in release:
//! `cargo test --release -p flatfield-app --test frame_cost -- --nocapture`.

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::{FlatfieldApp, Screen};
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, PlayRecordRequest, RecordRequest, Result,
};
use flatfield_dsp::sim::SimSystem;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

/// Counts `devices()` calls so the test can prove update() never enumerates.
struct CountingBackend {
    inner: FakeBackend,
    enumerations: Arc<AtomicUsize>,
}

impl Backend for CountingBackend {
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        self.enumerations.fetch_add(1, Ordering::SeqCst);
        self.inner.devices()
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        self.inner.play_record(o, i, req)
    }
    fn record(&self, i: &str, req: RecordRequest) -> Result<Capture> {
        self.inner.record(i, req)
    }
}

fn harness() -> (Harness<'static, FlatfieldApp>, Arc<AtomicUsize>) {
    let enumerations = Arc::new(AtomicUsize::new(0));
    let backend = Arc::new(CountingBackend {
        inner: FakeBackend::with_closure(|played| SimSystem::laptop(48_000.0).run(played, 48_000)),
        enumerations: Arc::clone(&enumerations),
    });
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, backend, true);
            a.set_countdown_s(0.0);
            a
        });
    // Let the startup enumeration finish.
    for _ in 0..200 {
        h.step();
        if !h.state().devices_loading() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    (h, enumerations)
}

fn click_button(h: &mut Harness<'_, FlatfieldApp>, label: &str) {
    h.get_all_by_label(label)
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("{label}"))
        .click();
}

#[test]
fn frame_cost_per_page_and_no_enumeration_in_update() {
    let (mut harness, enumerations) = harness();
    // Two measured spots so Measure and Review draw real content.
    harness.state_mut().set_screen(Screen::Measure);
    harness.step();
    for _ in 0..2 {
        let label = format!("Measure spot {}", harness.state().current_spot() + 1);
        click_button(&mut harness, &label);
        harness.step();
        while harness.state().is_measuring() {
            harness.step();
        }
        harness.step();
        click_button(&mut harness, "Next spot");
        harness.step();
    }
    assert_eq!(harness.state().measured_spots(), 2);
    let before = enumerations.load(Ordering::SeqCst);
    let mut worst = 0.0f64;
    for (name, screen) in SCREENS {
        harness.state_mut().set_screen(*screen);
        harness.run_steps(10);
        let mut t = Vec::new();
        for _ in 0..100 {
            let t0 = Instant::now();
            harness.step();
            t.push(t0.elapsed().as_secs_f64() * 1e3);
        }
        t.sort_by(f64::total_cmp);
        println!(
            "FRAME_COST {name}: median={:.3} ms p95={:.3} ms",
            t[50], t[95]
        );
        worst = worst.max(t[50]);
    }
    assert_eq!(
        enumerations.load(Ordering::SeqCst),
        before,
        "devices() must not be called while drawing frames or switching pages"
    );
    // The 4 ms budget is for release builds on the owner's machine; a debug
    // build only has to be sane.
    let budget = if cfg!(debug_assertions) { 60.0 } else { 4.0 };
    assert!(worst < budget, "median frame {worst:.3} ms >= {budget} ms");
}

const SCREENS: &[(&str, Screen)] = &[
    ("home", Screen::Home),
    ("scenario", Screen::Scenario),
    ("connect", Screen::Connect),
    ("level", Screen::Level),
    ("measure", Screen::Measure),
    ("review", Screen::Review),
];

/// A rail click, Next and Back each show the new screen after exactly one
/// frame (the frame that handles the click).
#[test]
fn rail_next_and_back_show_the_new_screen_on_the_next_frame() {
    let (mut h, _) = harness();
    let mut worst = 0.0f64;
    let mut one = |h: &mut Harness<'_, FlatfieldApp>, label: &str, button: bool, title: &str| {
        h.get_all_by_label(label)
            .find(|n| !button || n.accesskit_node().role() == egui::Role::Button)
            .unwrap_or_else(|| panic!("{label}"))
            .click();
        let t0 = Instant::now();
        h.step();
        let ms = t0.elapsed().as_secs_f64() * 1e3;
        println!("ACTION_FRAME {label}: {ms:.3} ms");
        worst = worst.max(ms);
        assert!(
            h.query_by_label(title).is_some(),
            "{label}: {title} not shown after one frame"
        );
    };
    one(&mut h, "New measurement", true, "What are you tuning?");
    one(&mut h, "Next: Connect", true, "Speakers and microphone");
    one(&mut h, "Next: Level", true, "Set the volume");
    one(&mut h, "Back", true, "Speakers and microphone");
    one(
        &mut h,
        "Measure",
        false,
        "Spot 1 of 8 — Mic at your left ear",
    );
    one(
        &mut h,
        "Review",
        false,
        "Nothing measured yet. Measure a spot first.",
    );
    one(&mut h, "Back", true, "Spot 1 of 8 — Mic at your left ear");
    one(&mut h, "What you're tuning", false, "What are you tuning?");
    one(&mut h, "Home", false, "Measure your speakers");
    println!("ACTION_FRAME worst={worst:.3} ms");
    // Every screen is laid out once, unseen, at start-up, so even the first
    // visit is cheap (it was up to 12 ms cold).
    let budget = if cfg!(debug_assertions) { 60.0 } else { 8.0 };
    assert!(
        worst < budget,
        "first frame after a click {worst:.3} ms >= {budget} ms"
    );
}

fn median_frame_ms(h: &mut Harness<'_, FlatfieldApp>, frames: usize) -> f64 {
    let mut t = Vec::new();
    for _ in 0..frames {
        let t0 = Instant::now();
        h.step();
        t.push(t0.elapsed().as_secs_f64() * 1e3);
    }
    t.sort_by(f64::total_cmp);
    t[frames / 2]
}

/// Refine stays cheap to draw: ready, while a corrected sweep plays, and with the
/// result and both overlays shown. The optimizer and analysis run off the UI thread.
#[test]
fn refine_frame_cost() {
    let (mut h, _) = harness();
    h.state_mut().set_screen(Screen::Measure);
    h.step();
    for _ in 0..2 {
        let label = format!("Measure spot {}", h.state().current_spot() + 1);
        click_button(&mut h, &label);
        h.step();
        while h.state().is_measuring() {
            h.step();
        }
        h.step();
        click_button(&mut h, "Next spot");
        h.step();
    }
    h.state_mut().set_screen(Screen::Refine);
    let mut solving = Vec::new();
    while h.state().refine().spots_planned() == 0 || h.state().refine().is_busy() {
        let t0 = Instant::now();
        h.step();
        solving.push(t0.elapsed().as_secs_f64() * 1e3);
    }
    solving.sort_by(f64::total_cmp);
    let mut worst = solving[solving.len() / 2];
    println!("FRAME_COST refine solving: median={worst:.3} ms");
    let ready = median_frame_ms(&mut h, 100);
    println!("FRAME_COST refine ready: median={ready:.3} ms");
    worst = worst.max(ready);
    for spot in 1..=2 {
        click_button(&mut h, &format!("Measure spot {spot}"));
        h.step();
        let mut t = Vec::new();
        while h.state().is_measuring() {
            let t0 = Instant::now();
            h.step();
            t.push(t0.elapsed().as_secs_f64() * 1e3);
        }
        t.sort_by(f64::total_cmp);
        let m = t[t.len() / 2];
        println!("FRAME_COST refine playing spot {spot}: median={m:.3} ms");
        worst = worst.max(m);
        h.step();
        if spot == 1 {
            click_button(&mut h, "Next spot");
            h.step();
        }
    }
    while h.state().refine().last_pass().is_none() {
        h.step();
    }
    let result = median_frame_ms(&mut h, 100);
    println!("FRAME_COST refine result: median={result:.3} ms");
    worst = worst.max(result);
    let budget = if cfg!(debug_assertions) { 60.0 } else { 8.0 };
    assert!(worst < budget, "median frame {worst:.3} ms >= {budget} ms");
}
