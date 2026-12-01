//! Clicks every rail item and every primary button and checks what each one
//! does (project rule), on a fake backend that reports this laptop's real
//! device names. Also: device names read in plain words, and every error
//! offers a way on.

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::{FlatfieldApp, Screen};
use flatfield_audio::{
    AudioError, Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, PlayRecordRequest,
    RecordRequest, Result, StreamConfigDesc,
};
use flatfield_dsp::sim::SimSystem;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const CAL: &str = include_str!("fixtures/umik2_8107550.txt");

/// This laptop's devices (after collapsing aliases), with fake audio behind
/// them. The first `fail_first` mic opens fail as "not found".
struct Laptop {
    level: FakeBackend,
    measure: FakeBackend,
    fail_first: AtomicUsize,
}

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

impl Laptop {
    fn new(fail_first: usize) -> Arc<Self> {
        let mut level = FakeBackend::delay_gain(240, 0.092); // ~70 dB per band with the UMIK-2 cal
        level.ambient = (0..48_000)
            .map(|i| 1e-4 * ((i * 7919 % 1000) as f64 / 500.0 - 1.0))
            .collect();
        Arc::new(Self {
            level,
            measure: FakeBackend::with_closure(|played| {
                let sys = SimSystem::laptop(48_000.0);
                sys.run(played, 48_000)
            }),
            fail_first: AtomicUsize::new(fail_first),
        })
    }

    fn gate(&self, input: &str) -> Result<()> {
        if self.fail_first.load(Ordering::SeqCst) > 0 {
            self.fail_first.fetch_sub(1, Ordering::SeqCst);
            return Err(AudioError::DeviceNotFound(input.to_string()));
        }
        Ok(())
    }
}

impl Backend for Laptop {
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        let mut d = vec![
            dev("default", "", true, true),
            dev("front:CARD=PCH,DEV=0", "HDA Intel PCH", true, true),
            dev("hdmi:CARD=PCH,DEV=0", "HDA Intel PCH", false, true),
            dev(
                "front:CARD=HyUXGAB201Camer,DEV=0",
                "Hy-UXGA(B201)-Camera",
                true,
                false,
            ),
            dev("front:CARD=UMIK2,DEV=0", "UMIK-2", true, false),
        ];
        d[0].card_desc = None;
        d[0].is_default_output = true;
        Ok(d)
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        self.gate(i)?;
        self.measure.play_record(o, i, req)
    }
    fn record(&self, i: &str, req: RecordRequest) -> Result<Capture> {
        self.gate(i)?;
        self.level.record(i, req)
    }
    fn play_loop(
        &self,
        o: &str,
        i: &str,
        req: LoopStreamRequest,
        on_chunk: &mut dyn FnMut(&[f64]),
    ) -> Result<()> {
        self.level.play_loop(o, i, req, on_chunk)
    }
}

const FRAME_CAP: usize = 2_000_000;

fn step_until(h: &mut Harness<'_, FlatfieldApp>, cond: impl Fn(&FlatfieldApp) -> bool) {
    for _ in 0..FRAME_CAP {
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

fn app(backend: Arc<Laptop>) -> Harness<'static, FlatfieldApp> {
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| FlatfieldApp::new(cc, backend, true));
    step_until(&mut h, |s| !s.devices_loading());
    h.step();
    h
}

#[test]
fn devices_page_reads_in_plain_words() {
    let mut h = app(Laptop::new(0));
    click(&mut h, "Devices", false);
    assert!(
        h.query_by_label_contains("CARD=").is_none(),
        "raw ALSA id shown"
    );
    assert!(
        h.query_by_label_contains("hw:").is_none(),
        "raw ALSA id shown"
    );
    assert!(h.query_by_value("Built-in speakers").is_some());
    assert!(h.query_by_value("UMIK-2 measurement microphone").is_some());
    assert!(
        h.query_by_label("Found your UMIK-2 — load its calibration file below.")
            .is_some()
    );
}

#[test]
fn every_rail_item_and_primary_button_does_its_job() {
    let mut h = app(Laptop::new(0));
    assert_eq!(h.state().screen(), Screen::Measure);

    // Rail.
    for (label, screen) in [
        ("Devices", Screen::Devices),
        ("Level", Screen::Level),
        ("Measure", Screen::Measure),
        ("Devices", Screen::Devices),
    ] {
        click(&mut h, label, false);
        assert_eq!(h.state().screen(), screen, "rail {label}");
    }

    // Devices: Refresh re-lists, and a cal file loads; Clear removes it.
    click(&mut h, "Refresh", true);
    step_until(&mut h, |s| !s.devices_loading());
    h.step();
    assert!(h.query_by_value("UMIK-2 measurement microphone").is_some());
    h.state_mut().load_cal_bytes("8107550.txt", CAL.as_bytes());
    h.step();
    assert!(h.query_by_label_contains("8107550.txt").is_some());
    click(&mut h, "Clear", true);
    assert!(h.query_by_label_contains("8107550.txt").is_none());
    h.state_mut().load_cal_bytes("8107550.txt", CAL.as_bytes());
    h.step();
    assert!(
        h.query_by_label("Found your UMIK-2 — calibration loaded. Next: Level.")
            .is_some()
    );

    // Measure: "Set level…" goes to Level.
    click(&mut h, "Measure", false);
    click(&mut h, "Set level…", true);
    assert_eq!(h.state().screen(), Screen::Level);

    // Level: Start test sound -> a reading with the noise number and limit.
    click(&mut h, "Start test sound", true);
    step_until(&mut h, |s| {
        s.level_view()
            .and_then(|v| v.assessment.as_ref())
            .is_some_and(|a| a.instruction.is_settled())
    });
    h.step();
    assert!(h.query_by_label_contains("— fine (limit 46 dB)").is_some());
    // Continue to Measure.
    click(&mut h, "Continue to Measure", true);
    step_until(&mut h, |s| {
        s.screen() == Screen::Measure && !s.is_level_running()
    });

    // Measure: runs and produces a result.
    click(&mut h, "Measure", true);
    step_until(&mut h, |s| !s.is_measuring());
    assert!(h.state().last_measurement().is_some());
    assert_eq!(h.state().error_message(), None);
}

/// A busy or missing mic says what happened and what to do, and "Try
/// again" runs the step again.
#[test]
fn device_error_says_what_to_do_and_try_again_works() {
    let mut h = app(Laptop::new(1));
    h.state_mut().load_cal_bytes("8107550.txt", CAL.as_bytes());
    click(&mut h, "Level", false);
    click(&mut h, "Start test sound", true);
    step_until(&mut h, |s| {
        !s.is_level_running() && s.error_message().is_some()
    });
    h.step();
    let msg = h.state().error_message().unwrap().to_string();
    assert!(
        msg.contains("UMIK-2 measurement microphone isn't answering"),
        "{msg}"
    );
    assert!(msg.contains("press Try again"), "{msg}");
    assert!(!msg.contains("CARD="), "{msg}");
    click(&mut h, "Try again", true);
    step_until(&mut h, |s| {
        s.level_view()
            .and_then(|v| v.assessment.as_ref())
            .is_some_and(|a| a.instruction.is_settled())
    });
    assert_eq!(h.state().error_message(), None);
}
