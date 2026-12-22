//! Integration tests for the Measure and Level screens via `egui_kittest`.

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
use std::time::{Duration, Instant};

struct GatedFakeBackend {
    inner: FakeBackend,
    started_tx: Mutex<Option<mpsc::Sender<()>>>,
    release_rx: Mutex<Option<mpsc::Receiver<()>>>,
    wait_for_stop: bool,
}

impl GatedFakeBackend {
    fn for_stop() -> (Arc<Self>, mpsc::Receiver<()>) {
        let (started_tx, started_rx) = mpsc::channel();
        // A live mic hears faint room hiss: digital silence would end Level unplayed.
        let mut inner = FakeBackend::delay_gain(480, 0.5);
        inner.ambient = (0..48_000)
            .map(|i| 1e-4 * ((i * 7919 % 1000) as f64 / 500.0 - 1.0))
            .collect();
        let backend = Arc::new(Self {
            inner,
            started_tx: Mutex::new(Some(started_tx)),
            release_rx: Mutex::new(None),
            wait_for_stop: true,
        });
        (backend, started_rx)
    }
}

impl Backend for GatedFakeBackend {
    fn checks_mic_volume(&self, i: &str) -> bool {
        self.inner.checks_mic_volume(i)
    }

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

/// The pause between frames while waiting for background work that stays done once
/// reached. Frames drawn back to back take as much CPU as the solver being waited
/// for; the wait is still counted in frames, never wall-clock time, so a loaded
/// machine cannot make a correct run fail.
const WAIT_PAUSE: std::time::Duration = std::time::Duration::from_millis(40);

/// Like [`step_until`] but with no pause between frames, for waits whose wall-clock
/// time is what the test measures (a stop must land within 100 ms; a 40 ms pause per
/// frame would be counted in it).
fn step_until_now(harness: &mut Harness<'_, FlatfieldApp>, cond: impl Fn(&FlatfieldApp) -> bool) {
    for _ in 0..FRAME_CAP {
        harness.step();
        if cond(harness.state()) {
            return;
        }
        std::thread::yield_now();
    }
    panic!("app state condition never became true within {FRAME_CAP} frames");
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
        std::thread::sleep(WAIT_PAUSE);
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
        std::thread::sleep(WAIT_PAUSE);
    }
    panic!("backend never signalled within {FRAME_CAP} frames");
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

fn go_to_connect(h: &mut Harness<'_, FlatfieldApp>) {
    click_button(h, "New measurement");
    h.step();
    click_button(h, "Next: Connect");
    h.step();
    assert_eq!(h.state().screen(), Screen::Connect);
}

fn go_to_level(h: &mut Harness<'_, FlatfieldApp>) {
    go_to_connect(h);
    click_button(h, "Next: Level");
    h.step();
    assert_eq!(h.state().screen(), Screen::Level);
}

fn go_to_measure(h: &mut Harness<'_, FlatfieldApp>) {
    go_to_level(h);
    h.state_mut()
        .assume_level_reading(flatfield_app::safe_level::LevelReading {
            bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
            calibrated: false,
        });
    h.step();
    click_button(h, "Next: Measure");
    h.step();
    assert_eq!(h.state().screen(), Screen::Measure);
}

#[test]
fn level_screen_shows_stop_while_playing_and_escape_stops() {
    let (backend, started_rx) = GatedFakeBackend::for_stop();
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| FlatfieldApp::new(cc, backend, true));
    settle(&mut harness);
    go_to_level(&mut harness);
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
    go_to_level(&mut harness2);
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
    go_to_level(&mut harness);
    click_button(&mut harness, "Start test sound");
    step_until(&mut harness, |s| {
        s.level_view()
            .and_then(|v| v.assessment.as_ref())
            .is_some_and(|a| a.instruction == Instruction::Good)
    });
    harness.step();
    assert!(harness.query_by_label("Good — leave it there").is_some());
    click_button(&mut harness, "Next: Measure");
    step_until(&mut harness, |s| s.screen() == Screen::Measure);
    harness.step();
    let st = harness.state();
    assert!(!st.is_level_running());
    assert_eq!(st.level_dbfs(), LEVEL_DIGITAL_DBFS);
    let setting = st.level_setting().expect("level setting noted for Verify");
    let reading = setting.assessment.as_ref().unwrap().reading_spl.unwrap();
    assert!((reading - 70.0).abs() < 1.5, "{reading}");
}

