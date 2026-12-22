//! Test-only stand-in for std::fs. Intercept the writes *below* BufWriter,
//! including the FLAC header backpatches and the streamed ZIP contents.

pub(super) use std::fs::read_dir;
use std::io::{self, BufRead, Seek, SeekFrom, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::{cell::RefCell, fs};

use flatfield_dsp::{sweep::SweepParams, timing::RefParams};
use serde_json::json;

use crate::{
    AutosaveSession, CaptureEntry, ChannelLayout, Manifest, ScenarioKind, Session, SessionCapture,
    SessionError, StimulusParams, decode_flac_24bit, work_dir_for,
};

#[derive(Default)]
struct Trace {
    calls: Vec<&'static str>,
    fail_at: usize,
    kill_at: usize,
    unsupported_lock: bool,
    pause_on: Option<&'static str>,
    paused: Option<std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>>,
    gate: Option<std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>>,
}

thread_local! {
    static TRACE: RefCell<Trace> = RefCell::default();
}

fn step(call: &'static str) -> io::Result<()> {
    let wait = TRACE.with_borrow_mut(|t| -> io::Result<_> {
        t.calls.push(call);
        if t.calls.len() == t.fail_at {
            return Err(io::Error::from(io::ErrorKind::StorageFull));
        }
        if t.calls.len() == t.kill_at {
            // The parent kills this process without giving Drop a chance to
            // clean up. No timing assumption about how fast the writer is.
            writeln!(io::stdout(), "KILL {call}")?;
            io::stdout().flush()?;
            std::thread::park_timeout(std::time::Duration::from_secs(60));
            panic!("parent didn't kill writer");
        }
        Ok(if t.pause_on == Some(call) {
            t.pause_on = None;
            t.paused.take().zip(t.gate.take())
        } else {
            None
        })
    })?;
    if let Some((paused, gate)) = wait {
        let (pm, pc) = &*paused;
        *pm.lock().unwrap() = true;
        pc.notify_all();
        let (gm, gc) = &*gate;
        let mut g = gm.lock().unwrap();
        while !*g {
            g = gc.wait(g).unwrap();
        }
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct File(fs::File);

impl File {
    pub(super) fn create(path: impl AsRef<Path>) -> io::Result<Self> {
        step("create")?;
        fs::File::create(path).map(Self)
    }

    pub(super) fn into_std(self) -> fs::File {
        self.0
    }

    pub(super) fn metadata(&self) -> io::Result<fs::Metadata> {
        self.0.metadata()
    }

    pub(super) fn create_new(path: impl AsRef<Path>) -> io::Result<Self> {
        step("create")?;
        fs::File::create_new(path).map(Self)
    }

    pub(super) fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        fs::File::open(path).map(Self)
    }

    pub(super) fn try_lock(&self) -> Result<(), fs::TryLockError> {
        if TRACE.with_borrow(|t| t.unsupported_lock) {
            return Err(fs::TryLockError::Error(io::Error::from(
                io::ErrorKind::Unsupported,
            )));
        }
        self.0.try_lock()
    }

    pub(super) fn sync_all(&self) -> io::Result<()> {
        step("sync")?;
        self.0.sync_all()
    }
}

pub(super) fn open_rw_create(path: &Path) -> io::Result<File> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map(File)
}

impl Write for File {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        step("write")?;
        self.0.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Seek for File {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.0.seek(pos)
    }
}

pub(super) fn create_dir(path: impl AsRef<Path>) -> io::Result<()> {
    step("mkdir")?;
    fs::create_dir(path)
}

pub(super) fn create_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
    step("mkdir")?;
    fs::create_dir_all(path)
}

pub(super) fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
    step("rename")?;
    fs::rename(from, to)
}

pub(super) fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
    step("remove")?;
    fs::remove_file(path)
}

pub(super) fn remove_dir_all(path: impl AsRef<Path>) -> io::Result<()> {
    step("remove_dir")?;
    fs::remove_dir_all(path)
}

