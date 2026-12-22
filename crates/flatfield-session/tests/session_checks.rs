//! Acceptance and regression checks for `flatfield-session` (SPEC §4, §5.1–§5.3, §5.5).

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use flatfield_dsp::sim::SimSystem;
use flatfield_dsp::sweep::{Sweep, SweepParams};
use flatfield_dsp::timing::{RefParams, StimulusPlan};
use flatfield_session::{
    AutosaveSession, CURRENT_SCHEMA_VERSION, CalibrationCopy, CalibrationFile,
    CalibrationOrientation, CaptureEntry, CaptureKind, ChannelLayout, DeviceRecord, I24_MAX,
    I24_MIN, I24_SCALE, LevelRecord, Manifest, RecentSessions, ScenarioKind, Session,
    SessionCapture, SessionDevices, SessionError, SpotSpec, StimulusParams, SupportExportOptions,
    TimingObservation, capture_filename, decode_flac_24bit, encode_flac_24bit, f32_to_i24,
    i24_to_f32, work_dir_for,
};
use serde_json::json;
use zip::ZipArchive;
use zip::write::SimpleFileOptions;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "flatfield-session-test-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp test dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sample_stimulus(fs: f64) -> StimulusParams {
    let mut sweep = SweepParams::laptop(fs);
    sweep.amplitude = 0.25;
    let mut r = RefParams::default_at(fs);
    r.amplitude = 0.25;
    StimulusParams::standard(sweep, r, 1.5, -12.04, -10.0)
}

/// Deterministic sequence of exact 24-bit `f32` samples (`k / 2^23`, `k` in `[-2^23, 2^23 - 1]`).
fn exact_24bit_samples(seed: u64, count: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(count);
    let edge_ints = [
        I24_MIN,
        I24_MIN + 1,
        -1_000_000,
        -1,
        0,
        1,
        1_000_000,
        I24_MAX - 1,
        I24_MAX,
    ];
    for &k in edge_ints.iter().take(count) {
        out.push((k as f64 / I24_SCALE) as f32);
    }
    let mut s = seed ^ 0x9E37_79B9_7F4A_7C15;
    while out.len() < count {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        // Map uniformly onto [-8_388_608, 8_388_607].
        let raw = ((s >> 40) as i32) - (1 << 23);
        let k = raw.clamp(I24_MIN, I24_MAX);
        out.push((k as f64 / I24_SCALE) as f32);
    }
    out
}

fn assert_samples_bit_exact(got: &[f32], want: &[f32], label: &str) {
    assert_eq!(got.len(), want.len(), "{label}: sample length mismatch");
    for (i, (&g, &w)) in got.iter().zip(want).enumerate() {
        assert_eq!(
            g.to_bits(),
            w.to_bits(),
            "{label}: sample {i} not bit-exact: got {g} ({:#010x}) != want {w} ({:#010x})",
            g.to_bits(),
            w.to_bits()
        );
    }
}

fn zip_entry_names(path: &Path) -> Vec<String> {
    let f = File::open(path).expect("open zip file");
    let archive = ZipArchive::new(f).expect("read zip header");
    let mut names: Vec<String> = archive
        .file_names()
        .map(|r| r.expect("valid zip entry name").into_owned())
        .collect();
    names.sort();
    names
}

fn rich_manifest() -> Manifest {
    let mut m = Manifest::new(ScenarioKind::Laptop, ChannelLayout::stereo());
    m.created_at = "2026-12-02T11:00:00Z".to_string();
    m.updated_at = "2026-12-02T11:05:00Z".to_string();
    m.devices = SessionDevices {
        output: Some(DeviceRecord {
            plain_name: Some("Built-in speakers".to_string()),
            technical_id: Some("pipewire:NODE=alsa_output.pci-0001_00_1f.3".to_string()),
            actual_sample_rate_hz: 48_000,
            channels: Some(2),
        }),
        input: Some(DeviceRecord {
            plain_name: Some("UMIK-2 measurement microphone".to_string()),
            technical_id: Some("pipewire:NODE=alsa_input.usb-miniDSP_UMIK-2".to_string()),
            actual_sample_rate_hz: 48_000,
            channels: Some(1),
        }),
        host_model_id: Some("Framework Laptop 16".to_string()),
    };
    m.level = Some(LevelRecord {
        digital_dbfs: -11.0,
        target_spl: 70.0,
        measured_spl: Some(70.4),
        band_centers_hz: vec![63.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0],
        noise_floor_spl: vec![41.0, 38.5, 36.0, 34.2, 33.0, 31.8, 30.5, 29.9],
    });
    m.spots = vec![
        SpotSpec {
            index: 1,
            label: "mic at your left ear".to_string(),
            seat: None,
            weight: 1.0,
            offset_cm: Some([0.0, 0.0, 0.0]),
        },
        SpotSpec {
            index: 3,
            label: "mic at your left ear, 10 cm back".to_string(),
            seat: None,
            weight: 1.0,
            offset_cm: Some([0.0, -10.0, 0.0]),
        },
    ];
    m.notes = "Desk clear, lid at normal angle.".to_string();
    m
}

#[test]
fn a_failed_second_take_keeps_the_whole_previous_run() {
    let dir = TempDir::new("retake");
    let path = dir.path().join("retake.flatfield");
    let mut auto = AutosaveSession::create(&path, rich_manifest()).unwrap();
    let takes = |level| {
        (1..=2)
            .map(|n| {
                let entry =
                    CaptureEntry::sweep(1, "Left", vec![0], n, 48_000, sample_stimulus(48_000.0));
                (entry, vec![level; 4096])
            })
            .collect::<Vec<_>>()
    };
    auto.replace_spot_captures(1, takes(0.25)).unwrap();
    let previous = auto.session().captures.clone();
    let mut retake = takes(0.5);
    retake[1].1.clear(); // Force an encoding failure after the first file was saved.
    assert!(auto.replace_spot_captures(1, retake).is_err());
    assert_eq!(auto.session().captures, previous);
    let recovered = Session::open(&path).unwrap().session;
    assert_eq!(
        recovered
            .captures
            .iter()
            .map(|c| c.samples[0])
            .collect::<Vec<_>>(),
        [0.25, 0.25]
    );
    assert_eq!(recovered.captures, previous);
}

#[test]
fn interrupted_sweeps_survive_a_crash_until_the_spot_is_measured_again() {
    let dir = TempDir::new("partial");
    let path = dir.path().join("partial.flatfield");
    let mut auto = AutosaveSession::create(&path, rich_manifest()).unwrap();
    let entry = CaptureEntry::sweep(1, "Left", vec![0], 1, 48_000, sample_stimulus(48_000.0));
    let mut cap = SessionCapture::new(entry.clone(), vec![0.25; 128]);
    cap.entry.output_sample_rate_hz = 44_100;
    auto.stage_sweep(&mut cap, true).unwrap();
    drop(auto); // The app stops before the spot finishes.
    let (mut auto, interrupted) = AutosaveSession::resume(&path).unwrap();
    assert_eq!(
        auto.session()
            .manifest
            .devices
            .output
            .as_ref()
            .unwrap()
            .actual_sample_rate_hz,
        44_100
    );
    assert!(
        interrupted
            .recovery_notice
            .unwrap()
            .contains("Spot 1 was interrupted")
    );
    assert!(interrupted.session.captures.is_empty());
    assert_eq!(interrupted.session.manifest.unfinished, [cap.entry.clone()]);
    let bytes = fs::read(auto.capture_path(&cap.entry.file)).unwrap();
    assert_eq!(decode_flac_24bit(&bytes).unwrap().1, cap.samples);
    let mut retry = SessionCapture::new(entry, vec![0.5; 128]);
    auto.stage_sweep(&mut retry, true).unwrap();
    assert_ne!(retry.entry.file, cap.entry.file);
    auto.complete_spot(1, vec![retry.clone()], json!({"bass_db": 2}), Some(0.5))
        .unwrap();
    auto.finish().unwrap();
    assert!(!work_dir_for(&path).exists());
    let saved = Session::open(&path).unwrap();
    assert!(saved.recovery_notice.is_none());
    assert!(saved.session.manifest.unfinished.is_empty());
    assert_eq!(saved.session.captures, [retry]);
    assert_eq!(saved.session.decisions, json!({"bass_db": 2}));
}

#[test]
fn creating_or_resuming_cannot_steal_a_work_folder() {
    let dir = TempDir::new("lock");
    let path = dir.path().join("busy.flatfield");
    let auto = AutosaveSession::create(&path, rich_manifest()).unwrap();
    assert!(Session::open(&path).is_ok(), "read-only access");
    assert!(AutosaveSession::resume(&path).is_err(), "second writer");
    assert!(AutosaveSession::create(&path, rich_manifest()).is_err());
    drop(auto);
    let (auto, _) = AutosaveSession::resume(&path).unwrap();
    auto.finish().unwrap();
    assert!(AutosaveSession::create(&path, rich_manifest()).is_err());
    let (writer, _) = AutosaveSession::resume(&path).unwrap();
    assert!(AutosaveSession::resume(&path).is_err());
    drop(writer);
}

