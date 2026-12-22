//! The calibration is remembered per mic: loading a file keeps a copy in
//! Flatfield's store; a new app with the same mic model loads it by itself and
//! says so, even after the original file is deleted.

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::{CalStore, FlatfieldApp, Screen};
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, PlayRecordRequest, RecordRequest, Result,
    StreamConfigDesc,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const CAL: &str = include_str!("../fixtures/umik2_8107550.txt");

/// This laptop's speakers and the owner's UMIK-2 (fake audio).
struct WithUmik2(FakeBackend);

impl Backend for WithUmik2 {
    fn checks_mic_volume(&self, i: &str) -> bool {
        self.0.checks_mic_volume(i)
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        let mut d = self.0.devices()?;
        d.retain(|x| x.is_output);
        d.push(DeviceInfo {
            name: "front:CARD=UMIK2,DEV=0".into(),
            is_input: true,
            is_output: false,
            is_default_input: false,
            is_default_output: false,
            is_measurement_mic: true,
            default_input_config: Some(StreamConfigDesc {
                channels: 2,
                sample_rate: 48_000,
                sample_format: "I32".into(),
            }),
            default_output_config: None,
            supported_sample_rates: vec![48_000],
            max_channels: 2,
            card_desc: Some("UMIK-2".into()),
        });
        Ok(d)
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        self.0.play_record(o, i, req)
    }
    fn record(&self, i: &str, req: RecordRequest) -> Result<Capture> {
        self.0.record(i, req)
    }
}

/// A dropped file read from disk when the app asks for its bytes.
#[derive(Debug)]
struct DiskFile(PathBuf);

impl egui::DroppedFile for DiskFile {
    fn path(&self) -> &Path {
        &self.0
    }
    fn bytes(&self) -> std::result::Result<Vec<u8>, String> {
        std::fs::read(&self.0).map_err(|e| e.to_string())
    }
}

fn app(store: &Path) -> Harness<'static, FlatfieldApp> {
    let store = store.to_path_buf();
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(
                cc,
                Arc::new(WithUmik2(FakeBackend::delay_gain(0, 0.1))),
                true,
            );
            a.set_cal_store(Some(CalStore::at(store)));
            a
        });
    for _ in 0..2_000_000 {
        h.step();
        if !h.state().devices_loading() {
            break;
        }
        std::thread::yield_now();
    }
    for label in ["New measurement", "Next: Connect"] {
        h.get_all_by_label(label)
            .find(|n| n.accesskit_node().role() == egui::Role::Button)
            .unwrap_or_else(|| panic!("no button {label:?}"))
            .click();
        h.run_steps(2);
    }
    assert_eq!(h.state().screen(), Screen::Connect);
    h
}

#[test]
fn calibration_is_remembered_per_mic() {
    let root = std::env::temp_dir().join(format!("flatfield-calstore-app-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = root.join("store");
    let downloads = root.join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    let original = downloads.join("8107550.txt");
    std::fs::write(&original, CAL).unwrap();

    // First run: no calibration yet; drop the file from miniDSP.
    let mut h = app(&store);
    assert_eq!(h.state().calibration_line(), None);
    assert!(h.query_by_label("Load calibration file…").is_some());
    h.input_mut()
        .dropped_files
        .push(Arc::new(DiskFile(original.clone())));
    h.run_steps(2);
    let line = "Using calibration for UMIK-2 #8107550";
    assert_eq!(h.state().calibration_line().as_deref(), Some(line));
    assert!(h.query_by_label(line).is_some());
    assert!(h.query_by_label("Change").is_some());
    let copy = store.join("UMIK-2").join("8107550").join("cal-0deg.txt");
    assert_eq!(std::fs::read_to_string(&copy).unwrap(), CAL, "stored copy");
    drop(h);

    // The original is gone; a new app with the same mic loads the copy.
    std::fs::remove_file(&original).unwrap();
    let h = app(&store);
    assert_eq!(h.state().calibration_line().as_deref(), Some(line));
    assert!(h.query_by_label(line).is_some());
    assert!(
        h.query_by_label("Found your UMIK-2 — calibration loaded. Next: Level.")
            .is_some()
    );

    // A second calibration for the same model: the last used one loads, and
    // the line still says which.
    let other = CAL.replace("8107550", "8100001");
    let mut h = h;
    h.state_mut()
        .load_cal_bytes("8100001.txt", other.as_bytes());
    h.step();
    assert!(
        h.query_by_label("Using calibration for UMIK-2 #8100001")
            .is_some()
    );
    drop(h);
    let h = app(&store);
    assert_eq!(
        h.state().calibration_line().as_deref(),
        Some("Using calibration for UMIK-2 #8100001")
    );
    let _ = std::fs::remove_dir_all(&root);
}