fn manifest() -> Manifest {
    Manifest::new(ScenarioKind::Laptop, ChannelLayout::stereo())
}

fn round(level: f32) -> Vec<SessionCapture> {
    let stim = StimulusParams::standard(
        SweepParams::laptop(48_000.0),
        RefParams::default_at(48_000.0),
        1.5,
        -11.0,
        -10.0,
    );
    [
        ("Left", vec![0]),
        ("Right", vec![1]),
        ("Together", vec![0, 1]),
    ]
    .into_iter()
    .map(|(label, channels)| {
        let entry = CaptureEntry::sweep(1, label, channels, 1, 48_000, stim);
        // Cross the buffer boundary inside both encoders, including a write
        // in the middle of an incompressible FLAC in the streamed archive.
        let samples = if label == "Left" {
            let mut state = 42u32;
            (0..8192)
                .map(|_| {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    level + (state >> 15) as f32 / 8_388_608.0
                })
                .collect()
        } else {
            vec![level; 64]
        };
        SessionCapture::new(entry, samples)
    })
    .collect()
}

fn prepare(path: &Path, repeat: bool) {
    if repeat {
        let mut old = Session::new(manifest());
        old.manifest.error_db = Some(1.0);
        old.captures = round(0.25);
        old.decisions = json!({"revision": 1});
        let cal = crate::CalibrationFile {
            original_name: "mic.txt".into(),
            raw_text: "20 0\n100 1\n".into(),
        };
        old.calibration = Some(crate::CalibrationCopy {
            mic_model: "Mic".into(),
            serial: None,
            active_orientation: crate::CalibrationOrientation::ZeroDeg,
            zero_deg: Some(cal.clone()),
            ninety_deg: Some(cal),
        });
        old.save(path).unwrap();
    }
}

fn other_mic() -> crate::CalibrationCopy {
    crate::CalibrationCopy {
        mic_model: "Other".into(),
        serial: Some("B".into()),
        active_orientation: crate::CalibrationOrientation::ZeroDeg,
        zero_deg: Some(crate::CalibrationFile {
            original_name: "b.txt".into(),
            raw_text: "20 5\n".into(),
        }),
        ninety_deg: None,
    }
}

fn record(path: &Path) -> Result<(), SessionError> {
    let mut auto = if path.exists() {
        AutosaveSession::resume(path)?.0
    } else {
        let mut a = AutosaveSession::create(path, manifest())?;
        a.record_capture(CaptureEntry::noise_floor(None, 1, 48_000), &[0.0; 64])?;
        a
    };
    let mut new = round(0.5);
    for (i, cap) in new.iter_mut().enumerate() {
        auto.stage_sweep(cap, i == 0)?;
        step("sweep")?;
    }
    auto.complete_spot(1, new, json!({"revision": 2}), Some(0.5))?;
    step("published")?;
    auto.set_calibration(Some(other_mic()))?;
    step("calibrated")?;
    auto.set_decisions(json!({"revision": 2}))?;
    auto.finish()?;
    step("packed")?;
    Ok(())
}

fn kill_writer(path: &Path, n: usize, call: &str) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "archive::fs::every_save_step_survives_disk_full_and_process_death",
            "--nocapture",
        ])
        .env("FLATFIELD_TEST_SAVE_CHILD", path)
        .env("FLATFIELD_TEST_KILL_AT", n.to_string())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let signal = io::BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(Result::unwrap)
        .find(|l| l.contains("KILL "));
    if signal.is_some() {
        child.kill().unwrap();
    }
    let status = child.wait().unwrap();
    assert!(
        signal.is_some_and(|s| s.ends_with(&format!("KILL {call}"))),
        "step {n} ({call}), {status}"
    );
    #[cfg(unix)]
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(9)
    );
}

