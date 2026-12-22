//! Tests for plan items 2.1, 1.3, and 3.2:
//! - 2.1 (AUDIO-3, AUDIO-5, UX-4, ARCH-11, VERIFY-B-3): one `Connected` value binds
//!   output, microphone, calibration, and checked level; no route plays a sweep without
//!   a valid checked level; vanished devices leave an empty choice + plain message and
//!   never swap; the same physical device returning (even at a different list index)
//!   keeps its checked level.
//! - 1.3 (UX-2): Stereo prefers the system's default physical output; built-in only for
//!   Laptop; manual choice is kept across scenario switches.
//! - 3.2 (DSP-3, DSP-4, verify-a M1): an opened session's calibration belongs strictly
//!   to that session and never touches the user's CalStore or connected mic; uncalibrated
//!   sessions open uncalibrated and say so; 0° vs 90° file is chosen by setup immediately.

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::{CalStore, FlatfieldApp, Screen};
use flatfield_audio::{
    Backend, Capture, DEFAULT_LEVEL_DBFS, DeviceInfo, FakeBackend, LoopStreamRequest,
    PlayRecordRequest, RecordRequest, Result, StreamConfigDesc, linear_to_dbfs,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CAL_UMIK2: &str = include_str!("fixtures/umik2_8199999.txt");

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("flatfield-device-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn dev(
    name: &str,
    desc: &str,
    input: bool,
    output: bool,
    default_in: bool,
    default_out: bool,
    umik: bool,
) -> DeviceInfo {
    DeviceInfo {
        name: name.into(),
        is_input: input,
        is_output: output,
        is_default_input: default_in,
        is_default_output: default_out,
        is_measurement_mic: umik,
        default_input_config: input.then(|| StreamConfigDesc {
            channels: 2,
            sample_rate: 48_000,
            sample_format: "I32".into(),
        }),
        default_output_config: output.then(|| StreamConfigDesc {
            channels: 2,
            sample_rate: 48_000,
            sample_format: "F32".into(),
        }),
        supported_sample_rates: vec![48_000],
        max_channels: 2,
        card_desc: Some(desc.into()),
    }
}

struct Rig {
    inner: FakeBackend,
    devices: Mutex<Vec<DeviceInfo>>,
    gain: Arc<AtomicU64>,
    silent: Arc<AtomicBool>,
    log: Mutex<Vec<(String, String, String, f64)>>,
    /// How long the level sound takes to end after it is told to stop.
    stop_lag_ms: AtomicU64,
    /// Sweeps and level sounds play until they are told to stop.
    hold_sound: AtomicBool,
}

impl Rig {
    fn new(gain: f64, devices: Vec<DeviceInfo>) -> Arc<Self> {
        let g = Arc::new(AtomicU64::new(gain.to_bits()));
        let g2 = Arc::clone(&g);
        let silent = Arc::new(AtomicBool::new(false));
        let silent2 = Arc::clone(&silent);
        let mut be = FakeBackend::with_closure(move |p| {
            let mut o = vec![0.0; p.len() + 240];
            if !silent2.load(Ordering::SeqCst) {
                let gain = f64::from_bits(g2.load(Ordering::SeqCst));
                for (i, s) in p.iter().enumerate() {
                    o[i + 240] = s * gain;
                }
            }
            o
        });
        let mut s = 0x2545_F491_4F6C_DD1Du64;
        be.ambient = (0..48_000)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                ((s >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0) * 1e-5
            })
            .collect();
        be.progress_pace = Duration::ZERO;
        Arc::new(Self {
            inner: be,
            devices: Mutex::new(devices),
            gain: g,
            silent,
            log: Mutex::default(),
            stop_lag_ms: AtomicU64::new(0),
            hold_sound: AtomicBool::new(false),
        })
    }

    fn set_devices(&self, devices: Vec<DeviceInfo>) {
        *self.devices.lock().unwrap() = devices;
    }

    fn set_gain(&self, gain: f64) {
        self.gain.store(gain.to_bits(), Ordering::SeqCst);
    }

    fn sweep_count(&self) -> usize {
        self.log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.0 == "sweep")
            .count()
    }
}

impl Backend for Rig {
    fn checks_mic_volume(&self, i: &str) -> bool {
        self.inner.checks_mic_volume(i)
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        Ok(self.devices.lock().unwrap().clone())
    }

    fn devices_beside_sound(&self) -> Option<Result<Vec<DeviceInfo>>> {
        Some(self.devices())
    }

    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        let pk = req.stimulus.iter().fold(0.0f64, |m, v| m.max(v.abs()));
        self.log
            .lock()
            .unwrap()
            .push(("sweep".into(), o.into(), i.into(), linear_to_dbfs(pk)));
        let t = Instant::now();
        while self.hold_sound.load(Ordering::SeqCst)
            && !req.stop.is_stopped()
            && t.elapsed() < Duration::from_secs(30)
        {
            std::thread::sleep(Duration::from_millis(2));
        }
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
        self.log
            .lock()
            .unwrap()
            .push(("level".into(), o.into(), i.into(), 0.0));
        if self.hold_sound.load(Ordering::SeqCst) {
            while !req.stop.is_stopped() {
                std::thread::sleep(Duration::from_millis(2));
            }
            return Ok(());
        }
        if self.silent.load(Ordering::SeqCst) {
            let zeros = vec![0.0; 4_800];
            while !req.stop.is_stopped() {
                on_chunk(&zeros);
                std::thread::sleep(Duration::from_millis(2));
            }
            return Ok(());
        }
        let played = self.inner.play_loop(o, i, req, on_chunk);
        std::thread::sleep(Duration::from_millis(
            self.stop_lag_ms.load(Ordering::SeqCst),
        ));
        played
    }
}

