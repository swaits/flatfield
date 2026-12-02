//! Integration tests for Flatfield M1 UI via `egui_kittest`.

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::{FlatfieldApp, Screen, ThemeMode, synthetic_laptop_backend};
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, Instruction, LEVEL_DIGITAL_DBFS, LoopStreamRequest,
    PlayRecordRequest, RecordRequest, Result, StreamConfigDesc,
};
use flatfield_dsp::sim::SimSystem;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

struct GatedFakeBackend {
    inner: FakeBackend,
    started_tx: Mutex<Option<mpsc::Sender<()>>>,
    release_rx: Mutex<Option<mpsc::Receiver<()>>>,
    wait_for_stop: bool,
}

impl GatedFakeBackend {
    fn for_release() -> (Arc<Self>, mpsc::Receiver<()>, mpsc::Sender<()>) {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let inner = FakeBackend::with_closure(|played| {
            let mut sys = SimSystem::laptop(48_000.0);
            sys.drift_ppm = 25.0;
            sys.run(played, 48_000)
        });
        let backend = Arc::new(Self {
            inner,
            started_tx: Mutex::new(Some(started_tx)),
            release_rx: Mutex::new(Some(release_rx)),
            wait_for_stop: false,
        });
        (backend, started_rx, release_tx)
    }

    fn for_stop() -> (Arc<Self>, mpsc::Receiver<()>) {
        let (started_tx, started_rx) = mpsc::channel();
        let backend = Arc::new(Self {
            inner: FakeBackend::delay_gain(480, 0.5),
            started_tx: Mutex::new(Some(started_tx)),
            release_rx: Mutex::new(None),
            wait_for_stop: true,
        });
        (backend, started_rx)
    }
}

impl Backend for GatedFakeBackend {
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        self.inner.devices()
    }

    fn play_record(
        &self,
        output_name: &str,
        input_name: &str,
        req: PlayRecordRequest,
    ) -> Result<Capture> {
        if let Some(tx) = self.started_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        if self.wait_for_stop {
            while !req.stop.is_stopped() {
                std::thread::sleep(Duration::from_millis(1));
            }
            return Ok(Capture {
                samples: vec![0.0; req.pre_roll_samples + 1024],
                input_sample_rate: req.sample_rate,
                output_sample_rate: req.sample_rate,
                playback_start: req.pre_roll_samples,
                stopped: req.stop.is_stopped(),
            });
        }
        if let Some(rx) = self.release_rx.lock().unwrap().take() {
            // Returns when the test releases us (or drops the sender).
            let _ = rx.recv();
        }
        self.inner.play_record(output_name, input_name, req)
    }

    fn record(&self, input_name: &str, req: RecordRequest) -> Result<Capture> {
        self.inner.record(input_name, req)
    }

    fn play_loop(
        &self,
        _output_name: &str,
        _input_name: &str,
        req: LoopStreamRequest,
        _on_chunk: &mut dyn FnMut(&[f64]),
    ) -> Result<()> {
        if let Some(tx) = self.started_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        while !req.stop.is_stopped() {
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }
}

struct NoMicBackend;

impl Backend for NoMicBackend {
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        Ok(vec![DeviceInfo {
            name: "Built-in Output".into(),
            is_input: false,
            is_output: true,
            is_default_input: false,
            is_default_output: true,
            is_measurement_mic: false,
            default_input_config: None,
            default_output_config: Some(StreamConfigDesc {
                channels: 2,
                sample_rate: 48_000,
                sample_format: "F32".into(),
            }),
            supported_sample_rates: vec![48_000],
            max_channels: 2,
            card_desc: None,
        }])
    }

    fn play_record(&self, _: &str, _: &str, req: PlayRecordRequest) -> Result<Capture> {
        FakeBackend::delay_gain(0, 1.0).play_record("o", "i", req)
    }

    fn record(&self, _: &str, req: RecordRequest) -> Result<Capture> {
        FakeBackend::delay_gain(0, 1.0).record("i", req)
    }
}

#[derive(Debug)]
struct MemoryDroppedFile {
    path: PathBuf,
    bytes: Vec<u8>,
}