fn no_temps(dir: &Path) {
    for item in fs::read_dir(dir).unwrap() {
        let path = item.unwrap().path();
        assert!(
            path.extension().is_none_or(|s| s != "tmp"),
            "orphan {path:?}"
        );
        if path.is_dir() {
            no_temps(&path);
        }
    }
}

fn check_recovery(path: &Path, repeat: bool, calls: &[&str]) {
    let done = calls.iter().filter(|&&s| s == "sweep").count();
    let work = work_dir_for(path);
    let opened = Session::open(path);
    let resumed = AutosaveSession::resume(path);
    no_temps(path.parent().unwrap());
    // A brand new session has no previous generation before the first manifest.
    if !repeat && !work.join("manifest.json").exists() && !path.exists() {
        assert!(opened.is_err() && resumed.is_err() && done == 0);
        return;
    }
    let s = opened.unwrap().session;
    let (writer, _) = resumed.unwrap();
    assert_eq!(writer.session().captures, s.captures);
    // One microphone's whole set of files: the old one's, or the new one's.
    match &s.calibration {
        Some(c) if c.serial.is_some() => assert_eq!(c, &other_mic()),
        Some(c) => {
            assert!(repeat && !calls.contains(&"calibrated"));
            assert!(c.zero_deg.is_some() && c.ninety_deg == c.zero_deg);
        }
        None => assert!(!repeat && !calls.contains(&"calibrated")),
    }
    let new = s.decisions == json!({"revision": 2});
    let caps: Vec<_> = s
        .captures
        .iter()
        .filter(|c| c.entry.spot_index == Some(1))
        .collect();
    if new {
        assert_eq!(done, 3);
        assert_eq!(s.manifest.error_db, Some(0.5));
        assert!(s.manifest.unfinished.is_empty());
    } else {
        assert!(!calls.contains(&"published"));
        assert_eq!(s.manifest.error_db, repeat.then_some(1.0));
        assert_eq!(
            s.decisions,
            if repeat {
                json!({"revision": 1})
            } else {
                json!({})
            }
        );
        // A crash between the manifest rename and return from stage_sweep
        // may have published exactly one more sweep than the caller saw.
        assert!((done..=done + 1).contains(&s.manifest.unfinished.len()));
        for (i, entry) in s.manifest.unfinished.iter().enumerate() {
            let bytes = fs::read(writer.capture_path(&entry.file)).unwrap();
            let expected = &round(0.5)[i];
            assert_eq!(decode_flac_24bit(&bytes).unwrap().1, expected.samples);
            assert_eq!(entry.target_label, expected.entry.target_label);
        }
    }
    assert_eq!(caps.len(), if repeat || new { 3 } else { 0 });
    for (cap, expected) in caps.iter().zip(round(if new { 0.5 } else { 0.25 })) {
        assert_eq!(cap.entry.target_label, expected.entry.target_label);
        assert_eq!(cap.samples, expected.samples);
    }
    // And it can be saved again.
    let saved = writer.finish().unwrap();
    assert_eq!(Session::open(saved).unwrap().session.captures, s.captures);
}

