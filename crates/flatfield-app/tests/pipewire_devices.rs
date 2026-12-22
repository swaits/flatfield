//! The Devices page under PipeWire with EasyEffects running: pickers show
//! only the hardware nodes in plain words, the EasyEffects line appears only
//! when the backend verified the bypass, and a route through EasyEffects
//! refuses to measure in plain words. Fake audio, this laptop's recorded
//! PipeWire graph.

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::FlatfieldApp;
use flatfield_audio::{
    AudioError, Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, PlayRecordRequest,
    RecordRequest, Result,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const GRAPH: &str = include_str!("../../flatfield-audio/tests/fixtures/pw-dump-easyeffects.json");
const CAL: &str = include_str!("fixtures/umik2_8199999.txt");
const NOTE: &str =
    "EasyEffects is on — Flatfield measures around it, so your effects don't change the result.";
const REFUSAL: &str = "Your sound goes through EasyEffects right now, so a measurement would be \
     wrong. Turn EasyEffects off, then press Try again.";

struct PwLaptop {
    level: FakeBackend,
    verified: bool,
    refuse_first: AtomicUsize,
}

impl PwLaptop {
    fn new(verified: bool, refuse_first: usize) -> Arc<Self> {
        let mut level = FakeBackend::delay_gain(240, 0.092);
        level.ambient = (0..48_000)
            .map(|i| 1e-4 * ((i * 7919 % 1000) as f64 / 500.0 - 1.0))
            .collect();
        Arc::new(Self {
            level,
            verified,
            refuse_first: AtomicUsize::new(refuse_first),
        })
    }
    fn gate(&self) -> Result<()> {
        if self.refuse_first.load(Ordering::SeqCst) > 0 {
            self.refuse_first.fetch_sub(1, Ordering::SeqCst);
            return Err(AudioError::NotDirect(REFUSAL.into()));
        }
        Ok(())
    }
}

impl Backend for PwLaptop {
    fn checks_mic_volume(&self, i: &str) -> bool {
        self.level.checks_mic_volume(i)
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        Ok(flatfield_audio::pipewire::parse_dump(GRAPH)?.devices())
    }
    fn effects_note(&self) -> Option<String> {
        self.verified.then(|| NOTE.to_string())
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        self.gate()?;
        self.level.play_record(o, i, req)
    }
    fn record(&self, i: &str, req: RecordRequest) -> Result<Capture> {
        self.gate()?;
        self.level.record(i, req)
    }
    fn play_loop(
        &self,
        o: &str,
        i: &str,
        req: LoopStreamRequest,
        on_chunk: &mut dyn FnMut(&[f64]),
    ) -> Result<()> {
        self.gate()?;
        self.level.play_loop(o, i, req, on_chunk)
    }
}

fn step_until(h: &mut Harness<'_, FlatfieldApp>, cond: impl Fn(&FlatfieldApp) -> bool) {
    for _ in 0..2_000_000 {
        h.step();
        if cond(h.state()) {
            return;
        }
        std::thread::yield_now();
    }
    panic!("condition never held");
}

fn click(h: &mut Harness<'_, FlatfieldApp>, label: &str, button: bool) {
    h.get_all_by_label(label)
        .find(|n| !button || n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no {label}"))
        .click();
    h.step();
    h.step();
}

fn app(backend: Arc<PwLaptop>) -> Harness<'static, FlatfieldApp> {
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| FlatfieldApp::new(cc, backend, true));
    step_until(&mut h, |s| !s.devices_loading());
    h.step();
    click(&mut h, "New measurement", true);
    click(&mut h, "Next: Connect", true);
    h
}

#[test]
fn pickers_show_hardware_only_in_plain_words() {
    let h = app(PwLaptop::new(true, 0));
    for bad in [
        "easyeffects",
        "EasyEffects Sink",
        "ee_",
        "CARD=",
        "hw:",
        "pipewire:",
    ] {
        assert!(h.query_by_label_contains(bad).is_none(), "label {bad}");
        assert!(h.query_by_value(bad).is_none(), "value {bad}");
    }
    assert!(h.query_by_value("Built-in speakers").is_some());
    assert!(h.query_by_value("UMIK-2 measurement microphone").is_some());
    assert!(h.query_by_label(NOTE).is_some(), "verified note shown");
}

#[test]
fn effects_note_hidden_until_verified() {
    let h = app(PwLaptop::new(false, 0));
    assert!(h.query_by_label_contains("EasyEffects").is_none());
}

/// A route through EasyEffects refuses in plain words, and "Try again"
/// runs the step again once it is fixed.
#[test]
fn route_through_easyeffects_refuses_plainly() {
    let mut h = app(PwLaptop::new(true, 1));
    h.state_mut().load_cal_bytes("8199999.txt", CAL.as_bytes());
    click(&mut h, "Next: Level", true);
    click(&mut h, "Start test sound", true);
    step_until(&mut h, |s| {
        !s.is_level_running() && s.error_message().is_some()
    });
    h.step();
    assert_eq!(h.state().error_message(), Some(REFUSAL));
    click(&mut h, "Try again", true);
    step_until(&mut h, |s| {
        s.level_view()
            .and_then(|v| v.assessment.as_ref())
            .is_some_and(|a| a.instruction.is_settled())
    });
    assert_eq!(h.state().error_message(), None);
}

/// The sound server is there but can't be read (e.g. `pw-dump` hangs):
/// the devices fail with the plain cannot-check refusal.
struct Unreadable {
    inner: Arc<PwLaptop>,
    fail_first: AtomicUsize,
}

impl Backend for Unreadable {
    fn checks_mic_volume(&self, i: &str) -> bool {
        self.inner.checks_mic_volume(i)
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        if self.fail_first.load(Ordering::SeqCst) > 0 {
            self.fail_first.fetch_sub(1, Ordering::SeqCst);
            return Err(AudioError::NotDirect(
                flatfield_audio::pipewire::CANNOT_VERIFY.into(),
            ));
        }
        self.inner.devices()
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        self.inner.play_record(o, i, req)
    }
    fn record(&self, i: &str, req: RecordRequest) -> Result<Capture> {
        self.inner.record(i, req)
    }
    fn play_loop(
        &self,
        o: &str,
        i: &str,
        req: LoopStreamRequest,
        on_chunk: &mut dyn FnMut(&[f64]),
    ) -> Result<()> {
        self.inner.play_loop(o, i, req, on_chunk)
    }
}

/// Item 1: a sound server that can't be checked lists no devices, shows the
/// plain refusal as it is (not wrapped in technical words) with Try again,
/// and the level step refuses to start; Try again lists them once it reads.
#[test]
fn unreadable_sound_server_lists_nothing_and_refuses() {
    let backend = Arc::new(Unreadable {
        inner: PwLaptop::new(true, 0),
        fail_first: AtomicUsize::new(1),
    });
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| FlatfieldApp::new(cc, backend, true));
    step_until(&mut h, |s| !s.devices_loading());
    h.step();
    assert_eq!(
        h.state().error_message(),
        Some(flatfield_audio::pipewire::CANNOT_VERIFY)
    );
    click(&mut h, "New measurement", true);
    click(&mut h, "Next: Connect", true);
    assert!(h.query_by_value("Built-in speakers").is_none());
    assert!(h.query_by_value("UMIK-2 measurement microphone").is_none());
    assert!(h.query_by_value("System default output").is_none());
    click(&mut h, "Try again", true);
    step_until(&mut h, |s| {
        !s.devices_loading() && s.error_message().is_none()
    });
    h.step();
    assert!(h.query_by_value("Built-in speakers").is_some());
}