impl egui::DroppedFile for MemoryDroppedFile {
    fn path(&self) -> &std::path::Path {
        &self.path
    }

    fn bytes(&self) -> std::result::Result<Vec<u8>, String> {
        Ok(self.bytes.clone())
    }
}

fn drop_cal_file(harness: &mut Harness<'_, FlatfieldApp>, name: &str, bytes: &[u8]) {
    harness
        .input_mut()
        .dropped_files
        .push(Arc::new(MemoryDroppedFile {
            path: PathBuf::from(name),
            bytes: bytes.to_vec(),
        }));
}

fn click_measure(harness: &mut Harness<'_, FlatfieldApp>) {
    let btn = harness
        .get_all_by_label("Measure")
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .expect("Measure button");
    btn.click();
}

/// Frames a wait may take before it is declared stuck. Deliberately huge: it
/// only bounds a genuine hang, and is counted in frames, never wall-clock
/// time, so a loaded machine cannot make a correct run fail.
const FRAME_CAP: usize = 2_000_000;

/// Step frames until `cond` holds.
fn step_until(harness: &mut Harness<'_, FlatfieldApp>, cond: impl Fn(&FlatfieldApp) -> bool) {
    for _ in 0..FRAME_CAP {
        harness.step();
        if cond(harness.state()) {
            return;
        }
        std::thread::yield_now();
    }
    panic!("app state condition never became true within {FRAME_CAP} frames");
}

/// Click a rail item (the first node carrying that label; the rail is drawn
/// first).
fn click_rail(harness: &mut Harness<'_, FlatfieldApp>, label: &str) {
    harness
        .get_all_by_label(label)
        .next()
        .unwrap_or_else(|| panic!("rail item {label}"))
        .click();
    harness.step();
    harness.step();
}

/// Wait (stepping frames) for the first device enumeration to finish.
fn settle(harness: &mut Harness<'_, FlatfieldApp>) {
    step_until(harness, |s| !s.devices_loading());
    harness.step();
}

/// Step frames until the backend signals `rx`.
fn wait_signal(harness: &mut Harness<'_, FlatfieldApp>, rx: &mpsc::Receiver<()>) {
    for _ in 0..FRAME_CAP {
        harness.step();
        if rx.try_recv().is_ok() {
            return;
        }
        std::thread::yield_now();
    }
    panic!("backend never signalled within {FRAME_CAP} frames");
}

#[test]
fn measure_flow_shows_stop_while_playing_then_plot_and_summary() {
    let (backend, started_rx, release_tx) = GatedFakeBackend::for_release();
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| FlatfieldApp::new(cc, backend, true));
    settle(&mut harness);

    // UMIK auto-selected (shown on the Devices page); Stop sound hidden
    // before measurement.
    click_rail(&mut harness, "Devices");
    assert!(harness.query_by_label_contains("UMIK detected").is_some());
    click_rail(&mut harness, "Measure");
    assert!(harness.query_by_label("Stop sound").is_none());

    // Drop a calibration file onto the window.
    let cal_bytes = b"\"Sens Factor =-1.378dB, SERNO: 7103946\"\n20 0.0\n1000 0.5\n20000 -1.0\n";
    drop_cal_file(&mut harness, "umik1_cal.txt", cal_bytes);
    harness.step();
    click_rail(&mut harness, "Devices");
    assert!(harness.query_by_label_contains("S/N 7103946").is_some());
    click_rail(&mut harness, "Measure");

    // Start measurement.
    click_measure(&mut harness);
    wait_signal(&mut harness, &started_rx);
    harness.step();

    // Stop sound must be visible while playing.
    assert!(harness.state().is_measuring());
    assert!(harness.query_by_label("Stop sound").is_some());

    // Release backend and wait for plot + summary strip.
    release_tx.send(()).unwrap();
    step_until(&mut harness, |s| !s.is_measuring());
    harness.step();

    assert!(harness.query_by_label("Stop sound").is_none());
    let m = harness
        .state()
        .last_measurement()
        .expect("measurement completed");
    assert!(m.curve.calibrated);
    assert!((m.result.drift_ppm - 25.0).abs() < 2.0);

    assert!(harness.query_by_label("Frequency response").is_some());
    // Arrival against the same-speaker reference is ~0 (jitter, even
    // negative): not shown.
    assert!(harness.query_by_label("Arrival").is_none());
    assert!(harness.query_by_label("Delay vs reference").is_none());
    assert!(m.result.arrival_s.abs() < 1e-3, "{}", m.result.arrival_s);
    assert!(harness.query_by_label("Clock drift").is_some());
    assert!(harness.query_by_label("SNR").is_some());
    assert!(harness.query_by_label("Peak").is_some());
}

