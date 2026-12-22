//! Real-hardware checks on the owner's laptop with his UMIK-2 plugged in.
//! Capture only: nothing is ever played (play paths record the mic instead).
//!
//! Run: `cargo test -p flatfield-app --test real_device -- --ignored --nocapture --test-threads=1`

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::{FlatfieldApp, Screen, level_request};
use flatfield_audio::{
    AudioError, Backend, Capture, CpalBackend, DeviceInfo, Exclusive, LoopStreamRequest,
    PlayRecordRequest, RecordRequest, Result, run_level,
};
use flatfield_cal::Calibration;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const CAL: &str = include_str!("fixtures/umik2_8199999.txt");

/// The real cpal backend with every output path replaced by mic capture of
/// the same length, so the device-open pattern is real and the speakers stay
/// silent.
struct CaptureOnly(CpalBackend);

impl Backend for CaptureOnly {
    fn checks_mic_volume(&self, i: &str) -> bool {
        self.0.checks_mic_volume(i)
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        self.0.devices()
    }

    fn record(&self, input: &str, req: RecordRequest) -> Result<Capture> {
        self.0.record(input, req)
    }

    fn play_record(&self, _o: &str, input: &str, req: PlayRecordRequest) -> Result<Capture> {
        let n = req.pre_roll_samples + req.stimulus.len() + req.tail_samples;
        let mut rec =
            RecordRequest::seconds(n as f64 / f64::from(req.sample_rate), req.sample_rate);
        rec.stop = req.stop.clone();
        let mut cap = self.0.record(input, rec)?;
        cap.playback_start = req.pre_roll_samples;
        Ok(cap)
    }

    fn play_loop(
        &self,
        _o: &str,
        input: &str,
        req: LoopStreamRequest,
        on_chunk: &mut dyn FnMut(&[f64]),
    ) -> Result<()> {
        let mut rec = RecordRequest::seconds(0.5, req.sample_rate);
        rec.stop = req.stop.clone();
        let cap = self.0.record(input, rec)?;
        on_chunk(&cap.samples);
        Ok(())
    }
}

fn umik(devs: &[DeviceInfo]) -> String {
    devs.iter()
        .find(|d| d.is_measurement_mic)
        .expect("UMIK plugged in")
        .name
        .clone()
}

const FRAME_CAP: usize = 2_000_000;

fn step_until(h: &mut Harness<'_, FlatfieldApp>, cond: impl Fn(&FlatfieldApp) -> bool) {
    for _ in 0..FRAME_CAP {
        h.step();
        if cond(h.state()) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("condition never held");
}

fn click(h: &mut Harness<'_, FlatfieldApp>, label: &str, button: bool) {
    let node = h
        .get_all_by_label(label)
        .find(|n| !button || n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("{label}"));
    node.click();
    h.step();
    h.step();
}

/// The owner's exact path: Devices, load cal, Level start (noise check),
/// back to Devices, Level start again. Neither "too loud" nor "not
/// available" may appear.
#[test]
#[ignore = "needs the owner's UMIK-2 plugged in"]
fn owner_path_on_real_umik() {
    let backend: Arc<dyn Backend> = Arc::new(CaptureOnly(CpalBackend::new()));
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| FlatfieldApp::new(cc, backend, false));
    step_until(&mut h, |s| !s.devices_loading());
    click(&mut h, "New measurement", true);
    click(&mut h, "Next: Connect", true);
    h.state_mut().load_cal_bytes("8199999.txt", CAL.as_bytes());
    h.step();
    assert!(h.query_by_label_contains("CARD=").is_none());
    for round in 0..2 {
        if round == 0 {
            click(&mut h, "Next: Level", true);
        } else {
            click(&mut h, "Level", false);
        }
        assert_eq!(h.state().screen(), Screen::Level);
        let start = if round == 0 {
            "Start test sound"
        } else {
            "Start again"
        };
        click(&mut h, start, true);
        step_until(&mut h, |s| !s.is_level_running());
        h.step();
        let st = h.state();
        assert_eq!(st.error_message(), None, "round {round}");
        let v = st.level_view().expect("noise reading");
        eprintln!(
            "round {round}: noise per band {:?}",
            v.bands
                .iter()
                .zip(&v.noise_spl)
                .map(|(f, n)| format!("{f:.0} Hz {n:.1} dB"))
                .collect::<Vec<_>>()
        );
        // Nothing plays here, so the live judge has no signal to read; what
        // the person must not see is "the room is too loud".
        assert!(v.assessment.is_some());
        assert!(h.query_by_label_contains("— fine (limit").is_some());
        assert!(
            h.query_by_label_contains("too loud").is_none(),
            "round {round}"
        );
        assert!(h.query_by_label_contains("isn't answering").is_none());
        // Owner step 3: back to Devices; the list keeps itself current.
        click(&mut h, "Connect", false);
        h.state_mut().notify_devices_changed();
        step_until(&mut h, |s| !s.devices_loading());
    }
}