/// Flat fake speaker whose live progress arrives paced like real audio (a
/// block every 2 ms instead of all at once), or, with `hold`, a sweep that
/// keeps playing until Stop.
struct Paced {
    inner: FakeBackend,
    hold: bool,
    frame: Option<mpsc::SyncSender<()>>,
}

impl Paced {
    fn new(hold: bool, frame: Option<mpsc::SyncSender<()>>) -> Arc<Self> {
        Arc::new(Self {
            inner: FakeBackend::with_closure(|played| {
                let mut sys = SimSystem::flat(48_000.0);
                // About the 70 dB the assumed Level reading says (0.5 read 92 dB at
                // the ear: the sweep guard rightly stops that).
                sys.gain = 0.05;
                sys.latency_s = 0.004;
                sys.snr_db = Some(50.0);
                sys.run(played, 48_000)
            }),
            hold,
            frame,
        })
    }
}

impl Backend for Paced {
    fn checks_mic_volume(&self, i: &str) -> bool {
        self.inner.checks_mic_volume(i)
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        self.inner.devices()
    }

    fn play_record(&self, o: &str, i: &str, mut req: PlayRecordRequest) -> Result<Capture> {
        let progress = req.progress.take();
        let len = req.stimulus.len() + req.tail_samples;
        if self.hold {
            let mut pos = 0;
            while !req.stop.is_stopped() {
                pos = (pos + 2_400) % len.max(1);
                if let Some(p) = &progress {
                    (p.0)(pos, 0.2);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            return Ok(Capture {
                samples: vec![0.0; req.pre_roll_samples + 1024],
                input_sample_rate: req.sample_rate,
                output_sample_rate: req.sample_rate,
                playback_start: req.pre_roll_samples,
                stopped: true,
            });
        }
        let cap = self.inner.play_record(o, i, req)?;
        if let Some(p) = &progress {
            let mut pos = 0;
            while pos < len {
                pos = (pos + 2_400).min(len);
                (p.0)(pos, 0.25);
                // The status test plays 50 ms of audio per 2 ms. Give the harness
                // a frame every eight reports so a busy host cannot skip a sweep.
                if pos.is_multiple_of(8 * 2_400)
                    && let Some(frame) = &self.frame
                {
                    let _ = frame.send(());
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        Ok(cap)
    }

    fn record(&self, i: &str, req: RecordRequest) -> Result<Capture> {
        self.inner.record(i, req)
    }
}

fn paced_app(hold: bool, countdown_s: f64) -> Harness<'static, FlatfieldApp> {
    paced_harness(Paced::new(hold, None), countdown_s)
}

fn paced_harness(backend: Arc<Paced>, countdown_s: f64) -> Harness<'static, FlatfieldApp> {
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, backend, true);
            a.set_countdown_s(countdown_s);
            a
        });
    settle(&mut h);
    go_to_measure(&mut h);
    h
}