#[test]
fn every_save_step_survives_disk_full_and_process_death() {
    if let Some(path) = std::env::var_os("FLATFIELD_TEST_SAVE_CHILD") {
        let kill_at = std::env::var("FLATFIELD_TEST_KILL_AT")
            .unwrap()
            .parse()
            .unwrap();
        TRACE.with_borrow_mut(|t| t.kill_at = kill_at);
        record(Path::new(&path)).unwrap();
        panic!("did not reach kill point {kill_at}");
    }

    // Use a private RAM-backed test filesystem on Linux when available.
    // Replaying thousands of directory syncs on a shared build disk is slow.
    let name = format!("flatfield-faults-{}", std::process::id());
    let ram = Path::new("/dev/shm").join(&name);
    let root = if cfg!(target_os = "linux") && fs::create_dir(&ram).is_ok() {
        ram
    } else {
        let dir = std::env::temp_dir().join(name);
        fs::create_dir(&dir).unwrap();
        dir
    };
    let path = root.join("test.flatfield");
    for repeat in [false, true] {
        prepare(&path, repeat);
        TRACE.replace(Trace::default());
        record(&path).unwrap();
        let calls = TRACE.take().calls;
        let mut failures = 0;
        for (i, &call) in calls.iter().enumerate() {
            let n = i + 1;
            for crash in [false, true] {
                fs::remove_dir_all(&root).unwrap();
                fs::create_dir(&root).unwrap();
                prepare(&path, repeat);
                if crash {
                    kill_writer(&path, n, call);
                } else if matches!(call, "create" | "mkdir" | "write" | "rename" | "sync") {
                    TRACE.replace(Trace {
                        fail_at: n,
                        ..Trace::default()
                    });
                    let result = record(&path);
                    assert_eq!(TRACE.take().calls[..n], calls[..n], "operation {n}");
                    let error = result.expect_err("a failed save must never report success");
                    assert!(
                        matches!(&error, SessionError::Io(e) if e.kind() == io::ErrorKind::StorageFull),
                        "lost the full-disk error at {n} ({call}): {error:?}"
                    );
                    no_temps(&root);
                    // A failed create leaves nothing behind.
                    if !path.exists() && !work_dir_for(&path).join("manifest.json").exists() {
                        assert!(!work_dir_for(&path).exists(), "operation {n}");
                    }
                    failures += 1;
                } else {
                    continue;
                }
                check_recovery(&path, repeat, &calls[..n]);
            }
        }
        let count = |name| calls.iter().filter(|&&s| s == name).count();
        eprintln!(
            "repeat={repeat}: {failures} failures ({} creates, {} directory creates, {} writes, {} renames, {} syncs), {} kills including {} after sweeps",
            count("create"),
            count("mkdir"),
            count("write"),
            count("rename"),
            count("sync"),
            calls.len(),
            count("sweep")
        );
        assert_eq!(count("sweep"), 3);
        fs::remove_dir_all(&root).unwrap();
        fs::create_dir(&root).unwrap();
    }
    fs::remove_dir(&root).unwrap();
}