#[test]
fn simultaneous_creates_and_resumes_have_one_writer() {
    let dir = TempDir::new("race");
    let path = dir.path().join("same-minute.flatfield");
    for existing in [false, true] {
        let start = std::sync::Barrier::new(2);
        let open = || {
            start.wait();
            if existing {
                AutosaveSession::resume(&path).map(|p| p.0)
            } else {
                AutosaveSession::create(&path, rich_manifest())
            }
        };
        let (a, b) = std::thread::scope(|s| {
            let writer = s.spawn(open);
            let other = open();
            (writer.join().unwrap(), other)
        });
        assert_ne!(a.is_ok(), b.is_ok());
        let mut writer = a.or(b).unwrap();
        if !existing {
            writer.set_decisions(json!({"bass_db": 3.0})).unwrap();
        }
        assert_eq!(writer.session().decisions, json!({"bass_db": 3.0}));
        writer.finish().unwrap();
    }
    assert_eq!(
        Session::open(path).unwrap().session.decisions,
        json!({"bass_db": 3.0})
    );
}

#[test]
fn resuming_legacy_work_installs_settings_before_upgrading_its_manifest() {
    let dir = TempDir::new("v1-work");
    let path = dir.path().join("legacy.flatfield");
    let work = work_dir_for(&path);
    let mut legacy = rich_manifest();
    legacy.schema_version = 1;
    fs::create_dir(&work).unwrap();
    fs::write(
        work.join("manifest.json"),
        serde_json::to_vec(&legacy).unwrap(),
    )
    .unwrap();
    let (mut writer, _) = AutosaveSession::resume(&path).unwrap();
    writer.update_manifest(|m| m.notes.clear()).unwrap();
    drop(writer);
    let recovered = Session::open(&path).unwrap().session;
    assert_eq!(recovered.manifest.schema_version, CURRENT_SCHEMA_VERSION);
    assert_eq!(recovered.decisions, json!({}));
}

#[test]
fn damaged_or_missing_settings_do_not_silently_reset() {
    let dir = TempDir::new("settings");
    let path = dir.path().join("settings.flatfield");
    drop(AutosaveSession::create(&path, rich_manifest()).unwrap());
    let file = work_dir_for(&path).join("decisions.json");
    for invalid in [r#"{"bass_db":NaN}"#, "null", "[]"] {
        fs::write(&file, invalid).unwrap();
        let err = Session::open(&path).unwrap_err();
        assert!(err.plain_message().contains("settings"));
        assert!(AutosaveSession::resume(&path).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), invalid);
    }
    fs::remove_file(&file).unwrap();
    assert!(
        Session::open(&path)
            .unwrap_err()
            .plain_message()
            .contains("settings")
    );
    fs::write(&file, "{}").unwrap();
    assert_eq!(Session::open(&path).unwrap().session.decisions, json!({}));
}

#[test]
fn unreadable_spot_and_stimulus_sizes_are_rejected_before_analysis() {
    let dir = TempDir::new("sizes");
    let path = dir.path().join("sizes.flatfield");
    let entry = CaptureEntry::sweep(1, "Left", vec![0], 1, 48_000, sample_stimulus(48_000.0));
    let mut session = Session::new(rich_manifest());
    session.push_capture(SessionCapture::new(entry, vec![0.25; 4096]));
    for index in [0, 2, 50_000_000] {
        session.captures[0].entry.spot_index = Some(index);
        session.save(&path).unwrap();
        assert!(
            Session::open(&path).is_err(),
            "spot {index} outside the saved plan"
        );
    }
    session.manifest.spots.clear(); // Unplanned legacy session.
    for index in [999, 1_000] {
        session.captures[0].entry.spot_index = Some(index);
        session.save(&path).unwrap();
        assert_eq!(Session::open(&path).is_ok(), index == 999);
    }
    session.captures[0].entry.spot_index = Some(1);
    session.captures[0]
        .entry
        .stimulus
        .as_mut()
        .unwrap()
        .sweep
        .len_samples = usize::MAX;
    session.save(&path).unwrap();
    assert!(Session::open(&path).is_err());
}

#[test]
fn bounded_metadata_in_work_folders_and_archives() {
    let dir = TempDir::new("metadata");
    let path = dir.path().join("oversized.flatfield");
    let mut session = Session::new(rich_manifest());
    session.decisions = json!({"comment": "X".repeat(16 * 1024 * 1024)});
    session.save(&path).unwrap();
    assert!(Session::open(&path).is_err());
    let work = work_dir_for(&path);
    fs::create_dir(&work).unwrap();
    fs::write(
        work.join("manifest.json"),
        serde_json::to_vec(&session.manifest).unwrap(),
    )
    .unwrap();
    fs::write(
        work.join("decisions.json"),
        serde_json::to_vec(&session.decisions).unwrap(),
    )
    .unwrap();
    assert!(Session::open(&path).is_err());
}

#[test]
fn refusing_an_oversized_recording_never_deletes_it_during_recovery() {
    let dir = TempDir::new("oversized-work");
    let path = dir.path().join("test.flatfield");
    let mut auto = AutosaveSession::create(&path, rich_manifest()).unwrap();
    let file = auto
        .record_capture(CaptureEntry::noise_floor(None, 1, 48_000), &[0.25; 128])
        .unwrap();
    drop(auto);
    let mut bytes = fs::read(&file).unwrap();
    bytes[22..26].copy_from_slice(&(60_u32 * 48_000 + 1).to_be_bytes());
    fs::write(&file, &bytes).unwrap();
    assert!(AutosaveSession::resume(&path).is_err());
    assert_eq!(fs::read(&file).unwrap(), bytes);
    let too_big = (80 << 20) + 1;
    File::create(&file).unwrap().set_len(too_big).unwrap();
    assert!(AutosaveSession::resume(&path).is_err());
    assert_eq!(file.metadata().unwrap().len(), too_big);
}

#[test]
fn a_failed_archive_save_removes_the_temporary_file() {
    let dir = TempDir::new("temporary");
    let path = dir.path().join("failed.flatfield");
    let mut session = Session::new(rich_manifest());
    session.push_capture(SessionCapture::new(
        CaptureEntry::noise_floor(None, 1, 48_000),
        vec![],
    ));
    assert!(session.save(&path).is_err());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// Review 5.1-F1: a temporary file a crash left behind never blocks a later
/// save, and saves of one file at once never collide.
#[test]
fn leftover_temporary_files_and_simultaneous_saves_do_not_block_saving() {
    let dir = TempDir::new("leftover");
    let path = dir.path().join("s.flatfield");
    let mut session = Session::new(rich_manifest());
    session.save(&path).unwrap();
    let recents = RecentSessions::at(dir.path().join("recent.json"));
    recents.record(&path, &session).unwrap();
    for name in ["s.flatfield.tmp", "s.flatfield.7-0.tmp", "recent.json.tmp"] {
        fs::write(dir.path().join(name), b"cut short").unwrap();
    }
    session.decisions = json!({"rev": 2});
    session.save(&path).unwrap();
    recents.record(&path, &session).unwrap();
    let mut names: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, ["recent.json", "s.flatfield"], "leftovers cleared");
    std::thread::scope(|s| {
        for rev in 0..8 {
            let (mut copy, path) = (session.clone(), &path);
            copy.decisions = json!({ "rev": rev });
            s.spawn(move || copy.save(path).unwrap());
        }
    });
    let saved = Session::open(&path).unwrap().session;
    assert!(saved.decisions["rev"].as_u64().unwrap() < 8);
}

fn cal(serial: &str, db: f64, ninety: bool) -> CalibrationCopy {
    let file = |deg: u32| CalibrationFile {
        original_name: format!("{serial}_{deg}.txt"),
        raw_text: format!(
            "\"SERNO: {serial}\"\n20 {db}\n20000 {}\n",
            db + f64::from(deg)
        ),
    };
    CalibrationCopy {
        mic_model: "UMIK-2".into(),
        serial: Some(serial.into()),
        active_orientation: CalibrationOrientation::ZeroDeg,
        zero_deg: Some(file(0)),
        ninety_deg: ninety.then(|| file(90)),
    }
}