/// The countdown, then the status line naming the real work (spot, round, speaker,
/// frequency; combining; solving) follow the loop, on screen, while a spot is
/// measured; the facts line says how close the spot is.
#[test]
fn measure_status_follows_engine_events() {
    let (frame, ready) = mpsc::sync_channel(0);
    let mut h = paced_harness(Paced::new(false, Some(frame)), 2.0);
    click_button(&mut h, "Measure spot 1");
    let mut lines: Vec<String> = Vec::new();
    let mut countdowns: Vec<f64> = Vec::new();
    let mut freqs: Vec<f64> = Vec::new();
    let mut shown_on_screen = 0;
    let mut saw_steady_line = false;
    for _ in 0..FRAME_CAP {
        harness_step(&mut h);
        let _ = ready.try_recv();
        let Some(s) = h.state().spot_status().cloned() else {
            continue;
        };
        if !h.state().is_measuring() {
            break;
        }
        let view = h.state().loop_view_of(0).unwrap_or_default();
        let line = match s.countdown_s {
            Some(left) => {
                countdowns.push(left);
                format!(
                    "Starting in {}… step away from the mic.",
                    left.ceil().max(1.0)
                )
            }
            None => {
                if let Some(f) = s.freq_hz {
                    freqs.push(f);
                }
                flatfield_app::measure_loop::status_line(&view, Some(&s), "Spot 1 of 3")
            }
        };
        if lines.last() != Some(&line) {
            // The state can move between the frame and this read; a line counts as
            // shown when it is on screen in this frame or the next.
            if h.query_by_label(&line).is_some() {
                shown_on_screen += 1;
            }
            lines.push(line);
        }
        let steady = view.steady_line();
        if !steady.is_empty() && h.query_by_label_contains(&steady).is_some() {
            saw_steady_line = true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    h.step();
    let distinct = |v: &[f64]| {
        let mut v = v.to_vec();
        v.dedup();
        v.len()
    };
    println!(
        "lines {} (shown {shown_on_screen}), countdown {}, freqs {}",
        lines.len(),
        distinct(&countdowns),
        distinct(&freqs),
    );
    for l in [
        "Starting in 2… step away from the mic.",
        "Starting in 1… step away from the mic.",
        "Spot 1 of 3 · round 1 · Left speaker · timing chirp",
        "Solving the correction: 2 speakers across 1 spot…",
    ] {
        assert!(lines.iter().any(|x| x == l), "{l} missing: {lines:?}");
    }
    for part in [
        "Spot 1 of 3 · round 1 · Left speaker · sweep ",
        "Spot 1 of 3 · round 1 · Right speaker · sweep ",
        "Spot 1 of 3 · round 1 · All speakers together · sweep ",
        "Spot 1 of 3 · round 2 · Left speaker · sweep ",
        "Spot 1 of 3 · round 2 · Right speaker · sweep ",
        "Spot 1 of 3 · round 2 · All speakers together · sweep ",
    ] {
        assert!(
            lines.iter().any(|x| x.starts_with(part)),
            "{part} missing: {lines:?}"
        );
    }
    // Lines change faster than frames while a sweep plays; most must be seen as drawn.
    assert!(
        shown_on_screen * 10 >= lines.len() * 9,
        "{shown_on_screen} of {} lines drawn",
        lines.len()
    );
    assert!(distinct(&countdowns) >= 5, "countdown ticks");
    assert!(countdowns.windows(2).all(|w| w[1] <= w[0]));
    assert!(distinct(&freqs) >= 20, "frequency moves");
    assert!(saw_steady_line, "bands-steady line shown");
    let m = h.state().spot_measurement(0).expect("spot kept");
    assert!(
        m.targets
            .iter()
            .all(|t| t.dots.iter().all(|d| *d == flatfield_app::Dot::Kept))
    );
    let view = h.state().loop_view_of(0).expect("loop view");
    assert!((2..=6).contains(&view.rounds), "{} rounds", view.rounds);
    assert!(h.query_by_label("Spot 1 measured").is_some());
    assert!(
        h.query_by_label_contains(&format!("{} rounds done", view.rounds))
            .is_some()
    );
}

fn harness_step(h: &mut Harness<'_, FlatfieldApp>) {
    h.step();
}

/// Stop ends the spot within 100 ms, during the countdown, mid-sweep and while the
/// correction is being solved; Esc does too.
#[test]
fn stop_halts_within_100_ms() {
    // During the countdown.
    let countdown_ms = fastest_of_three(|| {
        let mut h = paced_app(true, 5.0);
        click_button(&mut h, "Measure spot 1");
        h.step();
        assert!(h.state().is_measuring());
        assert!(h.query_by_label("Stop sound").is_some());
        h.get_by_label("Stop sound").click();
        let t0 = Instant::now();
        step_until_now(&mut h, |s| !s.is_measuring());
        t0.elapsed().as_secs_f64() * 1e3
    });

    // Mid-sweep.
    let sweep_ms = fastest_of_three(|| {
        let mut h = paced_app(true, 0.0);
        click_button(&mut h, "Measure spot 1");
        step_until(&mut h, |s| {
            s.spot_status().is_some_and(|st| st.freq_hz.is_some())
        });
        h.get_by_label("Stop sound").click();
        let t0 = Instant::now();
        step_until_now(&mut h, |s| !s.is_measuring());
        let ms = t0.elapsed().as_secs_f64() * 1e3;
        h.step();
        assert_eq!(h.state().error_message(), Some("Measurement stopped."));
        assert!(h.state().spot_measurement(0).is_none());
        assert!(h.query_by_label("Stop sound").is_none());
        ms
    });

    // Esc.
    let esc_ms = fastest_of_three(|| {
        let mut h = paced_app(true, 0.0);
        click_button(&mut h, "Measure spot 1");
        step_until(&mut h, |s| {
            s.spot_status().is_some_and(|st| st.freq_hz.is_some())
        });
        h.key_press(egui::Key::Escape);
        let t0 = Instant::now();
        step_until_now(&mut h, |s| !s.is_measuring());
        t0.elapsed().as_secs_f64() * 1e3
    });

    // While the correction is being solved (after round 1).
    let solve_ms = fastest_of_three(|| {
        let mut h = paced_app(false, 0.0);
        click_button(&mut h, "Measure spot 1");
        step_until(&mut h, |s| {
            s.loop_view_of(0).is_some_and(|v| {
                matches!(v.work, flatfield_app::measure_loop::Work::Solving { .. })
            })
        });
        h.get_by_label("Stop sound").click();
        let t0 = Instant::now();
        step_until_now(&mut h, |s| !s.is_measuring());
        let ms = t0.elapsed().as_secs_f64() * 1e3;
        h.step();
        assert_eq!(h.state().error_message(), Some("Measurement stopped."));
        assert!(h.state().spot_measurement(0).is_none());
        ms
    });
    println!(
        "STOP_MS countdown={countdown_ms:.1} sweep={sweep_ms:.1} esc={esc_ms:.1} solve={solve_ms:.1}"
    );
    for ms in [countdown_ms, sweep_ms, esc_ms, solve_ms] {
        assert!(ms < 100.0, "stop took {ms:.1} ms (fastest of three tries)");
    }
}

/// The fastest of up to three timings of `stop`, taken again only while over 100 ms:
/// other load on the machine can only add time to a stop, so the fastest try is the one
/// that measures the app. A stop that is slow every time still fails.
fn fastest_of_three(mut stop: impl FnMut() -> f64) -> f64 {
    let mut best = stop();
    for _ in 0..2 {
        if best < 100.0 {
            break;
        }
        best = best.min(stop());
    }
    best
}

#[test]
fn error_states_render_in_plain_words() {
    // Missing mic state.
    let mut harness_no_mic = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(|cc| FlatfieldApp::new(cc, Arc::new(NoMicBackend), true));
    settle(&mut harness_no_mic);
    go_to_connect(&mut harness_no_mic);
    assert!(harness_no_mic.query_by_label("Not plugged in").is_some());

    // Sample rate mismatch state.
    let mismatch = Arc::new(FakeBackend::delay_gain(0, 1.0).with_rates(44_100, 48_000));
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, mismatch, true);
            a.set_countdown_s(0.0);
            a
        });
    settle(&mut harness);
    go_to_measure(&mut harness);
    click_button(&mut harness, "Measure spot 1");
    step_until(&mut harness, |s| !s.is_measuring());
    harness.step();
    let err = harness.state().error_message().unwrap_or_default();
    let guidance = if cfg!(target_os = "linux") {
        "pw-metadata -n settings 0 clock.force-rate 48000"
    } else if cfg!(target_os = "macos") {
        "Audio MIDI Setup"
    } else if cfg!(windows) {
        "Windows Sound settings"
    } else {
        "Sample rates differ"
    };
    assert!(err.contains(guidance) && err.contains("48000"), "got {err}");
    assert!(harness.query_by_label_contains(guidance).is_some());
    assert!(harness.query_by_label("Try again").is_some());
}

