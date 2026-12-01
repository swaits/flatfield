//! Steady-state frame cost per page. The frame includes UI, layout and
//! tessellation plus kittest's accesskit overhead, so it is an upper bound
//! on `update()`. Run in release:
//! `cargo test --release -p flatfield-app --test frame_cost -- --nocapture`.

use egui::Vec2;
use egui_kittest::Harness;
use flatfield_app::{FlatfieldApp, Screen};
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, PlayRecordRequest, RecordRequest, Result,
};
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

#[test]
fn frame_cost_per_page_and_no_enumeration_in_update() {
    let enumerations = Arc::new(AtomicUsize::new(0));
    let backend = Arc::new(CountingBackend {
        inner: FakeBackend::delay_gain(240, 0.04),
        enumerations: Arc::clone(&enumerations),
    });
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| FlatfieldApp::new(cc, backend, true));
    // Let the startup enumeration finish, then count from here.
    for _ in 0..200 {
        harness.step();
        if !harness.state().devices_loading() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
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
    ("measure", Screen::Measure),
    ("level", Screen::Level),
    ("devices", Screen::Devices),
];