/// Review 5.1-F2: a new microphone never keeps the old one's 90° file, and
/// removing the calibration removes its files.
#[test]
fn a_replaced_calibration_keeps_nothing_of_the_old_microphone() {
    let dir = TempDir::new("calswap");
    let path = dir.path().join("cal.flatfield");
    let mut auto = AutosaveSession::create(&path, rich_manifest()).unwrap();
    auto.set_calibration(Some(cal("8100001", 1.0, true)))
        .unwrap();
    let b = cal("8199999", -2.0, false);
    auto.set_calibration(Some(b.clone())).unwrap();
    assert_eq!(Session::open(&path).unwrap().session.calibration, Some(b));
    auto.set_calibration(None).unwrap();
    assert_eq!(Session::open(&path).unwrap().session.calibration, None);
    let cal_dir = work_dir_for(&path).join("calibration");
    assert_eq!(fs::read_dir(cal_dir).unwrap().count(), 0);
}

/// Review 5.1-F3: a stopped repeat of a finished spot never keeps the rest of
/// the work from being packed, and its sweeps leave no files behind.
#[test]
fn a_stopped_repeat_never_stops_the_finished_work_from_being_packed() {
    let dir = TempDir::new("stopped-repeat");
    let path = dir.path().join("r.flatfield");
    let sweep = |spot, v| {
        let e = CaptureEntry::sweep(spot, "Left", vec![0], 1, 48_000, sample_stimulus(48_000.0));
        SessionCapture::new(e, vec![v; 128])
    };
    let mut auto = AutosaveSession::create(&path, rich_manifest()).unwrap();
    let mut first = sweep(1, 0.25);
    auto.stage_sweep(&mut first, true).unwrap();
    auto.complete_spot(1, vec![first.clone()], json!({"rev": 1}), None)
        .unwrap();
    auto.finish().unwrap();
    let (mut auto, _) = AutosaveSession::resume(&path).unwrap();
    let mut stopped = sweep(1, 0.5);
    auto.stage_sweep(&mut stopped, true).unwrap();
    let mut other = sweep(3, 0.75);
    auto.stage_sweep(&mut other, true).unwrap();
    let staged = auto.capture_path(&stopped.entry.file);
    assert!(
        !staged.exists(),
        "a new run clears the stopped one's sweeps"
    );
    auto.complete_spot(3, vec![other.clone()], json!({"rev": 2}), None)
        .unwrap();
    let mut again = sweep(1, 0.5);
    auto.stage_sweep(&mut again, true).unwrap();
    auto.finish().unwrap();
    assert!(!work_dir_for(&path).exists());
    let saved = Session::open(&path).unwrap().session;
    assert_eq!(saved.captures, [first, other]);
    assert_eq!(saved.decisions, json!({"rev": 2}));
}

#[test]
fn an_impossible_recording_length_is_rejected_from_the_header() {
    let mut flac = std::io::Cursor::new(Vec::new());
    encode_flac_24bit(&mut flac, 48_000, &[0.25; 128]).unwrap();
    let mut bytes = flac.into_inner();
    bytes[22..26].copy_from_slice(&(60_u32 * 48_000 + 1).to_be_bytes());
    let error = decode_flac_24bit(&bytes).unwrap_err();
    assert!(error.plain_message().contains("too long"), "{error}");
}

/// Check 1: Save -> open round-trip preserves manifest, decisions, calibration (0° & 90°),
/// readable zip paths, and bit-exact 24-bit `f32` samples.
#[test]
fn round_trip_save_and_open_is_bit_exact_and_preserves_metadata() {
    let dir = TempDir::new("roundtrip");
    let path = dir.path().join("desk-laptop.flatfield");

    let stim = sample_stimulus(48_000.0);
    let mut session = Session::new(rich_manifest());

    // Both 0° (with UTF-8 BOM + CRLF) and 90° calibration files preserved byte-identically.
    let cal_0 = "\u{feff}\"Sens Factor =-10.75dB, AGain =18dB, SERNO: 8199999\"\r\n20\t0.15\r\n20000\t-0.85\r\n";
    let cal_90 = "\"Sens Factor =-10.75dB, AGain =18dB, SERNO: 8199999\"\n20 0.10\n20000 1.45\n";
    session.set_calibration(Some(CalibrationCopy {
        mic_model: "UMIK-2".to_string(),
        serial: Some("8199999".to_string()),
        active_orientation: CalibrationOrientation::ZeroDeg,
        zero_deg: Some(CalibrationFile {
            original_name: "8199999.txt".to_string(),
            raw_text: cal_0.to_string(),
        }),
        ninety_deg: Some(CalibrationFile {
            original_name: "8199999_90deg.txt".to_string(),
            raw_text: cal_90.to_string(),
        }),
    }));

    session.decisions = json!({
        "target_preset": "nearfield",
        "bass_db": 1.5,
        "tilt_db_per_oct": -0.6,
        "boost_cap_db": 6.0,
        "upper_limit_hz": 16000.0,
        "latency_budget": "zero_ms",
        "channel_mode": "linked_hf",
        "advanced": { "fdw_cycles": 6.0, "max_filters": 10 }
    });

    // Captures: channel sweep, spoiled channel sweep with reason, together sweep, and noise floor.
    let mut e_left_spoiled = CaptureEntry::sweep(3, "Left", vec![0], 1, 48_000, stim);
    e_left_spoiled.playback_start_sample = 12_000;
    e_left_spoiled.spoiled = true;
    e_left_spoiled.spoiled_reason = Some("noise 18 dB above the other sweeps".to_string());
    e_left_spoiled.timing = Some(TimingObservation {
        ref_arrivals_samples: Some((14_520.25, 354_424.50)),
        drift_ppm: Some(3.4),
        drift_corrected: false,
        latency_s: Some(0.0044),
        arrival_s: Some(0.000_02),
        snr_db: Some(31.0),
        peak_dbfs: Some(-14.2),
        clipping: false,
    });

    let mut e_left_kept = CaptureEntry::sweep(3, "Left", vec![0], 2, 48_000, stim);
    e_left_kept.playback_start_sample = 12_000;
    assert_eq!(e_left_kept.file, "spot03-left-take2.flac");

    let e_together = CaptureEntry::sweep(3, "All together", vec![0, 1], 1, 48_000, stim);
    assert_eq!(e_together.file, "spot03-together-take1.flac");
    assert_eq!(e_together.kind, CaptureKind::TogetherSweep);

    let e_noise = CaptureEntry::noise_floor(None, 1, 48_000);
    assert_eq!(e_noise.file, "noise-floor-take1.flac");

    let s1 = exact_24bit_samples(1, 9_000);
    let s2 = exact_24bit_samples(2, 12_345);
    let s3 = exact_24bit_samples(3, 8_192);
    let s4 = exact_24bit_samples(4, 4_096);

    session.push_capture(SessionCapture::new(e_left_spoiled, s1.clone()));
    session.push_capture(SessionCapture::new(e_left_kept, s2.clone()));
    session.push_capture(SessionCapture::new(e_together, s3.clone()));
    session.push_capture(SessionCapture::new(e_noise, s4.clone()));

    session.save(&path).expect("save .flatfield");

    let names = zip_entry_names(&path);
    println!("zip entries: {names:?}");
    assert!(names.contains(&"manifest.json".to_string()));
    assert!(names.contains(&"decisions.json".to_string()));
    assert!(names.contains(&"calibration/cal-0deg.txt".to_string()));
    assert!(names.contains(&"calibration/cal-90deg.txt".to_string()));
    assert!(names.contains(&"captures/spot03-left-take1.flac".to_string()));
    assert!(names.contains(&"captures/spot03-left-take2.flac".to_string()));
    assert!(names.contains(&"captures/spot03-together-take1.flac".to_string()));
    assert!(names.contains(&"captures/noise-floor-take1.flac".to_string()));
    assert!(
        !names.iter().any(|n| n.contains("stimulus")),
        "stimulus audio must never be stored in the archive"
    );

    let opened = Session::open(&path).expect("open .flatfield");
    assert_eq!(opened.recovery_notice, None);
    assert_eq!(opened.session.manifest, session.manifest);
    assert_eq!(opened.session.decisions, session.decisions);
    assert_eq!(opened.session.calibration, session.calibration);
    assert_samples_bit_exact(&opened.session.captures[0].samples, &s1, "capture 0");
    assert_samples_bit_exact(&opened.session.captures[1].samples, &s2, "capture 1");
    assert_samples_bit_exact(&opened.session.captures[2].samples, &s3, "capture 2");
    assert_samples_bit_exact(&opened.session.captures[3].samples, &s4, "capture 3");
    // Stored SweepSpec regenerates the exact same sweep samples bit-for-bit.
    let orig_sweep = Sweep::new(SweepParams::from(stim.sweep));
    let roundtrip_sweep = Sweep::new(SweepParams::from(
        opened.session.manifest.captures[1].stimulus.unwrap().sweep,
    ));
    assert!(
        orig_sweep
            .signal
            .iter()
            .zip(&roundtrip_sweep.signal)
            .all(|(a, b)| a.to_bits() == b.to_bits())
    );
}