/// Offscreen wgpu screenshots (never an on-screen window): Measure mid-spot, in round
/// 2 with the correction applied, and once the spot is done, at 1280x720, 1920x1080,
/// phone width (420x860), and in Light mode at 1280x720. `FLATFIELD_SHOTS` picks the
/// folder.
/// Run with `--release -- --ignored --nocapture`.
#[test]
#[ignore = "writes screenshots to /tmp/claude-1000/measure-loop"]
fn render_flow_screenshots() {
    let out_dir = std::env::var_os("FLATFIELD_SHOTS").map_or_else(
        || PathBuf::from("/tmp/claude-1000/measure-loop"),
        PathBuf::from,
    );
    std::fs::create_dir_all(&out_dir).unwrap();
    for (w, hgt, mode, tag) in [
        (1280.0, 720.0, ThemeMode::Dark, ""),
        (1920.0, 1080.0, ThemeMode::Dark, ""),
        (1280.0, 720.0, ThemeMode::Light, "light-"),
        (420.0, 860.0, ThemeMode::Dark, "phone-"),
    ] {
        let cal_bytes =
            b"\"Sens Factor =-1.378dB, SERNO: 7103946\"\n20 0.0\n100 0.15\n1000 0.0\n20000 -1.2\n";
        let mut h = Harness::builder()
            .with_size(Vec2::new(w, hgt))
            .with_render_cursor(false)
            .wgpu()
            .build_eframe(|cc| {
                let mut a = FlatfieldApp::new(cc, synthetic_laptop_backend(), true);
                a.set_countdown_s(0.0);
                a
            });
        settle(&mut h);
        h.state_mut().set_theme_mode(mode);
        h.step();
        drop_cal_file(&mut h, "umik1_7103946.txt", cal_bytes);
        h.step();
        go_to_measure(&mut h);
        click_button(&mut h, "Measure spot 1");
        // Mid-spot: round 2, the Right sweep through the correction, halfway.
        step_until(&mut h, |s| {
            s.loop_view_of(0)
                .is_some_and(|v| v.rounds >= 1 && v.correction.is_some())
                && s.spot_status()
                    .is_some_and(|st| st.target == "Right" && st.sweep_progress > 0.45)
        });
        h.run_steps(2);
        h.render()
            .expect("render measure")
            .save(out_dir.join(format!("measure-{tag}{w}x{hgt}.png")))
            .unwrap();
        // A finished spot: its notes (wrapped, never cut short) and final charts.
        step_until(&mut h, |s| !s.is_measuring());
        h.run_steps(2);
        h.render()
            .expect("render measured spot")
            .save(out_dir.join(format!("measure-done-{tag}{w}x{hgt}.png")))
            .unwrap();
    }
}

