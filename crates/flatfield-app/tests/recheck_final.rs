//! Local fixtures only. No sound or native windows.
use egui_kittest::{Harness, kittest::Queryable as _};
use flatfield_app::{FlatfieldApp, Screen, safe_level::LevelReading};
use flatfield_audio::{FakeBackend, SinkGain};
use flatfield_session::{
    AutosaveSession as Auto, CaptureEntry, ChannelLayout, Manifest, RecentSessions, ScenarioKind,
    Session, SessionError, StimulusParams, work_dir_for,
};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

type Ui = Harness<'static, FlatfieldApp>;
struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
impl Dir {
    fn new(tag: &str) -> Self {
        let name = format!("ff-recheck-{}-{tag}", std::process::id());
        let ram = Path::new("/dev/shm").join(&name);
        if cfg!(target_os = "linux") && fs::create_dir(&ram).is_ok() {
            return Self(ram);
        }
        let p = std::env::temp_dir().join(name);
        fs::create_dir(&p).unwrap();
        Self(p)
    }
    fn store(&self, app: &mut FlatfieldApp) {
        app.set_session_store(
            Some(self.0.clone()),
            Some(RecentSessions::at(self.0.join("recent.json"))),
        );
    }
    fn home(&self, be: Arc<FakeBackend>) -> Ui {
        let mut h = Harness::builder()
            .with_size(egui::vec2(1280., 900.))
            .build_eframe(move |cc| FlatfieldApp::new(cc, be, true));
        self.store(h.state_mut());
        wait(&mut h, |h| !h.state().devices_loading());
        h.run_steps(2);
        h
    }
    fn fixture(&self) -> PathBuf {
        let p = self.0.join("Desk.flatfield");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/old_session_2spot.flatfield");
        fs::copy(fixture, &p).unwrap();
        p
    }
}
fn fake() -> Arc<FakeBackend> {
    Arc::new(FakeBackend::delay_gain(0, 1.))
}
fn wait(h: &mut Ui, ok: impl Fn(&Ui) -> bool) {
    let t = Instant::now();
    while !ok(h) {
        assert!(
            t.elapsed().as_secs() < 120,
            "{:?}",
            h.state().error_message()
        );
        h.step();
        std::thread::sleep(Duration::from_millis(5));
    }
}
fn click(h: &mut Ui, s: &str) {
    h.get_by_label(s).click_accesskit();
    h.run_steps(2);
}
fn create(p: &Path) -> Auto {
    let m = Manifest::new(ScenarioKind::Laptop, ChannelLayout::stereo());
    Auto::create(p, m).unwrap()
}
#[test]
fn seeded_histories() {
    use flatfield_dsp::{sweep::SweepParams, timing::RefParams};
    let stim = StimulusParams::standard(
        SweepParams::laptop(48000.),
        RefParams::default_at(48000.),
        1.5,
        -12.,
        -10.,
    );
    let mut h = Dir::new("home").home(fake());
    let mut rng = 1234567u64;
    let mut next = || {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        rng >> 32
    };
    let mut counts = [0; 5];
    for i in 0..1000 {
        let dir = Dir::new(&i.to_string());
        let p = dir.0.join("Desk.flatfield");
        let note = dir.0.join("Desk.flatfield.notes.tmp");
        fs::write(&note, b"mine").unwrap();
        let lock = flatfield_session::lock_path_for(&dir.0.join("Desk 2.flatfield"));
        fs::write(&lock, b"journal").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&note, dir.0.join("Desk.flatfield.tmp-link")).unwrap();
        let mut a = create(&p);
        let mut n = 0;
        for step in 0..2 + next() % 5 {
            assert!(matches!(Auto::resume(&p), Err(SessionError::Locked(_))));
            if step == 0 || next() % 2 == 0 {
                n += 1;
                a.record_capture(
                    CaptureEntry::sweep(1, "Left", vec![0], n, 48000, stim),
                    &[0.25; 128],
                )
                .unwrap();
            }
            let d = serde_json::json!({"correct_up_to_hz":1000+i});
            a.set_scored_decisions(d, Some(i as f64)).unwrap();
            a.update_manifest(|m| m.notes = format!("{i}-{step}"))
                .unwrap();
            if step == 0 || next() % 2 == 0 {
                assert_eq!(a.finish().unwrap(), p);
            } else {
                drop(a);
            }
            let opened = Session::open(&p).unwrap().session;
            assert_eq!(opened.manifest.notes, format!("{i}-{step}"));
            assert_eq!(opened.captures.len(), n);
            assert_eq!(opened.decisions["correct_up_to_hz"], 1000 + i);
            a = Auto::resume(&p).unwrap().0;
        }
        a.update_manifest(|m| m.notes = "latest".into()).unwrap();
        drop(a);
        dir.store(h.state_mut());
        h.run_steps(2);
        assert_eq!(h.state().recent_entries()[0].path, p);
        let case = next() as usize % 5;
        counts[case] += 1;
        let trash = dir.0.join(".flatfield-removed");
        if case == 0 {
            // Remove stopped after moving only the archive.
            fs::create_dir_all(trash.join("1-1")).unwrap();
            fs::rename(&p, trash.join("1-1/Desk.flatfield")).unwrap();
        } else {
            click(&mut h, "Remove");
            assert!(!p.exists() && !work_dir_for(&p).exists());
            match case {
                1 => click(&mut h, "Undo"),
                2 => fs::write(&p, b"occupied").unwrap(),
                3 | 4 => {
                    for b in fs::read_dir(&trash).unwrap() {
                        let b = b.unwrap().path();
                        let w = b.join("Desk.flatfield.work");
                        if case == 3 && w.exists() {
                            fs::rename(w, work_dir_for(&p)).unwrap();
                        }
                        if case == 4 {
                            fs::File::open(b)
                                .unwrap()
                                .set_modified(SystemTime::now() - Duration::from_secs(31 * 86400))
                                .unwrap();
                        }
                    }
                }
                _ => unreachable!(),
            }
            if case == 2 {
                click(&mut h, "Undo");
                assert_eq!(fs::read(&p).unwrap(), b"occupied");
            }
        }
        h.state_mut().refresh_recents();
        assert_eq!(fs::read(note).unwrap(), b"mine");
        assert_eq!(fs::read(lock).unwrap(), b"journal");
        if case == 4 {
            assert_eq!(fs::read_dir(trash).unwrap().count(), 0);
            continue;
        }
        let path = &h.state().recent_entries()[0].path;
        let s = Session::open(path).unwrap().session;
        assert_eq!(s.manifest.notes, "latest", "case {case} seed {i}");
        assert_eq!(s.captures.len(), n);
        assert_eq!(s.manifest.error_db, Some(i as f64));
        Auto::resume(path).unwrap().0.finish().unwrap();
        assert!(!work_dir_for(path).exists());
    }
    eprintln!("histories {counts:?}");
}