/// Check 1b: Documented quantization behavior for `f32` values outside the `k / 2^23` grid.
#[test]
fn quantization_outside_exact_24bit_grid_rounds_and_clamps() {
    assert_eq!(f32_to_i24(1.0), I24_MAX);
    assert_eq!(f32_to_i24(1.5), I24_MAX);
    assert_eq!(f32_to_i24(f32::INFINITY), I24_MAX);
    assert_eq!(f32_to_i24(-1.0), I24_MIN);
    assert_eq!(f32_to_i24(-2.0), I24_MIN);
    assert_eq!(f32_to_i24(f32::NEG_INFINITY), I24_MIN);
    assert_eq!(f32_to_i24(f32::NAN), 0);
    assert_eq!(
        i24_to_f32(f32_to_i24(-0.0_f32)).to_bits(),
        0.0_f32.to_bits()
    );

    // Sub-LSB values round to nearest multiple of 2^-23.
    let lsb = (1.0 / I24_SCALE) as f32;
    assert_eq!(f32_to_i24(0.3 * lsb), 0);
    assert_eq!(f32_to_i24(0.6 * lsb), 1);
    assert_eq!(f32_to_i24(-0.6 * lsb), -1);

    let odd_inputs = vec![
        1.0_f32,
        -1.25_f32,
        f32::NAN,
        -0.0_f32,
        0.123_456_78_f32,
        -0.000_000_09_f32,
    ];
    let mut buf = std::io::Cursor::new(Vec::new());
    encode_flac_24bit(&mut buf, 48_000, &odd_inputs).expect("encode odd f32s");
    let (rate, decoded) = decode_flac_24bit(buf.get_ref()).expect("decode odd f32s");
    assert_eq!(rate, 48_000);
    assert_eq!(decoded[0].to_bits(), i24_to_f32(I24_MAX).to_bits());
    assert_eq!(decoded[1].to_bits(), (-1.0_f32).to_bits());
    assert_eq!(decoded[2].to_bits(), 0.0_f32.to_bits());
    assert_eq!(decoded[3].to_bits(), 0.0_f32.to_bits());
    assert!((f64::from(decoded[4]) - f64::from(odd_inputs[4])).abs() <= 0.5 / I24_SCALE);
    assert!((f64::from(decoded[5]) - f64::from(odd_inputs[5])).abs() <= 0.5 / I24_SCALE);
}

/// Check 2: Write 5 captures, simulate a kill mid-write of the 6th (truncate the file),
/// reopen -> exactly 5 captures, plus a plain notice; then resume and finish cleanly.
#[test]
fn crash_mid_write_of_sixth_capture_recovers_five_with_plain_notice() {
    let dir = TempDir::new("crash");
    let session_path = dir.path().join("crash-test.flatfield");
    let stim = sample_stimulus(48_000.0);

    let mut auto =
        AutosaveSession::create(&session_path, rich_manifest()).expect("create autosave");
    let mut expected_five = Vec::new();
    for i in 0..5usize {
        let ch = usize::from(i >= 3);
        let label = if ch == 0 { "Left" } else { "Right" };
        let take = (i % 3) + 1;
        let entry = CaptureEntry::sweep(1, label, vec![ch], take, 48_000, stim);
        let samples = exact_24bit_samples(100 + i as u64, 16_384);
        let flac_path = auto
            .record_capture(entry, &samples)
            .expect("record complete capture");
        assert!(flac_path.is_file());
        expected_five.push(samples);
    }

    // Write the 6th capture and truncate its .flac file mid-stream to simulate SIGKILL / power loss.
    let sixth_entry = CaptureEntry::sweep(1, "Right", vec![1], 3, 48_000, stim);
    let sixth_samples = exact_24bit_samples(106, 16_384);
    let sixth_path = auto
        .record_capture(sixth_entry.clone(), &sixth_samples)
        .expect("write sixth capture before simulated crash");
    let full_len = fs::metadata(&sixth_path).unwrap().len();
    assert!(full_len > 200, "sixth flac has {full_len} bytes");
    drop(auto); // process killed before finish()

    for truncated_len in [full_len / 2, 24, 0] {
        // Restore a fresh 6th file then truncate to `truncated_len` to test every cut point.
        let mut f = File::create(&sixth_path).unwrap();
        encode_flac_24bit(&mut f, 48_000, &sixth_samples).unwrap();
        drop(f);
        OpenOptions::new()
            .write(true)
            .open(&sixth_path)
            .unwrap()
            .set_len(truncated_len)
            .unwrap();

        let opened = Session::open(&session_path).expect("recover crashed session");
        assert_eq!(
            opened.session.captures.len(),
            5,
            "expected 5 complete captures at truncated_len={truncated_len}"
        );
        assert_eq!(opened.session.manifest.captures.len(), 5);
        for (i, want) in expected_five.iter().enumerate() {
            assert_samples_bit_exact(&opened.session.captures[i].samples, want, "recovered");
        }
        let notice = opened
            .recovery_notice
            .as_deref()
            .expect("plain recovery notice must be present");
        println!("crash notice (truncated to {truncated_len} B): {notice}");
        assert!(
            notice.contains("5"),
            "notice must state 5 recovered: {notice}"
        );
        assert!(
            notice.contains("unfinished"),
            "notice must explain unfinished capture was skipped: {notice}"
        );
    }

    // Also test a kill mid-write of the 6th file BEFORE `manifest.json` was updated
    // (an unreferenced half-written `.flac` sitting in `<work_dir>/captures/`).
    let (resumed_tmp, _) =
        AutosaveSession::resume(&session_path).expect("clean 5-capture work dir");
    let unref_sixth = resumed_tmp.capture_path("spot01-right-take3.flac");
    drop(resumed_tmp);
    fs::write(&unref_sixth, b"fLaC\x00\x00\x00\x22half-written").unwrap();
    let opened_unref = Session::open(&session_path).expect("recover with unreferenced 6th file");
    assert_eq!(opened_unref.session.captures.len(), 5);
    let unref_notice = opened_unref
        .recovery_notice
        .expect("notice for unreferenced partial file");
    assert!(
        unref_notice.contains("5") && unref_notice.contains("1 unfinished recording was skipped")
    );

    // Resume from the crashed session, re-record the 6th capture cleanly, and finish.
    let (mut resumed, resumed_open) =
        AutosaveSession::resume(&session_path).expect("resume interrupted session");
    assert_eq!(resumed_open.session.captures.len(), 5);
    assert!(resumed_open.recovery_notice.is_some());
    resumed
        .record_capture(sixth_entry, &sixth_samples)
        .expect("record 6th capture after resume");
    let final_path = resumed.finish().expect("finish session zip");
    assert_eq!(final_path, session_path);
    assert!(
        !work_dir_for(&session_path).exists(),
        ".work directory must be removed after finish()"
    );

    let reopened = Session::open(&session_path).expect("open finished zip");
    assert_eq!(reopened.recovery_notice, None);
    assert_eq!(reopened.session.captures.len(), 6);
    assert_samples_bit_exact(&reopened.session.captures[5].samples, &sixth_samples, "6th");
}