#[test]
fn disk_full_while_writing_a_large_zip_directory_preserves_the_previous_file() {
    let dir = std::env::temp_dir().join(format!("flatfield-pack-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("test.flatfield");
    prepare(&path, true);
    let mut session = Session::open(&path).unwrap().session;
    // Force the ZIP directory itself to spill beyond the file buffer.
    for i in 2..161 {
        let mut cap = session.captures[1].clone();
        cap.entry.file = format!("spot01-right-take{i}.flac");
        cap.entry.take = i;
        session.push_capture(cap);
    }
    TRACE.take();
    session.save(&path).unwrap();
    let calls = TRACE.take().calls;
    prepare(&path, true);
    let original = fs::read(&path).unwrap();
    let mut writes = 0;
    for (i, &call) in calls.iter().enumerate() {
        if call != "write" {
            continue;
        }
        TRACE.replace(Trace {
            fail_at: i + 1,
            ..Trace::default()
        });
        let error = session.save(&path).unwrap_err();
        assert!(
            matches!(&error, SessionError::Io(e) if e.kind() == io::ErrorKind::StorageFull),
            "lost the full-disk error at write {i}: {error:?}"
        );
        no_temps(&dir);
        assert_eq!(fs::read(&path).unwrap(), original);
        writes += 1;
    }
    eprintln!("large archive: {writes} failed writes");
    assert!(writes > 1);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn read_limits_are_checked_before_consuming_the_data() {
    struct NeverRead;
    impl io::Read for NeverRead {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            panic!("read beyond the file budget");
        }
    }
    let mut left = 16 << 20;
    assert!(super::bounded(NeverRead, (80 << 20) + 1, &mut left, true).is_err());
    assert!(super::bounded(NeverRead, (4 << 20) + 1, &mut left, false).is_err());
    for _ in 0..4 {
        let size = 4 << 20;
        let n = super::bounded(io::Read::take(io::repeat(0), size), size, &mut left, false)
            .unwrap()
            .len();
        assert_eq!(n as u64, size);
    }
    assert_eq!(left, 0);
    assert!(super::bounded(NeverRead, 1, &mut left, false).is_err());
    assert!(super::bounded(&b"two"[..], 2, &mut left, true).is_err());
    let mut bytes = io::Cursor::new(Vec::new());
    crate::encode_flac_24bit(&mut bytes, 48_000, &[0.25; 128]).unwrap();
    let mut left = 128;
    crate::flac_io::decode_cap(bytes.get_ref(), &mut left).unwrap();
    assert_eq!(left, 0);
    assert!(crate::flac_io::decode_cap(bytes.get_ref(), &mut left).is_err());
}

#[test]
fn unsupported_try_lock_opens_normally_without_lock() {
    let dir = std::env::temp_dir().join(format!("flatfield-nolock-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let packed = dir.join("packed.flatfield");
    prepare(&packed, true);
    let working = dir.join("working.flatfield");
    prepare(&working, true);
    let _ = AutosaveSession::resume(&working).unwrap();

    TRACE.replace(Trace {
        unsupported_lock: true,
        ..Trace::default()
    });
    let sl = super::SessionLock::acquire(super::lock_path_for(&packed))
        .expect("packed session must open normally when try_lock is Unsupported");
    assert!(!sl.is_locked());
    assert!(!super::lock_path_for(&packed).exists());

    let (auto, opened) = AutosaveSession::resume(&working)
        .expect("work session must resume normally when try_lock is Unsupported");
    assert!(
        !opened
            .recovery_notice
            .as_deref()
            .unwrap_or("")
            .contains("look at only")
    );
    assert!(
        !working
            .with_extension("flatfield.work")
            .join(".lock")
            .exists()
    );
    auto.finish().unwrap();
    assert!(working.is_file());
    TRACE.take();
    // Real contention (WouldBlock) still returns Locked.
    let _held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(super::lock_path_for(&packed))
        .unwrap();
    _held.try_lock().unwrap();
    assert!(matches!(
        super::SessionLock::acquire(super::lock_path_for(&packed)),
        Err(SessionError::Locked(_))
    ));
    drop(_held);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn finish_holds_lock_across_pack_and_work_removal() {
    use std::sync::{Arc, Condvar, Mutex};
    let dir = std::env::temp_dir().join(format!("flatfield-finishlock-{}", std::process::id()));
    for pause_step in ["write", "remove_dir"] {
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("target.flatfield");
        let mut auto = AutosaveSession::create(&target, manifest()).unwrap();
        auto.record_capture(CaptureEntry::noise_floor(None, 1, 48_000), &[0.0; 64])
            .unwrap();

        let paused = Arc::new((Mutex::new(false), Condvar::new()));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (p2, g2, t2) = (Arc::clone(&paused), Arc::clone(&gate), target.clone());
        let worker = std::thread::spawn(move || {
            TRACE.replace(Trace {
                pause_on: Some(pause_step),
                paused: Some(p2),
                gate: Some(g2),
                ..Trace::default()
            });
            auto.finish().unwrap()
        });
        {
            let (pm, pc) = &*paused;
            let mut ready = pm.lock().unwrap();
            while !*ready {
                ready = pc.wait(ready).unwrap();
            }
        }
        let second = AutosaveSession::resume(&t2);
        let _ = {
            let (gm, gc) = &*gate;
            *gm.lock().unwrap() = true;
            gc.notify_all();
        };
        worker.join().unwrap();
        assert!(
            matches!(second, Err(SessionError::Locked(_))),
            "second resume during finish/{pause_step} must fail with Locked, got {second:?}"
        );
    }
    let _ = fs::remove_dir_all(&dir);
}