/// 20 mixed rounds of Level noise capture, Measure capture and device
/// refresh, with a refresh racing each capture from another thread, through
/// the app's `Exclusive` wrapper. Zero device errors allowed.
#[test]
#[ignore = "needs the owner's UMIK-2 plugged in"]
fn stress_mixed_opens_never_busy() {
    let be: Arc<dyn Backend> = Arc::new(Exclusive::new(Arc::new(CaptureOnly(CpalBackend::new()))));
    let mic = umik(&be.devices().unwrap());
    let cal = Calibration::parse(CAL).unwrap();
    let errors = Arc::new(AtomicUsize::new(0));
    for k in 0..20 {
        let racer = {
            let be = Arc::clone(&be);
            let errors = Arc::clone(&errors);
            std::thread::spawn(move || {
                if let Err(e) = be.devices() {
                    eprintln!("refresh error: {e}");
                    errors.fetch_add(1, Ordering::SeqCst);
                }
            })
        };
        let res: std::result::Result<(), AudioError> = match k % 3 {
            0 => {
                let mut req = level_request("default".into(), mic.clone(), 0, Some(&cal));
                req.max_updates = Some(1);
                run_level(&*be, req, &mut |_| {}).map(|_| ())
            }
            1 => be
                .play_record(
                    "default",
                    &mic,
                    PlayRecordRequest::new(vec![0.0; 24_000], 48_000),
                )
                .map(|_| ()),
            _ => be
                .devices()
                .map(|d| assert!(d.iter().any(|x| x.name == mic))),
        };
        if let Err(e) = res {
            eprintln!("round {k}: {e}");
            errors.fetch_add(1, Ordering::SeqCst);
        }
        racer.join().unwrap();
    }
    assert_eq!(errors.load(Ordering::SeqCst), 0);
}

/// The same race WITHOUT the wrapper: how the bug looked before.
#[test]
#[ignore = "needs the owner's UMIK-2 plugged in; shows the old failure"]
fn unserialized_race_shows_the_old_failure() {
    let be: Arc<dyn Backend> = Arc::new(CaptureOnly(CpalBackend::new()));
    let mic = umik(&be.devices().unwrap());
    let mut errors = 0;
    for _ in 0..10 {
        let racer = {
            let be = Arc::clone(&be);
            std::thread::spawn(move || be.devices().map(|d| d.len()))
        };
        if let Err(e) = be.record(&mic, RecordRequest::seconds(0.6, 48_000)) {
            eprintln!("record: {e}");
            errors += 1;
        }
        if let Ok(Ok(n)) = racer.join() {
            eprintln!("refresh saw {n} devices");
        }
    }
    eprintln!("unserialized errors: {errors}/10");
}

/// The new Connect step on the real devices, silent (capture-only backend):
/// plain names, the UMIK-2 picked by itself, its calibration stored and
/// loaded again by a fresh app, Next: Level enabled.
#[test]
#[ignore = "needs the owner's UMIK-2 plugged in"]
fn connect_step_on_real_devices() {
    let store = std::env::temp_dir().join(format!("flatfield-real-cal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&store);
    let make = |store: std::path::PathBuf| {
        let backend: Arc<dyn Backend> = Arc::new(CaptureOnly(CpalBackend::new()));
        let mut h = Harness::builder()
            .with_size(Vec2::new(1280.0, 800.0))
            .build_eframe(move |cc| {
                let mut a = FlatfieldApp::new(cc, backend, false);
                a.set_cal_store(Some(flatfield_app::CalStore::at(store)));
                a
            });
        step_until(&mut h, |s| !s.devices_loading());
        click(&mut h, "Next: Connect", true);
        assert_eq!(h.state().screen(), Screen::Connect);
        h
    };
    let mut h = make(store.clone());
    assert!(h.query_by_label_contains("CARD=").is_none());
    assert!(h.query_by_value("UMIK-2 measurement microphone").is_some());
    eprintln!(
        "speakers picked: {:?}; EasyEffects line shown: {}",
        h.query_by_value("Built-in speakers").is_some(),
        h.query_by_label_contains("EasyEffects is on").is_some()
    );
    h.state_mut().load_cal_bytes("8199999.txt", CAL.as_bytes());
    h.step();
    let line = "Using calibration for UMIK-2 #8199999";
    assert!(h.query_by_label(line).is_some());
    drop(h);
    let mut h = make(store.clone());
    assert_eq!(h.state().calibration_line().as_deref(), Some(line));
    eprintln!("fresh app: {line}");
    click(&mut h, "Next: Level", true);
    assert_eq!(h.state().screen(), Screen::Level);
    assert_eq!(h.state().error_message(), None);
    let _ = std::fs::remove_dir_all(&store);
}