/// Check 3: Newer schema version is refused up front with a clear plain-English message;
/// older/minimal v1 manifests open cleanly.
#[test]
fn newer_schema_version_is_refused_with_plain_message_and_older_v1_opens() {
    let dir = TempDir::new("schema");
    let future_path = dir.path().join("future.flatfield");

    // Build a .flatfield archive with a newer schema_version AND an incompatible layout
    // so full-struct deserialization would fail with a cryptic serde error if not gated first.
    {
        let f = File::create(&future_path).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        zip.start_file("manifest.json", SimpleFileOptions::default())
            .unwrap();
        let future_manifest = json!({
            "schema_version": CURRENT_SCHEMA_VERSION + 1,
            "app_version": "9.4.0",
            "scenario": "quantum_holodeck",
            "channel_layout": 42
        });
        zip.write_all(
            serde_json::to_string_pretty(&future_manifest)
                .unwrap()
                .as_bytes(),
        )
        .unwrap();
        zip.finish().unwrap();
    }

    let err = Session::open(&future_path).expect_err("newer schema must be refused");
    let msg = err.plain_message();
    println!("refusal message: {msg}");
    assert!(
        matches!(
            err,
            SessionError::UnsupportedSchemaVersion {
                found,
                supported: CURRENT_SCHEMA_VERSION,
                ..
            } if found == CURRENT_SCHEMA_VERSION + 1
        ),
        "unexpected error variant: {err:?}"
    );
    assert_eq!(
        msg,
        format!(
            "This session was saved by a newer version of Flatfield (format v{}; this copy \
             supports up to v{CURRENT_SCHEMA_VERSION}). Update Flatfield to open it.",
            CURRENT_SCHEMA_VERSION + 1
        )
    );

    // Schema version 0 is also rejected cleanly.
    let zero_path = dir.path().join("zero.flatfield");
    {
        let f = File::create(&zero_path).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        zip.start_file("manifest.json", SimpleFileOptions::default())
            .unwrap();
        zip.write_all(b"{\"schema_version\": 0}").unwrap();
        zip.finish().unwrap();
    }
    let zero_err = Session::open(&zero_path).unwrap_err();
    assert!(matches!(
        zero_err,
        SessionError::InvalidSchemaVersion { found: 0 }
    ));

    // Minimal v1 manifest (simulating an early v1 build before optional fields existed) opens cleanly.
    let minimal_path = dir.path().join("minimal-v1.flatfield");
    {
        let f = File::create(&minimal_path).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        zip.start_file("manifest.json", SimpleFileOptions::default())
            .unwrap();
        let min_manifest = json!({
            "schema_version": 1,
            "app_version": "0.0.1",
            "created_at": "2026-12-01T00:00:00Z",
            "updated_at": "2026-12-01T00:00:00Z",
            "scenario": "laptop",
            "channel_layout": {
                "name": "Stereo",
                "channels": [{ "index": 0, "id": "left", "label": "Left" }]
            }
        });
        zip.write_all(
            serde_json::to_string_pretty(&min_manifest)
                .unwrap()
                .as_bytes(),
        )
        .unwrap();
        zip.finish().unwrap();
    }
    let opened = Session::open(&minimal_path).expect("minimal v1 session opens");
    assert_eq!(opened.session.manifest.schema_version, 1);
    assert!(opened.session.captures.is_empty());
    assert_eq!(opened.session.decisions, json!({}));
}

/// Check 4: Share-for-support copy contains zero noise-floor captures in the zip
/// and makes device names / laptop model ID optional.
#[test]
fn share_for_support_omits_noise_floor_and_makes_device_names_optional() {
    let dir = TempDir::new("support");
    let stim = sample_stimulus(48_000.0);
    let mut session = Session::new(rich_manifest());

    session.push_capture(SessionCapture::new(
        CaptureEntry::noise_floor(None, 1, 48_000),
        exact_24bit_samples(10, 4_800),
    ));
    session.push_capture(SessionCapture::new(
        CaptureEntry::noise_floor(Some(1), 1, 48_000),
        exact_24bit_samples(11, 4_800),
    ));
    session.push_capture(SessionCapture::new(
        CaptureEntry::sweep(1, "Left", vec![0], 1, 48_000, stim),
        exact_24bit_samples(12, 4_800),
    ));
    session.push_capture(SessionCapture::new(
        CaptureEntry::sweep(1, "Right", vec![1], 1, 48_000, stim),
        exact_24bit_samples(13, 4_800),
    ));

    // Default privacy: strip noise-floor recordings, device names, host model ID, and notes.
    let scrubbed_path = dir.path().join("support-anon.flatfield");
    let opts_anon = SupportExportOptions::default();
    let summary = session
        .export_for_support(&scrubbed_path, &opts_anon)
        .expect("export support anon");
    assert_eq!(summary.sweep_captures_kept, 2);
    assert_eq!(summary.noise_floor_captures_removed, 2);
    assert!(!summary.device_names_included);
    assert!(!summary.lines.is_empty());

    let anon_entries = zip_entry_names(&scrubbed_path);
    println!("support-anon zip entries: {anon_entries:?}");
    assert!(
        !anon_entries.iter().any(|n| n.contains("noise")),
        "support zip must contain no noise-floor files: {anon_entries:?}"
    );
    assert!(anon_entries.contains(&"captures/spot01-left-take1.flac".to_string()));
    assert!(anon_entries.contains(&"captures/spot01-right-take1.flac".to_string()));

    let anon = Session::open(&scrubbed_path).unwrap().session;
    assert_eq!(anon.captures.len(), 2);
    assert!(
        anon.captures
            .iter()
            .all(|c| c.entry.kind != CaptureKind::NoiseFloor)
    );
    assert_eq!(anon.manifest.devices.host_model_id, None);
    assert_eq!(
        anon.manifest.devices.output.as_ref().unwrap().plain_name,
        None
    );
    assert_eq!(
        anon.manifest.devices.output.as_ref().unwrap().technical_id,
        None
    );
    assert_eq!(
        anon.manifest
            .devices
            .output
            .as_ref()
            .unwrap()
            .actual_sample_rate_hz,
        48_000
    );
    assert!(anon.manifest.notes.is_empty());

    // Opt-in device names: still strips every noise-floor capture, keeps plain device names.
    let named_path = dir.path().join("support-with-devices.flatfield");
    let opts_named = SupportExportOptions {
        include_device_names: true,
        include_notes: true,
    };
    session
        .export_for_support(&named_path, &opts_named)
        .expect("export support with device names");
    let named_entries = zip_entry_names(&named_path);
    assert!(!named_entries.iter().any(|n| n.contains("noise")));
    let named = Session::open(&named_path).unwrap().session;
    assert_eq!(
        named
            .manifest
            .devices
            .input
            .as_ref()
            .unwrap()
            .plain_name
            .as_deref(),
        Some("UMIK-2 measurement microphone")
    );
    assert_eq!(
        named.manifest.devices.host_model_id.as_deref(),
        Some("Framework Laptop 16")
    );
}

