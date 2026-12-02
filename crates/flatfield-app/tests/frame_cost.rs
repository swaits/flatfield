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
    ("scenario", Screen::Scenario),
    ("connect", Screen::Connect),
    ("level", Screen::Level),
    ("measure", Screen::Measure),
    ("review", Screen::Review),
    ("export", Screen::Export),
];

/// Review stays responsive while solving: frames keep pumping and the p95 frame
/// stays under 8 ms in release with a solve running (worst frame is printed).
#[test]
fn review_stays_responsive_while_solving() {
    let (mut harness, _) = harness();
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

    // Let initial solve complete so Review has existing curves to display while updating.
    harness.state_mut().set_screen(Screen::Review);
    for _ in 0..5000 {
        harness.step();
        if !harness.state().is_solving() && harness.state().solved_review().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(harness.state().solved_review().is_some());

    // Add a 250 ms worker delay and change a knob to trigger a background solve.
    harness
        .state_mut()
        .review_state_mut()
        .set_solve_delay_ms(250);
    let mut dec = harness.state().decisions().clone();
    dec.max_boost_db = 3.0;
    harness.state_mut().set_decisions(dec);
    harness.step();
    assert!(harness.state().is_solving(), "solve must be running");
    assert!(
        harness.query_by_label("Updating…").is_some(),
        "Updating… note must be visible while solving"
    );

    let mut frame_ms: Vec<f64> = Vec::new();
    while harness.state().is_solving() {
        let t0 = Instant::now();
        harness.step();
        frame_ms.push(t0.elapsed().as_secs_f64() * 1e3);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    frame_ms.sort_by(f64::total_cmp);
    let frames_while_solving = frame_ms.len();
    let median_ms = frame_ms[frames_while_solving / 2];
    let p95_ms = frame_ms[(frames_while_solving * 95 / 100).min(frames_while_solving - 1)];
    let worst_ms = *frame_ms.last().unwrap_or(&0.0);
    println!(
        "SOLVING_FRAME_COST frames={frames_while_solving} median={median_ms:.3} ms p95={p95_ms:.3} ms worst={worst_ms:.3} ms"
    );
    // A solve running on the UI thread would show up as ~1 frame in flight and a
    // multi-second p95. The single worst wall-clock frame is not asserted: on a
    // machine oversubscribed by other builds it measures scheduler starvation
    // (observed: 592 ms worst at load ~25 on 8 cores, with >2000 frames pumped),
    // not app work. Many frames + a small p95 is the non-blocking proof.
    assert!(
        frames_while_solving >= 20,
        "UI must keep pumping frames while a solve is in flight, got {frames_while_solving}"
    );
    let budget = if cfg!(debug_assertions) { 60.0 } else { 8.0 };
    assert!(
        p95_ms < budget,
        "p95 frame while solving {p95_ms:.3} ms >= {budget} ms (worst {worst_ms:.3} ms)"
    );
}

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
    one(
        &mut h,
        "Export",
        false,
        "Measure at least one spot and review your correction before exporting.",
    );
    one(
        &mut h,
        "Back",
        true,
        "Nothing measured yet. Measure a spot first.",
    );
    one(&mut h, "Back", true, "Spot 1 of 8 — Mic at your left ear");
    one(&mut h, "What you're tuning", false, "What are you tuning?");
    println!("ACTION_FRAME worst={worst:.3} ms");
    // Every screen is laid out once, unseen, at start-up, so even the first
    // visit is cheap (it was up to 12 ms cold).
    let budget = if cfg!(debug_assertions) { 60.0 } else { 8.0 };
    assert!(
        worst < budget,
        "first frame after a click {worst:.3} ms >= {budget} ms"
    );
}