#[test]
fn keep_personal_recording() {
    let dir = Dir::new("foreign");
    let p = dir.0.join("Desk.flatfield");
    let a = create(&p);
    let song = a.work_dir().join("captures/concert-take-two.flac");
    fs::write(&song, b"personal recording").unwrap();
    a.finish().unwrap();
    assert_eq!(fs::read(song).unwrap(), b"personal recording");
}

fn edit(h: &mut Ui, hz: f64) {
    let mut d = h.state().decisions().clone();
    d.correct_up_to_hz = hz;
    h.state_mut().set_decisions(d);
    h.step();
}
#[test]
fn redirected_save() {
    let dir = Dir::new("redirect");
    let p = dir.fixture();
    drop(Auto::resume(&p).unwrap());
    let mut h = dir.home(fake());
    h.state_mut().open_session(&p);
    fs::write(&p, b"another file").unwrap();
    h.state_mut().finish_autosave();
    let new = dir.0.join("Desk (2).flatfield");
    assert_eq!(h.state().active_session_path(), Some(new.as_path()));
    assert_eq!(h.state().recent_entries()[0].path, new);
    assert!(Auto::resume(&new).is_err());
    h.state_mut().open_session(&new);
    assert_eq!(h.state().screen(), Screen::Review);
    edit(&mut h, 1750.);
    h.state_mut().set_screen(Screen::Export);
    assert_eq!(h.state().screen(), Screen::Export);
    h.state_mut().finish_autosave();
    assert_eq!(
        Session::open(&new).unwrap().session.decisions["correct_up_to_hz"],
        1750.
    );
    drop(h);
    let mut h = dir.home(fake());
    click(&mut h, "Remove");
    click(&mut h, "Undo");
    assert_eq!(h.state().recent_entries()[0].path, new);
    assert_eq!(fs::read(p).unwrap(), b"another file");
}