/// Check 5: Realistic Laptop session size at 48 kHz (8 spots × (2 channels + together) × 3 takes
/// = 72 sweeps of 411,904 samples each, plus 5-spot × 2-channel comparison against SPEC §5.5).
#[test]
fn laptop_session_eight_spots_realistic_sweeps_size_and_round_trip() {
    let dir = TempDir::new("size");
    let fs = 48_000.0;
    let sr = 48_000u32;

    // Exact stimulus layout from `flatfield_audio::measure` and `spot.rs`:
    // pre_roll = fs/4 (12,000), plan = [lead 0.05s][ref 0.01s][gap 0.25s][sweep 2^18][tail 1.5s][ref 0.01s][post 0.05s] (351,904),
    // tail_samples = fs (48,000) -> 411,904 samples per sweep capture (8.58 s at 48 kHz).
    let mut sweep_params = SweepParams::laptop(fs);
    sweep_params.amplitude = 0.28; // ~-11 dBFS
    let sweep = Sweep::new(sweep_params);
    let mut ref_params = RefParams::default_at(fs);
    ref_params.amplitude = 0.28;
    let reference = ref_params.signal();
    let plan = StimulusPlan::new(1, 0, 0, &sweep, &ref_params, 1.5);
    let stimulus_vec = plan.render(&sweep, &reference).into_iter().next().unwrap();
    let pre_roll = (sr / 4) as usize;
    let post_tail = sr as usize;
    let mut played = vec![0.0; pre_roll + stimulus_vec.len() + post_tail];
    played[pre_roll..pre_roll + stimulus_vec.len()].copy_from_slice(&stimulus_vec);
    assert_eq!(played.len(), 411_904);

    let stim = StimulusParams::standard(sweep_params, ref_params, 1.5, -11.0, -10.0);

    let mut full_session = Session::new(rich_manifest());
    full_session.spots_clear_and_fill_laptop();

    // 0.6 s noise floor from level.rs (28,800 samples).
    let mut noise_sys = SimSystem::flat(fs);
    noise_sys.gain = 0.0;
    noise_sys.snr_db = None;
    let noise_cap: Vec<f32> = exact_24bit_samples(999, 28_800)
        .into_iter()
        .map(|x| i24_to_f32(f32_to_i24(x * 0.0015)))
        .collect();
    full_session.push_capture(SessionCapture::new(
        CaptureEntry::noise_floor(None, 1, sr),
        noise_cap,
    ));

    // Pre-generate 6 distinct simulated room+noise takes and vary per spot/channel/take
    // so every one of the 72 captures has genuine broadband room noise + swept sine content
    // (never all-zero or identical blocks) while keeping test runtime around ~1–2 s.
    let base_takes: Vec<Vec<f32>> = (0..6u64)
        .map(|seed| {
            let mut sys = SimSystem::flat(fs);
            sys.gain = 0.35 - 0.02 * (seed as f64);
            sys.latency_s = 0.004 + 0.0003 * (seed as f64);
            sys.snr_db = Some(52.0);
            sys.seed = 1000 + seed;
            let raw = sys.run(&played, 0);
            assert_eq!(raw.len(), 411_904);
            raw.into_iter()
                .map(|v| i24_to_f32(flatfield_session::f64_to_i24(v)))
                .collect()
        })
        .collect();

    let mut five_spot_session = Session::new(rich_manifest());

    for spot in 1..=8usize {
        let targets: [(&str, Vec<usize>); 3] = [
            ("Left", vec![0]),
            ("Right", vec![1]),
            ("All together", vec![0, 1]),
        ];
        for (t_idx, (label, chans)) in targets.iter().enumerate() {
            for take in 1..=3usize {
                let template = &base_takes[(spot + t_idx + take) % base_takes.len()];
                // Perturb LSBs deterministically per (spot, target, take) so every capture has unique thermal noise.
                let mut lfsr =
                    ((spot as u64) << 16) ^ ((t_idx as u64) << 8) ^ (take as u64) ^ 0xA5A5;
                let samples: Vec<f32> = template
                    .iter()
                    .map(|&s| {
                        lfsr ^= lfsr << 13;
                        lfsr ^= lfsr >> 7;
                        lfsr ^= lfsr << 17;
                        let dither = ((lfsr & 0x7) as i32) - 4;
                        let q = (f32_to_i24(s) + dither).clamp(I24_MIN, I24_MAX);
                        i24_to_f32(q)
                    })
                    .collect();

                let mut entry = CaptureEntry::sweep(spot, *label, chans.clone(), take, sr, stim);
                entry.playback_start_sample = pre_roll;
                if spot <= 5 && chans.len() == 1 {
                    five_spot_session
                        .push_capture(SessionCapture::new(entry.clone(), samples.clone()));
                }
                full_session.push_capture(SessionCapture::new(entry, samples));
            }
        }
    }

    assert_eq!(full_session.captures.len(), 73); // 72 sweeps + 1 noise floor
    assert_eq!(five_spot_session.captures.len(), 30); // 5 spots × 2 channels × 3 takes

    let full_path = dir.path().join("laptop-8spots-full.flatfield");
    let five_path = dir.path().join("laptop-5spots-2ch.flatfield");
    full_session.save(&full_path).expect("save 8-spot session");
    five_spot_session
        .save(&five_path)
        .expect("save 5-spot session");

    let full_bytes = fs::metadata(&full_path).unwrap().len();
    let five_bytes = fs::metadata(&five_path).unwrap().len();
    let raw_pcm_8spot = 72u64 * 411_904 * 3 + 28_800 * 3;
    let raw_pcm_5spot = 30u64 * 411_904 * 3;
    println!(
        "SIZE REPORT (8 spots × (2 ch + together) × 3 takes = 72 sweeps + noise floor, 48 kHz, 411,904 samples/sweep): \
         {} bytes ({:.2} MB / {:.2} MiB; uncompressed 24-bit PCM = {:.2} MB, ratio = {:.1}%)",
        full_bytes,
        full_bytes as f64 / 1_000_000.0,
        full_bytes as f64 / (1024.0 * 1024.0),
        raw_pcm_8spot as f64 / 1_000_000.0,
        100.0 * full_bytes as f64 / raw_pcm_8spot as f64,
    );
    println!(
        "SIZE REPORT (SPEC baseline: 5 spots × 2 ch × 3 takes = 30 sweeps, 48 kHz): \
         {} bytes ({:.2} MB / {:.2} MiB; uncompressed 24-bit PCM = {:.2} MB)",
        five_bytes,
        five_bytes as f64 / 1_000_000.0,
        five_bytes as f64 / (1024.0 * 1024.0),
        raw_pcm_5spot as f64 / 1_000_000.0,
    );

    // Must achieve real lossless compression below raw 24-bit PCM, and never degenerate to tiny empty output.
    assert!(
        full_bytes > 5_000_000,
        "unexpectedly tiny archive: {full_bytes}"
    );
    assert!(
        full_bytes < raw_pcm_8spot,
        "FLAC archive ({full_bytes}) should be smaller than raw 24-bit PCM ({raw_pcm_8spot})"
    );

    let reopened = Session::open(&full_path).expect("reopen 8-spot session");
    assert_eq!(reopened.session.captures.len(), 73);
    assert_samples_bit_exact(
        &reopened.session.captures[10].samples,
        &full_session.captures[10].samples,
        "spot sweep sample check",
    );
}

trait SessionTestExt {
    fn spots_clear_and_fill_laptop(&mut self);
}

impl SessionTestExt for Session {
    fn spots_clear_and_fill_laptop(&mut self) {
        self.manifest.spots = (1..=8)
            .map(|index| SpotSpec {
                index,
                label: format!("Spot {index} of 8"),
                seat: None,
                weight: 1.0,
                offset_cm: None,
            })
            .collect();
    }
}

/// Check 6: Recent sessions list (`recent.json`): add, reorder on reopen, drop missing on read.
#[test]
fn recent_sessions_add_reorder_on_reopen_and_drop_missing() {
    let dir = TempDir::new("recents");
    let recents_file = dir.path().join("flatfield").join("recent.json");
    let store = RecentSessions::at(&recents_file);

    assert_eq!(
        store.list().expect("empty list before file exists"),
        Vec::new()
    );

    let make_session =
        |name: &str, scenario: ScenarioKind, spots_done: usize| -> (PathBuf, Session) {
            let p = dir.path().join(format!("{name}.flatfield"));
            let mut m = Manifest::new(scenario, ChannelLayout::stereo());
            let stim = sample_stimulus(48_000.0);
            let mut s = Session::new(m.clone());
            for spot in 1..=spots_done {
                m.spots.push(SpotSpec {
                    index: spot,
                    label: format!("Spot {spot}"),
                    seat: None,
                    weight: 1.0,
                    offset_cm: None,
                });
                s.push_capture(SessionCapture::new(
                    CaptureEntry::sweep(spot, "Left", vec![0], 1, 48_000, stim),
                    exact_24bit_samples(spot as u64, 512),
                ));
            }
            s.manifest.spots = m.spots;
            s.save(&p).expect("save session for recents");
            (p, s)
        };

    let (path_a, sess_a) = make_session("office-laptop", ScenarioKind::Laptop, 8);
    let (path_b, sess_b) = make_session("living-room", ScenarioKind::StereoRoom, 5);
    let (path_c, sess_c) = make_session("desk-monitors", ScenarioKind::StereoRoom, 6);

    store.record(&path_a, &sess_a).unwrap();
    store.record(&path_b, &sess_b).unwrap();
    let list = store.record(&path_c, &sess_c).unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(
        list.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(),
        vec!["desk-monitors", "living-room", "office-laptop"]
    );
    assert_eq!(list[2].spots_measured, 8);

    // Reopening `office-laptop` moves it to index 0 without duplicating it.
    let list = store.record(&path_a, &sess_a).unwrap();
    assert_eq!(list.len(), 3);
    assert_eq!(
        list.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(),
        vec!["office-laptop", "desk-monitors", "living-room"]
    );

    // Deleting `desk-monitors.flatfield` drops it automatically on `list()`.
    fs::remove_file(&path_c).unwrap();
    let after_delete = store.list().expect("list drops missing files");
    assert_eq!(after_delete.len(), 2);
    assert_eq!(
        after_delete
            .iter()
            .map(|e| e.title.as_str())
            .collect::<Vec<_>>(),
        vec!["office-laptop", "living-room"]
    );

    // Explicit removal works too.
    store.remove(&path_b).expect("remove entry");
    let after_remove = store.list().unwrap();
    assert_eq!(after_remove.len(), 1);
    assert_eq!(after_remove[0].title, "office-laptop");

    // Readable naming helper check.
    assert_eq!(
        capture_filename(CaptureKind::ChannelSweep, Some(3), "Left", 2),
        "spot03-left-take2.flac"
    );
    assert!(RecentSessions::default_location().is_some());
}