#[test]
fn stop_button_and_escape_halt_measurement() {
    let (backend, started_rx) = GatedFakeBackend::for_stop();
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| FlatfieldApp::new(cc, backend, true));
    settle(&mut harness);

    click_measure(&mut harness);
    harness.step();
    wait_signal(&mut harness, &started_rx);
    harness.step();
    harness.get_by_label("Stop sound").click();
    step_until(&mut harness, |s| !s.is_measuring());
    harness.step();
    assert_eq!(
        harness.state().error_message(),
        Some("Measurement stopped.")
    );
    assert!(harness.state().last_measurement().is_none());

    // Also verify Esc stops playback.
    let (backend2, started_rx2) = GatedFakeBackend::for_stop();
    let mut harness2 = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| FlatfieldApp::new(cc, backend2, true));
    settle(&mut harness2);
    click_measure(&mut harness2);
    harness2.step();
    wait_signal(&mut harness2, &started_rx2);
    harness2.step();
    harness2.key_press(egui::Key::Escape);
    step_until(&mut harness2, |s| !s.is_measuring());
    harness2.step();
    assert_eq!(
        harness2.state().error_message(),
        Some("Measurement stopped.")
    );
}

#[test]
fn error_states_render_in_plain_words() {
    // Missing mic state.
    let mut harness_no_mic = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(|cc| FlatfieldApp::new(cc, Arc::new(NoMicBackend), false));
    settle(&mut harness_no_mic);
    harness_no_mic.state_mut().set_screen(Screen::Devices);
    harness_no_mic.step();
    assert!(harness_no_mic.query_by_label("Not plugged in").is_some());
    harness_no_mic.state_mut().set_screen(Screen::Measure);
    harness_no_mic.step();

    // Sample rate mismatch state.
    let mismatch = Arc::new(FakeBackend::delay_gain(0, 1.0).with_rates(44_100, 48_000));
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| FlatfieldApp::new(cc, mismatch, true));
    settle(&mut harness);
    click_measure(&mut harness);
    step_until(&mut harness, |s| !s.is_measuring());
    harness.step();
    let err = harness.state().error_message().unwrap_or_default();
    assert!(err.contains("Sample rates differ"), "got {err}");
    assert!(
        harness
            .query_by_label_contains("Sample rates differ")
            .is_some()
    );
}

fn click_button(harness: &mut Harness<'_, FlatfieldApp>, label: &str) {
    harness
        .get_all_by_label(label)
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("{label} button"))
        .click();
}

/// Deterministic low-level white noise (room ambience for the fake mic).
fn ambience(rms: f64) -> Vec<f64> {
    let mut s = 0x2545_F491_4F6C_DD1Du64;
    (0..48_000)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            ((s >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0) * rms * 3f64.sqrt()
        })
        .collect()
}

/// Flat fake speaker: per-band level = 98 + 20·log10(gain) dB SPL.
fn level_backend(gain: f64) -> Arc<FakeBackend> {
    let mut be = FakeBackend::delay_gain(240, gain);
    be.ambient = ambience(1e-4);
    Arc::new(be)
}