fn dac_and_umik_devices() -> Vec<DeviceInfo> {
    vec![
        dev("Hi-fi DAC", "Hi-fi DAC", false, true, false, true, false),
        dev(
            "HDMI amplifier",
            "HDMI amplifier",
            false,
            true,
            false,
            false,
            false,
        ),
        dev(
            "front:CARD=UMIK2,DEV=0",
            "UMIK-2",
            true,
            false,
            false,
            false,
            true,
        ),
        dev("Webcam mic", "Webcam mic", true, false, true, false, false),
    ]
}

fn until(
    h: &mut Harness<'_, FlatfieldApp>,
    secs: f64,
    cond: impl Fn(&FlatfieldApp) -> bool,
) -> bool {
    let t = Instant::now();
    while t.elapsed().as_secs_f64() < secs {
        h.step();
        if cond(h.state()) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    false
}

fn click_button(h: &mut Harness<'_, FlatfieldApp>, label: &str) {
    h.get_all_by_label(label)
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no button {label:?}"))
        .click();
    h.step();
    h.step();
}

fn button_enabled(h: &Harness<'_, FlatfieldApp>, label: &str) -> bool {
    !h.get_all_by_label(label)
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no button {label:?}"))
        .accesskit_node()
        .is_disabled()
}

fn start_app(
    rig: &Arc<Rig>,
    store: Option<PathBuf>,
    sessions: Option<PathBuf>,
) -> Harness<'static, FlatfieldApp> {
    let backend: Arc<dyn Backend> = Arc::clone(rig) as Arc<dyn Backend>;
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, backend, true);
            a.set_countdown_s(0.0);
            if let Some(s) = store {
                a.set_cal_store(Some(CalStore::at(s)));
            }
            if let Some(d) = sessions {
                a.set_session_store(Some(d), None);
            }
            a
        });
    assert!(until(&mut h, 20.0, |s| !s.devices_loading()));
    h.step();
    h
}

fn settle_level_good(h: &mut Harness<'_, FlatfieldApp>) {
    let label = if h.state().level_view().is_some() {
        "Start again"
    } else {
        "Start test sound"
    };
    click_button(h, label);
    assert!(
        until(h, 20.0, |s| {
            s.level_view()
                .and_then(|v| v.assessment.as_ref())
                .is_some_and(|a| a.instruction.is_settled())
        }),
        "level never settled: {:?}",
        h.state().level_view().and_then(|v| v.assessment.clone())
    );
    h.step();
}

fn refresh_and_wait(h: &mut Harness<'_, FlatfieldApp>) {
    h.state().notify_devices_changed();
    h.step();
    assert!(until(h, 20.0, |s| !s.devices_loading()));
    h.step();
}

fn synthetic_cal(serial: &str, db_at_16k: f64) -> String {
    format!(
        "\"Sens Factor =-14.000dB, AGain =18dB, SERNO: {serial}\"\n\
         20.0\t0.0\n\
         1000.0\t0.0\n\
         10000.0\t{db_at_16k:.3}\n\
         16000.0\t{db_at_16k:.3}\n\
         20000.0\t{db_at_16k:.3}\n"
    )
}