/// Check 7: Calibration store integration (`from_stored`, `from_single`, `active_calibration`),
/// `from_f64_samples` quantization, unsafe path rejection, and STREAMINFO MD5 integrity check.
#[test]
fn calibration_copy_and_integrity_guards() {
    let dir = TempDir::new("guards");
    let store = flatfield_cal::CalStore::at(dir.path().join("cals"));
    let cal_0_txt = "\"Sens Factor =-10.75dB, AGain =18dB, SERNO: 8199999\"\n20 0.25\n20000 -1.0\n";
    let cal_90_txt = "\"Sens Factor =-10.75dB, AGain =18dB, SERNO: 8199999\"\n20 0.25\n20000 1.5\n";
    let parsed_0 = flatfield_cal::Calibration::parse(cal_0_txt).unwrap();
    let parsed_90 = flatfield_cal::Calibration::parse(cal_90_txt).unwrap();
    store.save("UMIK-2", "8199999.txt", &parsed_0).unwrap();
    let stored = store
        .save("UMIK-2", "8199999_90deg.txt", &parsed_90)
        .unwrap();

    let copy_room = CalibrationCopy::from_stored(&stored, true).unwrap();
    let active_90 = copy_room.active_calibration().unwrap().unwrap();
    assert!((active_90.correction_db(20_000.0) - 1.5).abs() < 1e-12);

    let single_0 = CalibrationCopy::from_single("UMIK-2", "8199999.txt", &parsed_0, true);
    // Asked for 90°, falls back to 0° when only 0° was loaded.
    let fallback = single_0.active_calibration().unwrap().unwrap();
    assert!((fallback.correction_db(20_000.0) + 1.0).abs() < 1e-12);

    // `SessionCapture::from_f64_samples` quantizes to the 24-bit grid and round-trips bit-exactly.
    let stim = sample_stimulus(48_000.0);
    let cap64 = SessionCapture::from_f64_samples(
        CaptureEntry::sweep(1, "Left", vec![0], 1, 48_000, stim),
        &[-1.0, -0.5, 0.0, 0.123_456_789_012_3, 0.999_999_99],
    );
    let mut sess = Session::new(rich_manifest());
    sess.set_calibration(Some(copy_room));
    sess.push_capture(cap64.clone());
    let p = dir.path().join("cal.flatfield");
    sess.save(&p).unwrap();
    let re = Session::open(&p).unwrap().session;
    assert_samples_bit_exact(&re.captures[0].samples, &cap64.samples, "from_f64_samples");

    // Unsafe `..` capture path inside manifest.json is refused.
    let evil_path = dir.path().join("evil.flatfield");
    {
        let f = File::create(&evil_path).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        zip.start_file("manifest.json", SimpleFileOptions::default())
            .unwrap();
        let mut bad = rich_manifest();
        let mut entry = CaptureEntry::noise_floor(None, 1, 48_000);
        entry.file = "../escape.flac".to_string();
        bad.captures.push(entry);
        zip.write_all(&serde_json::to_vec(&bad).unwrap()).unwrap();
        zip.finish().unwrap();
    }
    assert!(matches!(
        Session::open(&evil_path),
        Err(SessionError::Corrupt(_))
    ));

    // Flipping a byte in the STREAMINFO 16-byte MD5 signature (bytes 26..42 of a FLAC file)
    // is caught as corruption even though every frame's own CRC-8 and CRC-16 remain intact.
    let mut flac_buf = std::io::Cursor::new(Vec::new());
    encode_flac_24bit(&mut flac_buf, 48_000, &exact_24bit_samples(7, 1024)).unwrap();
    let mut corrupted = flac_buf.into_inner();
    // fLaC (4 B) + metadata block header (4 B) + 18 B of STREAMINFO before the 16-byte MD5 = offset 26.
    corrupted[30] ^= 0xFF;
    assert!(
        decode_flac_24bit(&corrupted).is_err(),
        "corrupted STREAMINFO MD5 must be rejected"
    );
}

/// Duplicate recording names are refused at save time instead of silently
/// shadowing each other in the zip. Resumed recordings survive a second crash.
#[test]
fn duplicate_names_refused_and_resumed_recording_survives_a_second_crash() {
    let dir = TempDir::new("dupes");
    let stim = sample_stimulus(48_000.0);

    let mut dup = Session::new(rich_manifest());
    let entry = CaptureEntry::sweep(1, "Left", vec![0], 1, 48_000, stim);
    dup.push_capture(SessionCapture::new(
        entry.clone(),
        exact_24bit_samples(1, 512),
    ));
    dup.push_capture(SessionCapture::new(entry, exact_24bit_samples(2, 512)));
    let dup_path = dir.path().join("dup.flatfield");
    let err = dup
        .save(&dup_path)
        .expect_err("duplicate names must be refused");
    assert!(
        err.plain_message().contains("same file name"),
        "unexpected message: {err}"
    );
    assert!(!dup_path.exists(), "refused save must not create the file");

    // A finished session, resumed and then "crashed" again (dropped without finish).
    let mut session = Session::new(rich_manifest());
    session.push_capture(SessionCapture::new(
        CaptureEntry::sweep(1, "Left", vec![0], 1, 48_000, stim),
        exact_24bit_samples(3, 512),
    ));
    let path = dir.path().join("resume-aux.flatfield");
    session.save(&path).expect("save finished session");

    let (resumed, _) = AutosaveSession::resume(&path).expect("resume finished session");
    drop(resumed); // second crash: no finish()

    let opened = Session::open(&path).expect("reopen after second crash");
    assert_eq!(opened.session.captures, session.captures);
    let _ = fs::remove_dir_all(work_dir_for(&path));
}

fn open_legacy_setup(name: &str) {
    let dir = TempDir::new(name);
    let path = dir.path().join("legacy.flatfield");
    let mut manifest = serde_json::to_value(rich_manifest()).unwrap();
    manifest["scenario"] = json!(name);
    let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
    zip.start_file("manifest.json", SimpleFileOptions::default())
        .unwrap();
    zip.write_all(&serde_json::to_vec(&manifest).unwrap())
        .unwrap();
    zip.start_file("decisions.json", SimpleFileOptions::default())
        .unwrap();
    zip.write_all(b"{}").unwrap();
    zip.finish().unwrap();

    let opened = Session::open(&path).unwrap();
    assert_eq!(opened.session.manifest.scenario, ScenarioKind::StereoRoom);
    assert_eq!(
        opened.session.manifest.channel_layout,
        rich_manifest().channel_layout
    );
}

#[test]
fn legacy_desktop_opens() {
    open_legacy_setup("desktop");
}

#[test]
fn legacy_desktop_workstation_opens() {
    open_legacy_setup("desktop_workstation");
}

#[test]
fn legacy_car_opens() {
    open_legacy_setup("car");
}

#[test]
fn legacy_van_opens() {
    open_legacy_setup("van");
}