#[test]
fn rail_navigation_works_on_the_first_click_for_every_page() {
    let backend = level_backend(0.04);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| FlatfieldApp::new(cc, backend, true));
    settle(&mut harness);
    // On cold Home all six calibration steps are locked and clicking them stays on Home.
    for label in [
        "What you're tuning",
        "Connect",
        "Level",
        "Measure",
        "Review",
        "Export",
    ] {
        click_rail(&mut harness, label);
        assert_eq!(
            harness.state().screen(),
            Screen::Home,
            "cold Home keeps {label} locked"
        );
    }
    // Opening a saved session unlocks every step; each rail click lands on the first click.
    let dir = std::env::temp_dir().join(format!("flatfield-rail-nav-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("old.flatfield");
    std::fs::copy(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/old_session_2spot.flatfield"),
        &path,
    )
    .unwrap();
    harness.state_mut().open_session(&path);
    harness.run_steps(2);
    for (label, screen, title) in [
        ("Level", Screen::Level, "Set the volume"),
        ("Connect", Screen::Connect, "Speakers and microphone"),
        (
            "Measure",
            Screen::Measure,
            "Spot 3 of 3 — Mic where the middle of your head is, facing the screen",
        ),
        (
            "Review",
            Screen::Review,
            "How your speakers sound across your listening spots, and how the correction fixes them.",
        ),
        (
            "Export",
            Screen::Export,
            "Save correction files and step-by-step setup instructions for your sound app.",
        ),
        (
            "What you're tuning",
            Screen::Scenario,
            "What are you tuning?",
        ),
        ("Home", Screen::Home, "Measure your speakers"),
    ] {
        click_rail(&mut harness, label);
        assert_eq!(harness.state().screen(), screen, "after clicking {label}");
        assert!(harness.query_by_label(title).is_some(), "{title}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The rail and the Measure screen say the same thing at every spot, in the
/// same words ("Spot 3 of 3").
#[test]
fn rail_and_screen_spot_wording_match_at_every_spot() {
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(|cc| FlatfieldApp::new(cc, synthetic_laptop_backend(), true));
    settle(&mut h);
    // Before reaching Measure, the rail does not show "Spot 1 of 3".
    assert!(h.query_by_label("Spot 1 of 3").is_none());
    go_to_measure(&mut h);
    for i in 0..3 {
        click_button(&mut h, &format!("Spot {}", i + 1));
        h.run_steps(2);
        let words = format!("Spot {} of 3", i + 1);
        assert_eq!(h.state().spot_wording(), words);
        // Rail row (exact label) and the screen heading (starts with it).
        assert!(h.query_by_label(&words).is_some(), "rail lacks {words}");
        assert!(
            h.query_by_label_contains(&format!("{words} — Mic"))
                .is_some(),
            "screen lacks {words}"
        );
    }
}

/// A fake sweep reports its frequency continuously (many distinct values), and every
/// speaker, "All speakers together" included, ends with one kept sample per round.
#[test]
fn fake_sweep_progress_moves_and_every_speaker_gets_a_sample_per_round() {
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(|cc| {
            let mut a = FlatfieldApp::new(cc, synthetic_laptop_backend(), true);
            a.set_countdown_s(0.0);
            a
        });
    settle(&mut h);
    go_to_measure(&mut h);
    click_button(&mut h, "Measure spot 1");
    let mut values: Vec<u64> = Vec::new();
    for _ in 0..FRAME_CAP {
        harness_step(&mut h);
        if let Some(s) = h.state().spot_status()
            && s.freq_hz.is_some()
        {
            let v = (s.sweep_progress * 1e6) as u64;
            if !values.contains(&v) {
                values.push(v);
            }
        }
        if !h.state().is_measuring() {
            break;
        }
    }
    h.step();
    assert!(values.len() >= 10, "only {} distinct values", values.len());
    let view = h.state().loop_view_of(0).expect("loop view");
    assert_eq!(view.charts.len(), 3, "Left, Right and All together");
    assert_eq!(view.dots.len(), 3);
    for t in &view.dots {
        assert_eq!(t.dots.len(), view.rounds, "{}", t.label);
    }
    assert!(h.query_by_label("Spot 1 measured").is_some());
}

/// While a spot is measured the status card shows how far the sweep playing now is and
/// how long it has left, in words on screen, and the words change as the sweep plays;
/// the mic meter shows the level the mic hears. Idle, it says no sweep is playing.
#[test]
fn sweep_progress_time_left_and_mic_level_show_and_update() {
    let mut h = paced_app(false, 0.0);
    assert!(h.query_by_label_contains("No sweep playing").is_some());
    click_button(&mut h, "Measure spot 1");
    let mut shown: Vec<String> = Vec::new();
    let mut fracs: Vec<u64> = Vec::new();
    let mut mic_seen = false;
    for _ in 0..FRAME_CAP {
        harness_step(&mut h);
        if !h.state().is_measuring() {
            break;
        }
        let (frac, words, peak) =
            flatfield_app::measure_loop::sweep_progress_row(h.state().spot_status(), true);
        if words.contains("left in this sweep") && h.query_by_label_contains(&words).is_some() {
            if shown.last() != Some(&words) {
                shown.push(words);
            }
            let f = (frac * 1e3) as u64;
            if !fracs.contains(&f) {
                fracs.push(f);
            }
        }
        // The meter's plain word ("quiet", "good", "too loud"), never "dBFS".
        if peak.is_some()
            && h.query_by_label(flatfield_app::measure_loop::mic_words(peak))
                .is_some()
        {
            mic_seen = true;
        }
        assert!(
            h.query_by_label_contains("dBFS").is_none(),
            "no dBFS on screen"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    h.step();
    println!(
        "progress lines shown: {}, fractions: {}",
        shown.len(),
        fracs.len()
    );
    assert!(
        shown.len() >= 10,
        "progress words on screen and moving: {shown:?}"
    );
    assert!(
        shown
            .iter()
            .any(|s| s.starts_with("Sweep ") && s.contains(" s left in this sweep")),
        "{shown:?}"
    );
    assert!(fracs.len() >= 10, "bar moves: {fracs:?}");
    assert!(mic_seen, "mic level shown in plain words");
    assert!(
        h.query_by_label_contains("No sweep playing").is_some(),
        "idle again"
    );
}

/// Level for Level's fake, a laptop 20 dB louder for Measure's sweeps: the amplifier
/// turned up between Level and Measure.
struct TurnedUp {
    level: FakeBackend,
    measure: FakeBackend,
}

impl Backend for TurnedUp {
    fn checks_mic_volume(&self, i: &str) -> bool {
        self.level.checks_mic_volume(i)
    }
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        self.level.devices()
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        self.measure.play_record(o, i, req)
    }
    fn record(&self, i: &str, req: RecordRequest) -> Result<Capture> {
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

/// Offscreen wgpu screenshots of Level's new words at 1280x720 and phone width
/// (390x844): starting quietly, not heard (a muted mic), too loud, and a volume
/// change noticed by Measure. `FLATFIELD_SHOTS` picks the folder.
#[test]
#[ignore = "writes screenshots to FLATFIELD_SHOTS"]
fn render_level_message_screenshots() {
    let out_dir = std::env::var_os("FLATFIELD_SHOTS").map_or_else(
        || PathBuf::from("/tmp/claude-1000/level-shots"),
        PathBuf::from,
    );
    std::fs::create_dir_all(&out_dir).unwrap();
    for (w, hgt) in [(1280.0f32, 720.0f32), (390.0, 844.0)] {
        let shot = |h: &mut Harness<'_, FlatfieldApp>, name: &str| {
            h.run_steps(3);
            let file = out_dir.join(format!("level-{name}-{w}x{hgt}.png"));
            h.render().expect("render").save(&file).unwrap();
            println!("saved {}", file.display());
        };
        let build = |backend: Arc<dyn Backend>| {
            let mut h = Harness::builder()
                .with_size(Vec2::new(w, hgt))
                .with_render_cursor(false)
                .wgpu()
                .build_eframe(move |cc| {
                    let mut a = FlatfieldApp::new(cc, backend, true);
                    a.set_countdown_s(0.0);
                    a
                });
            settle(&mut h);
            go_to_level(&mut h);
            h
        };

        // Starting quietly, then stopped by hand.
        let mut h = build(level_backend(0.04));
        click_button(&mut h, "Start test sound");
        step_until(&mut h, |s| s.is_level_running());
        for _ in 0..FRAME_CAP {
            h.step();
            if h.query_by_label_contains("Starting quietly").is_some() {
                break;
            }
            std::thread::sleep(WAIT_PAUSE);
        }
        shot(&mut h, "starting-quietly");
        h.get_by_label("Stop sound").click();
        step_until(&mut h, |s| !s.is_level_running());

        // A muted mic: digital silence, nothing plays.
        let mut h = build(Arc::new(FakeBackend::delay_gain(240, 0.04)));
        click_button(&mut h, "Start test sound");
        step_until(&mut h, |s| !s.is_level_running());
        shot(&mut h, "not-heard");

        // Far too loud even at the quiet start.
        let mut h = build(level_backend(30.0));
        click_button(&mut h, "Start test sound");
        step_until(&mut h, |s| !s.is_level_running());
        shot(&mut h, "too-loud");

        // Level checks out; the amplifier is turned up before Measure.
        let mut level = FakeBackend::delay_gain(240, 0.04);
        level.ambient = ambience(1e-4);
        let measure = FakeBackend::with_closure(|played| {
            let mut sys = SimSystem::flat(48_000.0);
            sys.gain = 0.4;
            sys.run(played, 48_000)
        });
        let mut h = build(Arc::new(TurnedUp { level, measure }));
        click_button(&mut h, "Start test sound");
        step_until(&mut h, |s| {
            s.level_view()
                .and_then(|v| v.assessment.as_ref())
                .is_some_and(|a| a.instruction == Instruction::Good)
        });
        h.get_by_label("Stop sound").click();
        step_until(&mut h, |s| !s.is_level_running());
        click_button(&mut h, "Next: Measure");
        h.step();
        click_button(&mut h, "Measure spot 1");
        step_until(&mut h, |s| !s.is_measuring());
        assert_eq!(h.state().screen(), Screen::Level);
        shot(&mut h, "volume-stop");
    }
}