#[test]
fn level_screen_shows_stop_while_playing_and_escape_stops() {
    let (backend, started_rx) = GatedFakeBackend::for_stop();
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| FlatfieldApp::new(cc, backend, true));
    settle(&mut harness);
    harness.state_mut().set_screen(Screen::Level);
    harness.step();
    assert!(harness.query_by_label("Set the volume").is_some());
    assert!(harness.query_by_label("Stop sound").is_none());

    click_button(&mut harness, "Start test sound");
    harness.step();
    wait_signal(&mut harness, &started_rx);
    harness.step();
    assert!(harness.state().is_level_running());
    assert!(harness.query_by_label("Stop sound").is_some());

    harness.key_press(egui::Key::Escape);
    step_until(&mut harness, |s| !s.is_level_running());
    harness.step();
    assert!(harness.query_by_label("Stop sound").is_none());
    assert!(harness.query_by_label("Test sound stopped.").is_some());
    assert_eq!(harness.state().screen(), Screen::Level);

    // The Stop button stops it too.
    let (backend2, started_rx2) = GatedFakeBackend::for_stop();
    let mut harness2 = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| FlatfieldApp::new(cc, backend2, true));
    settle(&mut harness2);
    harness2.state_mut().set_screen(Screen::Level);
    harness2.step();
    click_button(&mut harness2, "Start test sound");
    harness2.step();
    wait_signal(&mut harness2, &started_rx2);
    harness2.step();
    harness2.get_by_label("Stop sound").click();
    step_until(&mut harness2, |s| !s.is_level_running());
}

#[test]
fn level_good_then_continue_uses_same_digital_level_for_measure() {
    // Gain 0.04: ~70 dB per band, the nearfield target.
    let backend = level_backend(0.04);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| FlatfieldApp::new(cc, backend, true));
    settle(&mut harness);
    harness.state_mut().set_screen(Screen::Level);
    harness.step();
    click_button(&mut harness, "Start test sound");
    step_until(&mut harness, |s| {
        s.level_view()
            .and_then(|v| v.assessment.as_ref())
            .is_some_and(|a| a.instruction == Instruction::Good)
    });
    harness.step();
    assert!(harness.query_by_label("Good — leave it there").is_some());
    click_button(&mut harness, "Continue to Measure");
    step_until(&mut harness, |s| s.screen() == Screen::Measure);
    harness.step();
    let st = harness.state();
    assert!(!st.is_level_running());
    assert_eq!(st.level_dbfs(), LEVEL_DIGITAL_DBFS);
    let setting = st.level_setting().expect("level setting noted for Verify");
    let reading = setting.assessment.as_ref().unwrap().reading_spl.unwrap();
    assert!((reading - 70.0).abs() < 1.5, "{reading}");
}

/// Offscreen wgpu screenshots (dark 1280x800 Level mid-guidance, dark
/// 1280x800 measure results, dark 960x600 Level) and release frame time on
/// the live Level screen. Run with `--release -- --ignored --nocapture`.
#[test]
#[ignore = "writes screenshots to /tmp/claude-1000/flatfield-shots and benchmarks frame time"]
fn render_screenshots_and_bench_frame_time() {
    let out_dir = PathBuf::from("/tmp/claude-1000/flatfield-shots");
    std::fs::create_dir_all(&out_dir).unwrap();

    // Level screen, live: gain 0.032 is ~68 dB per band -> "turn it up a little".
    let backend = level_backend(0.032);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_render_cursor(false)
        .wgpu()
        .build_eframe(move |cc| FlatfieldApp::new(cc, backend, true));
    settle(&mut harness);
    harness.state_mut().set_theme_mode(ThemeMode::Dark);
    harness.state_mut().set_screen(Screen::Level);
    harness.step();
    click_button(&mut harness, "Start test sound");
    step_until(&mut harness, |s| {
        s.level_view().and_then(|v| v.assessment.as_ref()).is_some()
    });
    harness.run_steps(2);
    harness
        .render()
        .expect("render level 1280x800")
        .save(out_dir.join("level-dark-1280x800.png"))
        .unwrap();

    // Frame time on the live Level screen (UI + layout + tessellation, CPU).
    let mut times_ms = Vec::with_capacity(120);
    for _ in 0..120 {
        let t0 = std::time::Instant::now();
        harness.step();
        times_ms.push(t0.elapsed().as_secs_f64() * 1e3);
    }
    times_ms.sort_by(f64::total_cmp);
    let avg_ms = times_ms.iter().sum::<f64>() / times_ms.len() as f64;
    let p95_ms = times_ms[(times_ms.len() * 95) / 100];
    let max_ms = *times_ms.last().unwrap();
    println!(
        "LEVEL_FRAME_TIME_120_FRAMES: avg={avg_ms:.3} ms, p95={p95_ms:.3} ms, max={max_ms:.3} ms"
    );

    harness.set_size(Vec2::new(960.0, 600.0));
    harness.run_steps(3);
    harness
        .render()
        .expect("render level 960x600")
        .save(out_dir.join("level-dark-960x600.png"))
        .unwrap();
    harness.key_press(egui::Key::Escape);
    step_until(&mut harness, |s| !s.is_level_running());

    // Measure results, dark 1280x800.
    let cal_bytes =
        b"\"Sens Factor =-1.378dB, SERNO: 7103946\"\n20 0.0\n100 0.15\n1000 0.0\n20000 -1.2\n";
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_render_cursor(false)
        .wgpu()
        .build_eframe(|cc| FlatfieldApp::new(cc, synthetic_laptop_backend(), true));
    settle(&mut harness);
    harness.state_mut().set_theme_mode(ThemeMode::Dark);
    drop_cal_file(&mut harness, "umik1_7103946.txt", cal_bytes);
    harness.step();
    click_measure(&mut harness);
    step_until(&mut harness, |s| !s.is_measuring());
    harness.run_steps(3);
    harness
        .render()
        .expect("render measure 1280x800")
        .save(out_dir.join("measure-dark-1280x800.png"))
        .unwrap();
}