#[test]
fn retired_records_are_ignored_in_archives_and_autosaves() {
    let dir = TempDir::new("retired-records");
    let path = dir.path().join("legacy.flatfield");
    let mut session = Session::new(rich_manifest());
    session.push_capture(SessionCapture::new(
        CaptureEntry::noise_floor(None, 1, 48_000),
        exact_24bit_samples(1, 512),
    ));
    let mut manifest = serde_json::to_value(&session.manifest).unwrap();
    manifest["captures"].as_array_mut().unwrap().extend([
        json!({"kind": "refine_sweep", "file": "retired.flac"}),
        json!({"kind": "future_record", "file": "future.flac"}),
    ]);
    manifest["unfinished"] = json!([{"kind": "refine_sweep", "file": "pending.flac"}]);
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    let mut audio = std::io::Cursor::new(Vec::new());
    encode_flac_24bit(&mut audio, 48_000, &session.captures[0].samples).unwrap();
    let entries = [
        ("manifest.json", manifest_bytes.as_slice()),
        ("decisions.json", b"{}"),
        (
            "captures/noise-floor-take1.flac",
            audio.get_ref().as_slice(),
        ),
        ("captures/retired.flac", b"unused"),
        ("captures/future.flac", b"unused"),
        ("captures/pending.flac", b"unused"),
        ("verify/old.json", b"unused"),
        ("verify/old.flac", b"unused"),
        ("exports/old.json", b"unused"),
    ];
    let mut zip = zip::ZipWriter::new(File::create(&path).unwrap());
    for (name, bytes) in entries {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap();

    let check = |opened: &flatfield_session::OpenedSession| {
        assert_eq!(opened.session.captures, session.captures);
        assert_eq!(opened.session.manifest.captures, session.manifest.captures);
        assert!(opened.session.manifest.unfinished.is_empty());
    };
    check(&Session::open(&path).unwrap());

    let work = work_dir_for(&path);
    for (name, bytes) in entries {
        let path = work.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    let recovered = Session::open(&path).unwrap();
    check(&recovered);
    let notice = recovered.recovery_notice.unwrap();
    assert!(!notice.contains("skipped") && !notice.contains("interrupted"));
}

#[test]
fn hostile_counts_huge_history_and_corrupt_plain_messages() {
    let dir = TempDir::new("hostile-limits");
    // 1. Corrupt zip produces a plain message with no Zip/EOCD jargon.
    let bad_zip = dir.path().join("bad.flatfield");
    fs::write(&bad_zip, b"not a zip file at all").unwrap();
    let msg = Session::open(&bad_zip).unwrap_err().plain_message();
    assert!(
        !msg.contains("EOCD") && !msg.contains("Zip"),
        "leaked zip jargon: {msg}"
    );

    // 2. Oversized manifest capture/level_history counts are rejected.
    let big_hist_path = dir.path().join("big-hist.flatfield");
    let mut m = rich_manifest();
    let lvl = m.level.clone().unwrap();
    m.level_history = vec![lvl; 1_500];
    Session::new(m).save(&big_hist_path).unwrap();
    assert!(Session::open(&big_hist_path).is_err());

    // 3. Huge recent.json (> 1 MiB) is rejected before reading all into RAM.
    let recents_path = dir.path().join("recent.json");
    let huge = format!("[{}]", vec![r#"{"path":"/tmp/a.flatfield","title":"A","scenario":"laptop","spots_measured":1,"last_opened_at":"2026-01-01T00:00:00Z"}"#; 12_000].join(","));
    fs::write(&recents_path, huge).unwrap();
    let store = RecentSessions::at(&recents_path);
    assert!(store.list().is_err());

    // 4. Hostile FLAC total_samples does not abort or blow memory.
    let mut flac = Vec::new();
    flac.extend_from_slice(b"fLaC");
    flac.extend_from_slice(&[
        0x80, 0x00, 0x00, 0x22, 0x10, 0x00, 0x10, 0x00, 0, 0, 0, 0, 0, 0,
    ]);
    flac.extend_from_slice(&[0x0B, 0xB8, 0x01, 0x7F, 0xFF, 0xFF, 0xFF, 0xFF]);
    flac.extend_from_slice(&[1u8; 16]);
    assert!(decode_flac_24bit(&flac).is_err());
}

fn peak_rss_mb() -> f64 {
    fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|k| k.parse::<f64>().ok())
                .map(|kb| kb / 1024.0)
        })
        .unwrap_or(0.0)
}

fn run_damaged_fuzz(count: usize) {
    let dir = TempDir::new("fuzz-damaged");
    let sess_path = dir.path().join("seed.flatfield");
    let mut seed_sess = Session::new(rich_manifest());
    seed_sess.decisions = json!({"target":"laptop","bass_db":0.0,"treble_tilt_db_per_oct":0.0,"max_boost_db":12.0,"correct_up_to_hz":20000.0,"channel_mode":"linked"});
    seed_sess.push_capture(SessionCapture::new(
        CaptureEntry::sweep(1, "Left", vec![0], 1, 48_000, sample_stimulus(48_000.0)),
        exact_24bit_samples(1, 2048),
    ));
    seed_sess.save(&sess_path).unwrap();
    let sess_seed = fs::read(&sess_path).unwrap();
    let hist_seed = serde_json::to_vec(&[json!({"path": sess_path, "title": "Seed", "scenario": "laptop", "spots_measured": 1, "last_opened_at": "2026-01-01T00:00:00Z"})]).unwrap();
    let cal_seed =
        b"\"Sens Factor =-10.75dB, AGain =18dB, SERNO: 8199999\"\n20 0.1\n1000 0.0\n20000 -0.5\n"
            .to_vec();

    let mut rng: u64 = 0xDEAD_BEEF_CAFE_BABE;
    let mut next_u64 = || -> u64 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let mutate = |base: &[u8], iter: usize, rng: &mut dyn FnMut() -> u64| -> Vec<u8> {
        let mut buf = base.to_vec();
        match iter % 6 {
            0 => buf.truncate((rng() as usize) % buf.len().max(1)),
            1 => {
                for _ in 0..1 + (rng() as usize % 16) {
                    let i = (rng() as usize) % buf.len().max(1);
                    if !buf.is_empty() {
                        buf[i] ^= (rng() as u8).max(1);
                    }
                }
            }
            2 => {
                let n = (rng() as usize) % 256;
                buf = (0..n).map(|_| (rng() & 0xFF) as u8).collect();
            }
            3 => {
                // Deep JSON nesting / swapped fields
                buf = format!("{{\"spots\":{{\"x\":{}}}}}", "[".repeat(512)).into_bytes();
            }
            4 => {
                // Giant counts / values in text
                buf = b"99999999999999999999 0.0\n20 1e309\n".to_vec();
            }
            _ => {
                let mid = buf.len() / 2;
                let (a, b) = buf.split_at(mid);
                let mut swapped = b.to_vec();
                swapped.extend_from_slice(a);
                buf = swapped;
            }
        }
        buf
    };

    for iter in 0..count {
        let s_buf = mutate(&sess_seed, iter, &mut next_u64);
        fs::write(&sess_path, &s_buf).unwrap();
        let _ = std::panic::catch_unwind(|| Session::open(&sess_path))
            .unwrap_or_else(|_| panic!("Session::open panicked at iter {iter}"));
        let h_buf = mutate(&hist_seed, iter + 1, &mut next_u64);
        let _ = std::panic::catch_unwind(|| RecentSessions::parse_bytes(&h_buf))
            .unwrap_or_else(|_| panic!("RecentSessions::parse_bytes panicked at iter {iter}"));
        let c_buf = mutate(&cal_seed, iter + 2, &mut next_u64);
        let _ = std::panic::catch_unwind(|| flatfield_cal::Calibration::parse_bytes(&c_buf))
            .unwrap_or_else(|_| panic!("Calibration::parse_bytes panicked at iter {iter}"));
    }
    let hwm = peak_rss_mb();
    eprintln!("fuzz {count} copies: peak RSS = {hwm:.1} MB");
    assert!(hwm < 1024.0, "RSS exceeded 1 GB: {hwm:.1} MB");
}

#[test]
fn fuzz_damaged_session_history_and_cal_suite() {
    run_damaged_fuzz(1_500);
}

#[test]
#[ignore = "full 10,000-copy damaged file run with 300 MB reach check"]
fn fuzz_10000_damaged_files_under_300mb() {
    run_damaged_fuzz(10_000);
    let hwm = peak_rss_mb();
    assert!(hwm < 300.0, "RSS exceeded 300 MB reach: {hwm:.1} MB");
}

#[cfg(unix)]
#[test]
fn review_save_leaves_unrelated_neighbor_alone() {
    let dir = TempDir::new("neighbor");
    let note = dir.path().join("Desk.flatfield.notes.tmp");
    fs::write(&note, b"draft").unwrap();
    Session::new(rich_manifest())
        .save(dir.path().join("Desk.flatfield"))
        .unwrap();
    assert_eq!(fs::read(note).unwrap(), b"draft");
}

#[test]
fn review_invalid_work_folder_is_untouched() {
    let dir = TempDir::new("foreign");
    let path = dir.path().join("Desk.flatfield");
    let work = work_dir_for(&path);
    fs::create_dir(&work).unwrap();
    fs::write(work.join("draft.tmp"), b"draft").unwrap();
    assert!(AutosaveSession::resume(path).is_err());
    assert_eq!(fs::read(work.join("draft.tmp")).unwrap(), b"draft");
}

#[test]
fn review_recovery_preserves_unrelated_recordings() {
    let dir = TempDir::new("recordings");
    let path = dir.path().join("Desk.flatfield");
    drop(AutosaveSession::create(&path, rich_manifest()).unwrap());
    let song = work_dir_for(&path).join("captures/original.wav");
    fs::write(&song, b"song").unwrap();
    let (_writer, _) = AutosaveSession::resume(path).unwrap();
    assert_eq!(fs::read(song).unwrap(), b"song");
}

#[test]
fn review_finish_preserves_added_files() {
    let dir = TempDir::new("notes");
    let path = dir.path().join("Desk.flatfield");
    let writer = AutosaveSession::create(&path, rich_manifest()).unwrap();
    let notes = writer.work_dir().join("notes.txt");
    fs::write(&notes, b"mic placement").unwrap();
    let _ = writer.finish();
    assert_eq!(fs::read(notes).unwrap(), b"mic placement");
}

#[test]
fn review_finish_preserves_new_occupant() {
    let dir = TempDir::new("occupant");
    let path = dir.path().join("Desk.flatfield");
    let writer = AutosaveSession::create(&path, rich_manifest()).unwrap();
    fs::write(&path, b"unrelated").unwrap();
    let _ = writer.finish();
    assert!(fs::read(&path).unwrap() == b"unrelated");
}

#[test]
fn review_drop_preserves_existing_nonempty_lock_file() {
    let dir = TempDir::new("lock");
    let lock = dir.path().join("Desk.flatfield.lock");
    fs::write(&lock, b"notes").unwrap();
    drop(flatfield_session::SessionLock::acquire(&lock));
    assert_eq!(fs::read(lock).unwrap(), b"notes");
}

#[test]
fn review_resume_respects_packed_writer() {
    let dir = TempDir::new("writers");
    let path = dir.path().join("Desk.flatfield");
    Session::new(rich_manifest()).save(&path).unwrap();
    let _first =
        flatfield_session::SessionLock::acquire(flatfield_session::lock_path_for(&path)).unwrap();
    assert!(matches!(
        AutosaveSession::resume(&path),
        Err(SessionError::Locked(_))
    ));
}