/// 2.1 (AUDIO-3, UX-4): Before Level, at 100 dB (TurnDown, calibrated & uncalibrated),
/// and when unheard, Next: Measure stays disabled and Measure stays locked.
#[test]
fn level_blocks_next_and_rail_unless_reading_is_valid() {
    // Gain 2.95 -> ~100 dB SPL (TurnDown by ~30 dB) with UMIK-2 cal.
    let rig = Rig::new(2.95, dac_and_umik_devices());
    let mut h = start_app(&rig, None, None);
    click_button(&mut h, "New measurement");
    click_button(&mut h, "Next: Connect");
    h.state_mut()
        .load_cal_bytes("8199999.txt", CAL_UMIK2.as_bytes());
    h.step();
    click_button(&mut h, "Next: Level");
    assert_eq!(h.state().screen(), Screen::Level);

    // Before running Level: Next: Measure disabled and Measure rail locked.
    assert!(
        !button_enabled(&h, "Next: Measure"),
        "Next disabled before Level"
    );
    assert!(
        !h.state().step_unlocked(Screen::Measure),
        "Measure rail locked before Level"
    );
    h.state_mut().set_screen(Screen::Measure);
    assert_eq!(h.state().screen(), Screen::Level);

    // Calibrated 100 dB (TurnDown): Next stays disabled, Measure stays locked.
    click_button(&mut h, "Start test sound");
    assert!(until(&mut h, 20.0, |s| {
        s.level_view()
            .and_then(|v| v.assessment.as_ref())
            .is_some_and(|a| matches!(a.instruction, flatfield_audio::Instruction::TurnDown { .. }))
    }));
    h.step();
    assert!(
        !button_enabled(&h, "Next: Measure"),
        "Next disabled at 100 dB TurnDown"
    );
    assert!(
        !h.state().step_unlocked(Screen::Measure),
        "Measure locked at 100 dB TurnDown"
    );
    h.key_press(egui::Key::Escape);
    assert!(until(&mut h, 20.0, |s| !s.is_level_running()));
    h.step();
    assert!(
        !button_enabled(&h, "Next: Measure"),
        "Next stays disabled after stopping TurnDown"
    );
    assert_eq!(rig.sweep_count(), 0);

    // Quiet but clear of the room noise (a speaker already at full volume): may continue,
    // as the page says.
    rig.set_gain(0.002);
    click_button(&mut h, "Start again");
    assert!(until(&mut h, 20.0, |s| {
        s.level_view()
            .and_then(|v| v.assessment.as_ref())
            .is_some_and(|a| {
                matches!(a.instruction, flatfield_audio::Instruction::TurnUp { .. }) && a.usable
            })
    }));
    h.step();
    assert!(
        button_enabled(&h, "Next: Measure"),
        "Next enabled on a usable TurnUp"
    );
    h.key_press(egui::Key::Escape);
    assert!(until(&mut h, 20.0, |s| !s.is_level_running()));

    // Silent / unheard: Next stays disabled.
    rig.silent.store(true, Ordering::SeqCst);
    h.step();
    click_button(&mut h, "Start again");
    assert!(until(&mut h, 20.0, |s| {
        s.level_view()
            .and_then(|v| v.assessment.as_ref())
            .is_some_and(|a| a.reading_spl.is_none())
    }));
    h.step();
    assert!(
        !button_enabled(&h, "Next: Measure"),
        "Next disabled when unheard"
    );
    h.key_press(egui::Key::Escape);
    assert!(until(&mut h, 20.0, |s| !s.is_level_running()));
    h.step();
    rig.silent.store(false, Ordering::SeqCst);

    // Good reading (~70 dB SPL): Next unlocks and Measure works.
    rig.set_gain(0.09);
    settle_level_good(&mut h);
    assert!(button_enabled(&h, "Next: Measure"), "Next enabled on Good");
    click_button(&mut h, "Next: Measure");
    assert!(until(&mut h, 10.0, |s| s.screen() == Screen::Measure
        && !s.is_level_running()));
    assert!(h.state().level_setting().is_some());
    assert!(h.state().step_unlocked(Screen::Measure));

    // Uncalibrated 100 dB TurnDown: Next stays disabled as well.
    let rig_u = Rig::new(1.26, dac_and_umik_devices());
    let mut hu = start_app(&rig_u, None, None);
    click_button(&mut hu, "New measurement");
    click_button(&mut hu, "Next: Connect");
    click_button(&mut hu, "Next: Level");
    click_button(&mut hu, "Start test sound");
    assert!(until(&mut hu, 20.0, |s| {
        s.level_view()
            .and_then(|v| v.assessment.as_ref())
            .is_some_and(|a| matches!(a.instruction, flatfield_audio::Instruction::TurnDown { .. }))
    }));
    hu.step();
    assert!(
        !button_enabled(&hu, "Next: Measure"),
        "Next disabled at uncalibrated 100 dB"
    );
    assert!(!hu.state().step_unlocked(Screen::Measure));
    hu.key_press(egui::Key::Escape);
    assert!(until(&mut hu, 20.0, |s| !s.is_level_running()));
    assert_eq!(rig_u.sweep_count(), 0);
}

/// 2.1 (VERIFY-B-3): Starting a New measurement resets level_dbfs and requires a fresh Level.
#[test]
fn new_measurement_clears_previous_level_and_drive() {
    let rig = Rig::new(0.04, dac_and_umik_devices());
    let mut h = start_app(&rig, None, None);
    click_button(&mut h, "New measurement");
    click_button(&mut h, "Next: Connect");
    click_button(&mut h, "Next: Level");
    settle_level_good(&mut h);
    click_button(&mut h, "Next: Measure");
    assert!(until(&mut h, 10.0, |s| s.screen() == Screen::Measure
        && !s.is_level_running()));
    assert!(h.state().level_dbfs() > DEFAULT_LEVEL_DBFS);

    // Start a fresh measurement from Home.
    h.state_mut().set_screen(Screen::Home);
    h.run_steps(2);
    click_button(&mut h, "New measurement");
    click_button(&mut h, "Next: Connect");
    click_button(&mut h, "Next: Level");

    assert_eq!(
        h.state().level_dbfs(),
        DEFAULT_LEVEL_DBFS,
        "drive reset on New"
    );
    assert!(
        h.state().level_setting().is_none(),
        "no stale setting on New"
    );
    assert!(!button_enabled(&h, "Next: Measure"), "Next locked on New");
    assert!(
        !h.state().step_unlocked(Screen::Measure),
        "Measure rail locked on New"
    );
}