/// Offscreen screenshots of the Measure results, to check the plot's y
/// labels against the card title and the x labels (1280x800 and a compact
/// 1000x620 window).
#[test]
#[ignore = "writes screenshots to /tmp/claude-1000/flatfield-shots"]
fn render_plot_labels() {
    let out_dir = PathBuf::from("/tmp/claude-1000/flatfield-shots");
    std::fs::create_dir_all(&out_dir).unwrap();
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_render_cursor(false)
        .wgpu()
        .build_eframe(|cc| FlatfieldApp::new(cc, synthetic_laptop_backend(), true));
    settle(&mut harness);
    harness.state_mut().set_theme_mode(ThemeMode::Dark);
    click_measure(&mut harness);
    step_until(&mut harness, |s| !s.is_measuring());
    harness.run_steps(3);
    harness
        .render()
        .expect("render 1280x800")
        .save(out_dir.join("plot-1280x800.png"))
        .unwrap();
    harness.set_size(Vec2::new(1000.0, 620.0));
    harness.run_steps(3);
    harness
        .render()
        .expect("render 1000x620")
        .save(out_dir.join("plot-1000x620.png"))
        .unwrap();
}

#[test]
fn clicking_devices_in_the_rail_opens_the_devices_page() {
    let backend = level_backend(0.04);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| FlatfieldApp::new(cc, backend, true));
    settle(&mut harness);
    assert_eq!(harness.state().screen(), Screen::Measure);
    assert!(harness.query_by_label("Devices & calibration").is_none());
    click_rail(&mut harness, "Devices");
    assert_eq!(harness.state().screen(), Screen::Devices);
    assert!(harness.query_by_label("Devices & calibration").is_some());
    assert!(harness.query_by_label("Choose devices").is_some());
    // And back again through the rail.
    click_rail(&mut harness, "Measure");
    assert_eq!(harness.state().screen(), Screen::Measure);
    assert!(harness.query_by_label("Devices & calibration").is_none());
}

#[test]
fn rail_navigation_works_on_the_first_click_for_every_page() {
    let backend = level_backend(0.04);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| FlatfieldApp::new(cc, backend, true));
    settle(&mut harness);
    for (label, screen) in [
        ("Level", Screen::Level),
        ("Devices", Screen::Devices),
        ("Measure", Screen::Measure),
    ] {
        click_rail(&mut harness, label);
        assert_eq!(harness.state().screen(), screen, "after clicking {label}");
    }
}
