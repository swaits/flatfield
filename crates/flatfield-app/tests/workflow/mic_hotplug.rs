//! Mic hotplug: after the devices-changed signal, a newly plugged-in UMIK
//! shows up and is selected with no click; a refresh that changes nothing
//! keeps the current selections; an unplugged mic falls back.

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::FlatfieldApp;
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, PlayRecordRequest, RecordRequest,
    Result, StreamConfigDesc,
};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

fn dev(name: &str, desc: &str, input: bool, output: bool) -> DeviceInfo {
    DeviceInfo {
        name: name.into(),
        is_input: input,
        is_output: output,
        is_default_input: false,
        is_default_output: false,
        is_measurement_mic: input && name.contains("UMIK"),
        default_input_config: input.then(|| StreamConfigDesc {
            channels: 2,
            sample_rate: 48_000,
            sample_format: "I32".into(),
        }),
        default_output_config: None,
        supported_sample_rates: vec![48_000],
        max_channels: 2,
        card_desc: Some(desc.into()),
    }
}

fn laptop_only() -> Vec<DeviceInfo> {
    vec![dev("front:CARD=PCH,DEV=0", "HDA Intel PCH", true, true)]
}

fn umik() -> DeviceInfo {
    dev("front:CARD=UMIK2,DEV=0", "UMIK-2", true, false)
}

/// A backend whose device list the test changes underneath the app.
struct Hotplug {
    inner: FakeBackend,
    devices: Mutex<Vec<DeviceInfo>>,
    enumerations: AtomicUsize,
}

impl Hotplug {
    fn new(devices: Vec<DeviceInfo>) -> Arc<Self> {
        Arc::new(Self {
            inner: FakeBackend::delay_gain(0, 1.0),
            devices: Mutex::new(devices),
            enumerations: AtomicUsize::new(0),
        })
    }
    fn plug_umik(&self) {
        self.devices.lock().unwrap().push(umik());
    }
    fn unplug_umik(&self) {
        self.devices
            .lock()
            .unwrap()
            .retain(|d| !d.is_measurement_mic);
    }
    fn enumerations(&self) -> usize {
        self.enumerations.load(Ordering::SeqCst)
    }
}

impl Backend for Hotplug {
    fn checks_mic_volume(&self, i: &str) -> bool {
        self.inner.checks_mic_volume(i)
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        self.enumerations.fetch_add(1, Ordering::SeqCst);
        Ok(self.devices.lock().unwrap().clone())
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

fn step_until(h: &mut Harness<'_, FlatfieldApp>, cond: impl Fn(&FlatfieldApp) -> bool) {
    for _ in 0..2_000_000 {
        h.step();
        if cond(h.state()) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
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

fn app(backend: Arc<Hotplug>) -> Harness<'static, FlatfieldApp> {
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| FlatfieldApp::new(cc, backend, true));
    step_until(&mut h, |s| !s.devices_loading());
    h.step();
    click(&mut h, "New measurement", true);
    click(&mut h, "Next: Connect", true);
    h
}

/// Run frames until the refresh the signal started has been applied.
fn step_past_refresh(h: &mut Harness<'_, FlatfieldApp>) {
    // The signal starts a background enumeration; let it start, then finish.
    h.step();
    step_until(h, |s| !s.devices_loading());
    h.step();
}

#[test]
fn plugged_in_umik_shows_and_selects_itself_with_no_click() {
    let backend = Hotplug::new(laptop_only());
    let mut h = app(Arc::clone(&backend));

    assert!(h.query_by_value("Built-in speakers").is_some());
    assert!(h.query_by_value("Built-in microphone").is_some());
    assert!(h.query_by_value("UMIK-2 measurement microphone").is_none());

    let before = backend.enumerations();
    backend.plug_umik();
    h.state_mut().notify_devices_changed();
    step_past_refresh(&mut h);

    assert!(
        backend.enumerations() > before,
        "the signal re-enumerated devices"
    );
    assert!(
        h.query_by_value("UMIK-2 measurement microphone").is_some(),
        "the new UMIK is listed and selected with no click"
    );
    assert!(h.query_by_label("UMIK detected").is_some());
    assert!(
        h.query_by_value("Built-in speakers").is_some(),
        "output selection untouched by an input change"
    );
}

#[test]
fn refresh_with_umik_selected_keeps_it_selected() {
    let mut devices = laptop_only();
    devices.push(umik());
    let backend = Hotplug::new(devices);
    let mut h = app(Arc::clone(&backend));

    assert!(h.query_by_value("UMIK-2 measurement microphone").is_some());

    let before = backend.enumerations();
    h.state_mut().notify_devices_changed();
    step_past_refresh(&mut h);

    assert!(backend.enumerations() > before, "the signal re-enumerated");
    assert!(
        h.query_by_value("UMIK-2 measurement microphone").is_some(),
        "still selected, no flapping"
    );
    assert!(
        h.query_by_value("Built-in speakers").is_some(),
        "output selection untouched"
    );
}

#[test]
fn unplugged_umik_leaves_empty_choice_and_reconnect_restores_it() {
    let mut devices = laptop_only();
    devices.push(umik());
    let backend = Hotplug::new(devices);
    let mut h = app(Arc::clone(&backend));
    assert!(h.query_by_value("UMIK-2 measurement microphone").is_some());

    backend.unplug_umik();
    h.state_mut().notify_devices_changed();
    step_past_refresh(&mut h);

    assert!(h.query_by_value("UMIK-2 measurement microphone").is_none());
    assert!(
        h.query_by_value("Built-in microphone").is_none(),
        "an unplugged mic must leave an empty choice, never swap to another mic"
    );
    assert!(
        h.state().error_message().is_some(),
        "shows a plain disconnect message asking to reconnect or pick again"
    );
    assert!(h.query_by_value("Built-in speakers").is_some());

    // Reconnecting the same physical UMIK restores it and clears the disconnect notice.
    backend.plug_umik();
    h.state_mut().notify_devices_changed();
    step_past_refresh(&mut h);
    assert!(h.query_by_value("UMIK-2 measurement microphone").is_some());
    assert_eq!(h.state().error_message(), None);
}