/// 2.1 (AUDIO-5): Unplugging DAC & UMIK after Level leaves empty choices (never swaps
/// to HDMI/Webcam), drops active cal, blocks sweeps, and shows a plain message.
/// Reconnecting the same physical devices at different list positions keeps the level.
#[test]
fn vanished_devices_never_swap_and_reconnecting_same_devices_keeps_level() {
    let dir = temp_dir("vanish");
    let rig = Rig::new(0.09, dac_and_umik_devices());
    let mut h = start_app(&rig, Some(dir.join("cal")), None);
    click_button(&mut h, "New measurement");
    click_button(&mut h, "Next: Connect");
    h.state_mut()
        .load_cal_bytes("8199999.txt", CAL_UMIK2.as_bytes());
    h.step();
    assert!(h.state().calibration_line().is_some());
    click_button(&mut h, "Next: Level");
    settle_level_good(&mut h);
    click_button(&mut h, "Next: Measure");
    assert!(until(&mut h, 10.0, |s| s.screen() == Screen::Measure
        && !s.is_level_running()));
    let saved_dbfs = h.state().level_dbfs();

    // Unplug DAC and UMIK; only HDMI amplifier and Webcam mic remain.
    rig.set_devices(vec![
        dev(
            "HDMI amplifier",
            "HDMI amplifier",
            false,
            true,
            false,
            true,
            false,
        ),
        dev("Webcam mic", "Webcam mic", true, false, true, false, false),
    ]);
    refresh_and_wait(&mut h);

    assert_ne!(
        h.state().screen(),
        Screen::Measure,
        "must leave Measure when devices vanish"
    );
    assert!(
        h.state().error_message().is_some(),
        "plain disconnect message shown"
    );
    assert!(
        h.state().level_setting().is_none(),
        "level detached while vanished"
    );
    assert!(
        h.state().calibration_line().is_none(),
        "UMIK cal not applied to Webcam"
    );
    assert!(
        !h.state().step_unlocked(Screen::Measure),
        "Measure locked while vanished"
    );
    assert!(
        h.query_by_value("HDMI amplifier").is_none(),
        "must not silently swap to HDMI amplifier"
    );
    assert!(
        h.query_by_value("Webcam mic").is_none(),
        "must not silently swap to Webcam mic"
    );
    assert_eq!(rig.sweep_count(), 0);

    // Same physical DAC and UMIK come back — at DIFFERENT list positions!
    rig.set_devices(vec![
        dev(
            "HDMI amplifier",
            "HDMI amplifier",
            false,
            true,
            false,
            false,
            false,
        ),
        dev("Webcam mic", "Webcam mic", true, false, false, false, false),
        dev("Hi-fi DAC", "Hi-fi DAC", false, true, false, true, false),
        dev(
            "front:CARD=UMIK2,DEV=0",
            "UMIK-2",
            true,
            false,
            false,
            false,
            true,
        ),
    ]);
    refresh_and_wait(&mut h);

    assert_eq!(
        h.state().error_message(),
        None,
        "disconnect message cleared on reconnect"
    );
    assert!(
        h.state().calibration_line().is_some(),
        "UMIK cal restored on reconnect"
    );
    assert!(
        h.state().level_setting().is_some(),
        "checked level kept on same-device reconnect"
    );
    assert_eq!(h.state().level_dbfs(), saved_dbfs);
    assert!(
        h.state().step_unlocked(Screen::Measure),
        "Measure unlocked again on reconnect"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 2.1 (reopened session & retake): Opening a saved session clears live checked level;
/// retaking a spot on Measure cannot start a sweep until Level is checked again.
#[test]
fn reopened_session_retake_cannot_play_without_level_check() {
    let dir = temp_dir("reopen-retake");
    let path = dir.join("old.flatfield");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/old_session_2spot.flatfield"),
        &path,
    )
    .unwrap();
    let rig = Rig::new(0.06, dac_and_umik_devices());
    let mut h = start_app(&rig, None, None);
    h.state_mut().open_session(&path);
    h.run_steps(2);
    assert_eq!(h.state().screen(), Screen::Review);
    assert!(h.state().level_setting().is_none());

    // User can inspect Measure via the rail, but cannot measure spot 3 OR retake spot 1
    // without checking Level first.
    h.state_mut().set_screen(Screen::Measure);
    h.run_steps(2);
    assert_eq!(h.state().screen(), Screen::Measure);
    assert!(
        h.query_by_label("Measure spot 3").is_none(),
        "measuring an unmeasured spot is not offered on a reopened session without Level"
    );
    assert!(h.get_all_by_label_contains("Go to ").next().is_some());
    h.state_mut().select_spot(0);
    h.run_steps(2);
    assert!(
        !button_enabled(&h, "Measure this spot again"),
        "retake disabled on reopened session without Level"
    );
    assert_eq!(rig.sweep_count(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// 2.1 (AUDIO-5): Manually changing output, input, or calibration clears the checked level
/// and locks Measure until Level is run again.
#[test]
fn changing_output_input_or_calibration_clears_level() {
    let rig = Rig::new(0.09, dac_and_umik_devices());
    let mut h = start_app(&rig, None, None);
    click_button(&mut h, "New measurement");
    click_button(&mut h, "Next: Connect");
    h.state_mut()
        .load_cal_bytes("8199999.txt", CAL_UMIK2.as_bytes());
    h.step();
    click_button(&mut h, "Next: Level");
    settle_level_good(&mut h);
    click_button(&mut h, "Next: Measure");
    assert!(until(&mut h, 10.0, |s| s.screen() == Screen::Measure
        && !s.is_level_running()));
    assert!(h.state().level_setting().is_some());

    // Changing output on Connect clears the checked level and locks Measure.
    h.state_mut().set_screen(Screen::Connect);
    h.run_steps(2);
    h.get_by_value("Hi-fi DAC").click();
    h.run_steps(2);
    h.get_all_by_label("HDMI amplifier").next().unwrap().click();
    h.run_steps(2);
    assert!(
        h.state().level_setting().is_none(),
        "output change clears level"
    );
    assert!(
        !h.state().step_unlocked(Screen::Measure),
        "output change locks Measure"
    );

    // Re-check Level, then change input to Webcam mic -> drops UMIK cal AND clears level.
    click_button(&mut h, "Next: Level");
    settle_level_good(&mut h);
    click_button(&mut h, "Next: Measure");
    assert!(until(&mut h, 10.0, |s| s.screen() == Screen::Measure
        && !s.is_level_running()));
    h.state_mut().set_screen(Screen::Connect);
    h.run_steps(2);
    h.get_by_value("UMIK-2 measurement microphone").click();
    h.run_steps(2);
    h.get_all_by_label("Webcam mic").next().unwrap().click();
    h.run_steps(2);
    assert!(
        h.state().level_setting().is_none(),
        "input change clears level"
    );
    assert!(
        h.state().calibration_line().is_none(),
        "input change drops old UMIK cal"
    );
    assert!(
        !h.state().step_unlocked(Screen::Measure),
        "input change locks Measure"
    );

    // Switch back to UMIK, check Level, then load a calibration -> clears level.
    h.get_by_value("Webcam mic").click();
    h.run_steps(2);
    h.get_all_by_label("UMIK-2 measurement microphone")
        .next()
        .unwrap()
        .click();
    h.run_steps(2);
    rig.set_gain(0.04);
    click_button(&mut h, "Next: Level");
    settle_level_good(&mut h);
    click_button(&mut h, "Next: Measure");
    assert!(until(&mut h, 10.0, |s| s.screen() == Screen::Measure
        && !s.is_level_running()));
    assert!(h.state().level_setting().is_some());
    h.state_mut()
        .load_cal_bytes("8199999.txt", CAL_UMIK2.as_bytes());
    h.run_steps(2);
    assert!(
        h.state().level_setting().is_none(),
        "calibration change clears level"
    );
    assert!(
        !h.state().step_unlocked(Screen::Measure),
        "calibration change locks Measure"
    );
}

/// 1.3 (UX-2): Stereo prefers default physical output (USB DAC), Laptop prefers
/// built-in speakers, and a manual choice survives scenario switches.
#[test]
fn stereo_prefers_default_dac_laptop_prefers_builtin_and_manual_choice_kept() {
    let devices = vec![
        dev(
            "front:CARD=PCH,DEV=0",
            "HDA Intel PCH",
            false,
            true,
            false,
            false,
            false,
        ),
        dev("USB DAC", "USB DAC", false, true, false, true, false),
        dev(
            "front:CARD=UMIK2,DEV=0",
            "UMIK-2",
            true,
            false,
            false,
            false,
            true,
        ),
    ];
    let rig = Rig::new(0.06, devices);
    let mut h = start_app(&rig, None, None);
    click_button(&mut h, "New measurement");
    // Default scenario is Laptop -> picks Built-in speakers.
    click_button(&mut h, "Next: Connect");
    assert!(
        h.query_by_value("Built-in speakers").is_some(),
        "Laptop prefers Built-in speakers"
    );

    // Switch to Stereo -> auto-picks default physical output (USB DAC).
    click_button(&mut h, "Back");
    h.get_all_by_label("Stereo").next().unwrap().click();
    h.run_steps(2);
    click_button(&mut h, "Next: Connect");
    assert!(
        h.query_by_value("USB DAC").is_some(),
        "Stereo prefers system default physical output (USB DAC)"
    );

    // Manually pick Built-in speakers on Connect while on Stereo.
    h.get_all_by_label("Speakers").next();
    h.get_by_value("USB DAC").click();
    h.run_steps(2);
    h.get_all_by_label("Built-in speakers")
        .next()
        .unwrap()
        .click();
    h.run_steps(2);
    assert!(h.query_by_value("Built-in speakers").is_some());

    // Switch to Laptop and back to Stereo -> manual choice stays Built-in speakers!
    click_button(&mut h, "Back");
    h.get_all_by_label("Laptop").next().unwrap().click();
    h.run_steps(2);
    h.get_all_by_label("Stereo").next().unwrap().click();
    h.run_steps(2);
    click_button(&mut h, "Next: Connect");
    assert!(
        h.query_by_value("Built-in speakers").is_some(),
        "manual output choice kept across scenario switches"
    );
}

/// 3.2 (verify-a M1): Opening a session saved with another mic never changes the user's
/// connected mic calibration or CalStore, even across New measurement, refresh, and restart.
#[test]
fn opened_session_calibration_never_changes_my_mic_store() {
    let dir = temp_dir("m1-store");
    let store = dir.join("cal");
    let session_path = dir.join("other_mic.flatfield");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/old_session_2spot.flatfield"),
        &session_path,
    )
    .unwrap();
    let devices = vec![
        dev(
            "front:CARD=PCH,DEV=0",
            "HDA Intel PCH",
            false,
            true,
            false,
            true,
            false,
        ),
        dev(
            "front:CARD=UMIK1,DEV=0",
            "UMIK-1",
            true,
            false,
            false,
            false,
            true,
        ),
    ];
    let rig = Rig::new(0.06, devices);
    let mut h = start_app(&rig, Some(store.clone()), None);
    click_button(&mut h, "New measurement");
    click_button(&mut h, "Next: Connect");

    let mine = CAL_UMIK2.replace("8199999", "7076138");
    h.state_mut().load_cal_bytes("7076138.txt", mine.as_bytes());
    h.run_steps(2);
    let own_line = "Using calibration for UMIK-1 #7076138";
    assert_eq!(h.state().calibration_line().as_deref(), Some(own_line));

    // Open a session recorded with a different microphone (#8199999).
    h.state_mut().open_session(&session_path);
    h.run_steps(2);
    assert_eq!(
        h.state().calibration_line().as_deref(),
        Some(own_line),
        "opening another session must not overwrite connected mic calibration"
    );

    // Start new measurement & refresh devices.
    h.state_mut().start_new_measurement();
    h.run_steps(2);
    refresh_and_wait(&mut h);
    assert_eq!(h.state().calibration_line().as_deref(), Some(own_line));

    // Store on disk must only hold UMIK-1/7076138.
    let umik1_entries: Vec<String> = std::fs::read_dir(store.join("UMIK-1"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(umik1_entries, vec!["7076138".to_string()]);
    drop(h);

    // Fresh app start still loads UMIK-1 #7076138.
    let h2 = start_app(&rig, Some(store), None);
    assert_eq!(h2.state().calibration_line().as_deref(), Some(own_line));
    let _ = std::fs::remove_dir_all(&dir);
}

/// 3.2 (DSP-3): Opening an uncalibrated session never applies the connected mic's
/// calibration, and clearly says the session is uncalibrated.
#[test]
fn uncalibrated_session_opens_uncalibrated_and_says_so() {
    let dir = temp_dir("dsp3-uncal");
    // Build a real .flatfield session with NO calibration file.
    let session_path = dir.join("uncal.flatfield");
    {
        let rig = Rig::new(0.04, dac_and_umik_devices());
        let mut h = start_app(&rig, None, Some(dir.join("sessions")));
        click_button(&mut h, "New measurement");
        click_button(&mut h, "Next: Connect");
        click_button(&mut h, "Next: Level");
        settle_level_good(&mut h);
        click_button(&mut h, "Next: Measure");
        assert!(until(&mut h, 10.0, |s| s.screen() == Screen::Measure
            && !s.is_level_running()));
        click_button(&mut h, "Measure spot 1");
        assert!(until(&mut h, 240.0, |s| !s.is_measuring()));
        let active = h.state().active_session_path().unwrap().to_path_buf();
        h.state_mut().finish_autosave();
        std::fs::copy(&active, &session_path).unwrap();
    }

    // Open cold (no connected mic cal) to get reference 10 kHz value.
    let rig = Rig::new(0.04, dac_and_umik_devices());
    let mut h_cold = start_app(&rig, None, None);
    h_cold.state_mut().open_session(&session_path);
    h_cold.run_steps(2);
    let cold_curve = h_cold.state().overall_curves()[0].curve.clone();
    let idx_10k = cold_curve
        .freqs_hz
        .iter()
        .position(|&f| f >= 10_000.0)
        .unwrap();
    let cold_10k = cold_curve.points[idx_10k].y;

    // Now load a +6 dB calibration on the connected mic and open the SAME session.
    let mut h_hot = start_app(&rig, None, None);
    let cal_plus6 = synthetic_cal("7101234", 6.0);
    h_hot
        .state_mut()
        .load_cal_bytes("7101234.txt", cal_plus6.as_bytes());
    h_hot.run_steps(2);
    h_hot.state_mut().open_session(&session_path);
    h_hot.run_steps(2);
    let hot_curve = h_hot.state().overall_curves()[0].curve.clone();
    let hot_10k = hot_curve.points[idx_10k].y;

    assert!(
        (hot_10k - cold_10k).abs() < 1e-6,
        "connected mic +6 dB cal leaked into uncalibrated session: cold={cold_10k} hot={hot_10k}"
    );
    assert!(
        h_hot.query_by_label_contains("uncalibrated").is_some()
            || h_hot
                .query_by_label_contains("no microphone calibration")
                .is_some(),
        "Review must tell the user an uncalibrated session has no calibration"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// 3.2 (DSP-4): As soon as 0° and 90° files are loaded (in either order), the setup
/// picks its orientation immediately so live curves match reopened curves.
#[test]
fn setup_picks_zero_or_ninety_degree_file_immediately() {
    let dir = temp_dir("dsp4-angle");
    let store = dir.join("cal");
    let rig = Rig::new(0.068, dac_and_umik_devices());
    let cal_0 = synthetic_cal("8101234", 2.0);
    let cal_90 = synthetic_cal("8101234", -4.0);

    // Order A: load 0° first, then 90° on Laptop (wants 0°).
    let mut h = start_app(&rig, Some(store.clone()), None);
    click_button(&mut h, "New measurement");
    click_button(&mut h, "Next: Connect");
    h.state_mut()
        .load_cal_bytes("8101234.txt", cal_0.as_bytes());
    h.step();
    h.state_mut()
        .load_cal_bytes("8101234_90deg.txt", cal_90.as_bytes());
    h.step();

    // Check live calibration via Level -> Measure spot 1 and compare with reopened session.
    h.state_mut().set_session_store(Some(dir.join("s")), None);
    click_button(&mut h, "Next: Level");
    settle_level_good(&mut h);
    click_button(&mut h, "Next: Measure");
    assert!(until(&mut h, 10.0, |s| s.screen() == Screen::Measure
        && !s.is_level_running()));
    click_button(&mut h, "Measure spot 1");
    assert!(until(&mut h, 240.0, |s| !s.is_measuring()));
    let live_curve = h.state().overall_curves()[0].curve.clone();
    let idx_16k = live_curve
        .freqs_hz
        .iter()
        .position(|&f| f >= 16_000.0)
        .unwrap();
    let live_16k = live_curve.points[idx_16k].y;
    let saved = h.state().active_session_path().unwrap().to_path_buf();
    h.state_mut().finish_autosave();

    // Reopen and verify live == reopened (was off by 6 dB before fix!).
    let mut h2 = start_app(&rig, Some(store), None);
    h2.state_mut().open_session(&saved);
    h2.run_steps(2);
    let reopened_16k = h2.state().overall_curves()[0].curve.points[idx_16k].y;
    assert!(
        (live_16k - reopened_16k).abs() < 0.05,
        "live ({live_16k:.3}) and reopened ({reopened_16k:.3}) disagreed at 16 kHz (DSP-4)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// On Level with the DAC and the calibrated UMIK, the test sound playing and settled,
/// "Next: Measure" pressed and the sound still ending.
fn level_ending(rig: &Arc<Rig>) -> Harness<'static, FlatfieldApp> {
    let mut h = start_app(rig, None, None);
    click_button(&mut h, "New measurement");
    click_button(&mut h, "Next: Connect");
    h.state_mut()
        .load_cal_bytes("8199999.txt", CAL_UMIK2.as_bytes());
    h.step();
    click_button(&mut h, "Next: Level");
    rig.stop_lag_ms.store(2_000, Ordering::SeqCst);
    settle_level_good(&mut h);
    click_button(&mut h, "Next: Measure");
    assert!(h.state().is_level_running(), "the sound is still ending");
    h
}

fn let_sound_end(h: &mut Harness<'_, FlatfieldApp>) {
    assert!(until(h, 20.0, |s| !s.is_level_running()));
    h.run_steps(3);
}

/// Every level sound and sweep went to the speakers that were checked, and no sweep played.
fn assert_only_dac_heard(rig: &Rig) {
    let log = rig.log.lock().unwrap();
    assert!(
        log.iter().all(|l| l.0 == "level" && l.1 == "Hi-fi DAC"),
        "{log:?}"
    );
}

#[test]
fn level_reading_belongs_to_what_was_playing() {
    // Another calibration arrives while the sound ends.
    let rig = Rig::new(0.09, dac_and_umik_devices());
    let mut h = level_ending(&rig);
    let other = synthetic_cal("8100001", -3.0);
    h.state_mut()
        .load_cal_bytes("8100001.txt", other.as_bytes());
    let_sound_end(&mut h);
    assert!(
        !h.state().connected().has_valid_level(),
        "wrong calibration"
    );
    assert_eq!(h.state().screen(), Screen::Level);
    assert!(!button_enabled(&h, "Next: Measure"));

    // The reading is over; then the speakers are changed.
    let rig = Rig::new(0.09, dac_and_umik_devices());
    let mut h = level_ending(&rig);
    h.state_mut().set_screen(Screen::Connect);
    let_sound_end(&mut h);
    h.get_by_value("Hi-fi DAC").click();
    h.run_steps(2);
    h.get_all_by_label("HDMI amplifier").next().unwrap().click();
    h.run_steps(2);
    assert_eq!(h.state().connected().output_name(), Some("HDMI amplifier"));
    click_button(&mut h, "Next: Level");
    assert!(
        !button_enabled(&h, "Next: Measure"),
        "the DAC's reading opens Measure on the amplifier"
    );
    assert_only_dac_heard(&rig);
}

/// Labels of the enabled buttons on screen, in order.
fn enabled_buttons(h: &Harness<'_, FlatfieldApp>) -> Vec<String> {
    use egui_kittest::kittest::Queryable as _;
    h.query_all_by_role(egui::Role::Button)
        .filter(|n| !n.accesskit_node().is_disabled())
        .filter_map(|n| n.accesskit_node().label())
        .collect()
}

#[test]
fn every_button_while_the_level_sound_ends_leaves_the_person_where_they_went() {
    let buttons = {
        let rig = Rig::new(0.09, dac_and_umik_devices());
        let h = level_ending(&rig);
        enabled_buttons(&h)
    };
    // The rail's rows are named by their words, open or locked.
    let rail = Screen::ALL.map(|s| s.label().to_owned());
    let labels: Vec<String> = buttons.iter().cloned().chain(rail).collect();
    eprintln!("pressed while the sound ends: {labels:?}");
    assert!(labels.len() > 3, "{labels:?}");
    let mut wrong = Vec::new();
    for (i, label) in labels.iter().enumerate() {
        let rig = Rig::new(0.09, dac_and_umik_devices());
        let mut h = level_ending(&rig);
        if i < buttons.len() {
            click_button(&mut h, label);
        } else {
            // The leftmost such words are the rail's.
            h.get_all_by_label(label)
                .min_by(|a, b| a.rect().left().total_cmp(&b.rect().left()))
                .unwrap()
                .click();
        }
        h.step();
        h.step();
        let went = h.state().screen();
        let_sound_end(&mut h);
        // Stop means stop (N1); else still on Level: they never left, so Next counts.
        let want = if label.starts_with("Stop") || went != Screen::Level {
            went
        } else {
            Screen::Measure
        };
        let now = h.state().screen();
        if now != want {
            wrong.push(format!("{label}: went to {went:?}, ended on {now:?}"));
        }
        assert_only_dac_heard(&rig);
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    // Esc while it ends is Stop too: it stays on Level and records nothing (N1).
    let rig = Rig::new(0.09, dac_and_umik_devices());
    let mut h = level_ending(&rig);
    h.key_press(egui::Key::Escape);
    h.step();
    let_sound_end(&mut h);
    assert_eq!(h.state().screen(), Screen::Level, "Esc went on to Measure");
}

#[test]
fn leaving_level_and_coming_back_or_starting_over_keeps_nothing() {
    // Away and back before the sound ends.
    let rig = Rig::new(0.09, dac_and_umik_devices());
    let mut h = level_ending(&rig);
    h.state_mut().set_screen(Screen::Connect);
    h.step();
    h.state_mut().set_screen(Screen::Level);
    let_sound_end(&mut h);
    assert_eq!(h.state().screen(), Screen::Level);

    // A new measurement started while the sound ends has no reading.
    let rig = Rig::new(0.09, dac_and_umik_devices());
    let mut h = level_ending(&rig);
    h.state_mut().set_screen(Screen::Home);
    h.step();
    click_button(&mut h, "New measurement");
    let_sound_end(&mut h);
    assert_eq!(h.state().screen(), Screen::Scenario);
    assert!(
        h.state().level_view().is_none(),
        "old reading in the new measurement"
    );
    click_button(&mut h, "Next: Connect");
    click_button(&mut h, "Next: Level");
    assert!(!button_enabled(&h, "Next: Measure"));
    assert_only_dac_heard(&rig);
}

#[test]
fn vanished_speakers_or_mic_end_the_level_sound_at_once() {
    for gone in ["Hi-fi DAC", "front:CARD=UMIK2,DEV=0"] {
        let rig = Rig::new(0.09, dac_and_umik_devices());
        let mut h = start_app(&rig, None, None);
        click_button(&mut h, "New measurement");
        click_button(&mut h, "Next: Connect");
        click_button(&mut h, "Next: Level");
        rig.hold_sound.store(true, Ordering::SeqCst);
        click_button(&mut h, "Start test sound");
        assert!(until(&mut h, 10.0, |_| !rig.log.lock().unwrap().is_empty()));
        rig.set_devices(
            dac_and_umik_devices()
                .into_iter()
                .filter(|d| d.name != gone)
                .collect(),
        );
        h.state().notify_devices_changed();
        assert!(
            until(&mut h, 10.0, |s| !s.is_level_running()),
            "{gone} gone and the sound plays on (still looking: {})",
            h.state().devices_loading()
        );
        h.run_steps(3);
        assert_eq!(h.state().screen(), Screen::Connect);
        assert!(h.state().level_view().is_none());
        assert!(!h.state().connected().has_valid_level());
        let err = h.state().error_message().unwrap().to_owned();
        assert!(err.contains("was disconnected"), "{err}");
    }
}

#[test]
fn vanished_devices_end_a_running_spot_with_one_message_and_keep_finished_spots() {
    for gone in ["Hi-fi DAC", "front:CARD=UMIK2,DEV=0"] {
        let rig = Rig::new(0.09, dac_and_umik_devices());
        let mut h = level_ending(&rig);
        let_sound_end(&mut h);
        assert_eq!(h.state().screen(), Screen::Measure);
        click_button(&mut h, "Measure spot 1");
        // Real solving, not a speed promise: only a hang ends this wait.
        assert!(until(&mut h, 600.0, |s| !s.is_measuring()));
        assert_eq!(
            h.state().measured_spots(),
            1,
            "{:?}",
            h.state().error_message()
        );

        rig.hold_sound.store(true, Ordering::SeqCst);
        let before = rig.sweep_count();
        click_button(&mut h, "Next spot");
        click_button(&mut h, "Measure spot 2");
        assert!(until(&mut h, 20.0, |_| rig.sweep_count() > before));
        let playing = rig.sweep_count();
        rig.set_devices(
            dac_and_umik_devices()
                .into_iter()
                .filter(|d| d.name != gone)
                .collect(),
        );
        h.state().notify_devices_changed();
        h.step();
        assert!(until(&mut h, 10.0, |s| !s.devices_loading()));
        let message = h.state().error_message().map(str::to_owned);
        assert!(
            until(&mut h, 10.0, |s| !s.is_measuring()),
            "{gone} gone and the sweep plays on"
        );
        h.run_steps(3);
        assert!(message.is_some());
        assert_eq!(h.state().error_message().map(str::to_owned), message);
        assert_eq!(h.state().measured_spots(), 1);
        assert!(h.state().spot_status().is_none());
        assert_eq!(rig.sweep_count(), playing, "another sweep started");
    }
}