#[test]
fn export_again() {
    let dir = Dir::new("export");
    let mut h = dir.home(fake());
    h.state_mut().open_session(dir.fixture());
    wait(&mut h, |h| h.state().solved_review().is_some());
    let s = h.state().solved_review().unwrap().clone();
    let ctx = h.ctx.clone();
    let e = h.state_mut().export_state_mut();
    e.set_parent_folder(&dir.0);
    e.set_name("Desk");
    let start = Instant::now();
    while !e.is_ready_for(&s) {
        assert!(start.elapsed().as_secs() < 240);
        e.poll(&ctx, &s);
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut root = e.folder();
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join(".flatfield-files"), "README.md\n").unwrap();
    fs::write(root.join("README.md"), b"legacy").unwrap();
    for i in 0..3 {
        assert!(e.save_all(&ctx, &s));
        while e.is_saving() {
            assert!(start.elapsed().as_secs() < 480);
            e.poll_save(&ctx);
            std::thread::sleep(Duration::from_millis(10));
        }
        let read = |name: &str| fs::read_to_string(root.join(name)).unwrap();
        assert_eq!(read("README (earlier).md"), "legacy");
        if i == 0 {
            e.set_name("Renamed");
            fs::rename(root, e.folder()).unwrap();
            root = e.folder();
            fs::write(root.join("README.md"), b"edited").unwrap();
        } else {
            assert_eq!(read("README (earlier 2).md"), "edited");
            assert!(read("README.md").contains(&s.summary_sentence));
        }
    }
}

#[test]
fn quiet_level() {
    let dir = Dir::new("listen");
    let mut b = FakeBackend::delay_gain(0, 1.);
    b.stop_after_samples = Some(2048);
    let b = Arc::new(b);
    let mut h = dir.home(b.clone());
    h.state_mut().open_session(dir.fixture());
    wait(&mut h, |h| h.state().solved_review().is_some());
    let gain = |g| {
        Some(SinkGain {
            volume: Some(1.),
            mute: Some(false),
            channel_volumes: vec![g, g],
        })
    };
    let mut muted = gain(0.0001).unwrap();
    muted.mute = Some(true);
    assert!(muted.moved_from(&gain(0.0001).unwrap()));
    *b.output_volume.lock().unwrap() = gain(0.0001);
    h.state_mut().assume_level_reading(LevelReading {
        bands: vec![(1000., 72.)],
        calibrated: true,
    });
    h.run_steps(2);
    click(&mut h, "With correction");
    wait(&mut h, |_| !b.loop_peaks.lock().unwrap().is_empty());
    b.loop_peaks.lock().unwrap().clear();
    *b.output_volume.lock().unwrap() = gain(0.001);
    h.run_steps(3);
    click(&mut h, "With correction");
    wait(&mut h, |h| {
        h.state().connected().ready_to_measure().is_err()
            || !b.loop_peaks.lock().unwrap().is_empty()
    });
    assert!(
        b.loop_peaks.lock().unwrap().is_empty(),
        "tenfold increase accepted"
    );
}

#[test]
fn exit_during_solve() {
    let dir = Dir::new("exit");
    let p = dir.fixture();
    for hz in [1650., 2250.] {
        let mut h = dir.home(fake());
        h.state_mut().open_session(&p);
        edit(&mut h, hz);
        assert!(h.state().is_solving());
        eframe::App::on_exit(h.state_mut());
        h.state_mut().finish_autosave();
        let s = Session::open(&p).unwrap().session;
        assert_eq!(s.decisions["correct_up_to_hz"], hz);
        assert_eq!(s.manifest.error_db, None);
    }
}

/// A person's file inside a removed measurement's folder: said by name, brought back by
/// Undo, and never deleted, not even when the removed measurement expires.
#[test]
fn remove_never_loses_a_persons_file() {
    let dir = Dir::new("notes");
    let p = dir.fixture();
    drop(Auto::resume(&p).unwrap());
    let note = work_dir_for(&p).join("notes.txt");
    fs::write(&note, b"personal").unwrap();
    let mut h = dir.home(fake());
    click(&mut h, "Remove");
    assert!(h.query_by_label_contains("notes.txt").is_some());
    click(&mut h, "Undo");
    assert_eq!(fs::read(&note).unwrap(), b"personal");
    click(&mut h, "Remove");
    let trash = dir.0.join(".flatfield-removed");
    for b in fs::read_dir(&trash).unwrap() {
        let old = SystemTime::now() - Duration::from_secs(31 * 86400);
        let b = fs::File::open(b.unwrap().path()).unwrap();
        b.set_modified(old).unwrap();
    }
    dir.store(h.state_mut());
    h.state_mut().refresh_recents();
    assert_eq!(fs::read_dir(&trash).unwrap().count(), 1, "the rest expired");
    let kept: Vec<_> = fs::read_dir(&trash)
        .unwrap()
        .map(|b| b.unwrap().path().join("Desk.flatfield.work/notes.txt"))
        .filter(|n| n.exists())
        .collect();
    assert_eq!(kept.len(), 1, "expiry keeps it");
    assert_eq!(fs::read(&kept[0]).unwrap(), b"personal");
}
