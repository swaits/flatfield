//! Independent regressions for Home, recovery, and the Listen gate. No device I/O.
use egui::Vec2;
use egui_kittest::{Harness, kittest::Queryable as _};
use flatfield_app::{FlatfieldApp, RecentSessions, safe_level::LevelReading};
use flatfield_audio::{
    AudioError, Backend, Capture, DeviceInfo, FakeBackend, ListenStreamRequest, PlayRecordRequest,
    RecordRequest, Result,
};
use flatfield_session::{SessionLock, lock_path_for, work_dir_for};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

struct Scratch(PathBuf);
impl Scratch {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("review-final-{tag}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
    fn fixture(&self) -> PathBuf {
        let p = self.0.join("Desk.flatfield");
        fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/old_session_2spot.flatfield"),
            &p,
        )
        .unwrap();
        p
    }
    fn home(&self) -> Harness<'static, FlatfieldApp> {
        let recents = RecentSessions::at(self.0.join("recent.json"));
        let dir = self.0.clone();
        let mut h = Harness::builder()
            .with_size(Vec2::new(1280., 900.))
            .build_eframe(move |cc| {
                let mut app = FlatfieldApp::new(cc, Arc::new(ChangedVolume), true);
                app.set_session_store(Some(dir), Some(recents));
                app
            });
        h.run_steps(3);
        h
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn remove(h: &mut Harness<'_, FlatfieldApp>) {
    h.get_by_label("Remove").click();
    h.run_steps(3);
}

#[test]
fn stale_recent_cannot_trash_a_replacement() {
    let dir = Scratch::new("stale");
    let p = dir.fixture();
    let mut h = dir.home();
    fs::write(&p, b"personal").unwrap();
    remove(&mut h);
    assert_eq!(fs::read(&p).unwrap(), b"personal");
}

#[test]
fn remove_preserves_foreign_work_neighbor() {
    let dir = Scratch::new("neighbor");
    let work = work_dir_for(&dir.fixture());
    fs::create_dir(&work).unwrap();
    let note = work.join("notes.txt");
    fs::write(&note, b"personal").unwrap();
    let mut h = dir.home();
    remove(&mut h);
    assert_eq!(fs::read(note).unwrap(), b"personal");
}

#[test]
fn remove_respects_another_writer() {
    let dir = Scratch::new("locked");
    let p = dir.fixture();
    let _writer = SessionLock::acquire(lock_path_for(&p)).unwrap();
    let mut h = dir.home();
    remove(&mut h);
    assert!(p.is_file(), "Home moved a live writer's session");
}

#[test]
fn cleanup_preserves_unowned_work_tree() {
    let dir = Scratch::new("prune");
    let bucket = dir.0.join(".flatfield-removed/123-4");
    let work = bucket.join("Desk.flatfield.work");
    fs::create_dir_all(&work).unwrap();
    let note = work.join("notes.txt");
    fs::write(&note, b"personal").unwrap();
    fs::File::open(bucket)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(31 * 86400))
        .unwrap();
    let _h = dir.home();
    assert_eq!(fs::read(note).unwrap(), b"personal");
}

struct ChangedVolume;
impl Backend for ChangedVolume {
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        FakeBackend::delay_gain(0, 1.).devices()
    }
    fn play_record(&self, _: &str, _: &str, _: PlayRecordRequest) -> Result<Capture> {
        unreachable!()
    }
    fn record(&self, _: &str, _: RecordRequest) -> Result<Capture> {
        unreachable!()
    }
    fn play_listen(&self, _: &str, _: ListenStreamRequest) -> Result<()> {
        Err(AudioError::Backend("Playback stopped because the volume changed. Check the volume on the Level page before listening again.".into()))
    }
}

fn until(
    h: &mut Harness<'_, FlatfieldApp>,
    condition: impl Fn(&Harness<'_, FlatfieldApp>) -> bool,
) {
    let start = Instant::now();
    while !condition(h) {
        assert!(
            start.elapsed() < Duration::from_secs(120),
            "{:?}",
            h.state().error_message()
        );
        h.step();
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn listen_volume_trip_must_invalidate_level() {
    let dir = Scratch::new("listen");
    let p = dir.fixture();
    let mut h = dir.home();
    until(&mut h, |h| !h.state().devices_loading());
    h.state_mut().open_session(&p);
    until(&mut h, |h| h.state().solved_review().is_some());
    h.state_mut().assume_level_reading(LevelReading {
        bands: vec![(1000., 72.)],
        calibrated: true,
    });
    h.run_steps(3);
    h.get_by_label("With correction").click_accesskit();
    until(&mut h, |h| {
        h.query_by_label_contains("Playback stopped because")
            .is_some()
    });
    assert!(
        h.state().connected().ready_to_measure().is_err(),
        "Playback can immediately restart at changed volume"
    );
}

#[test]
fn score_and_export_preserve_unrelated_files() {
    use flatfield_export::{FormatId, read_back_response_db};
    let dir = Scratch::new("export");
    let p = dir.fixture();
    let mut h = dir.home();
    until(&mut h, |h| !h.state().devices_loading());
    h.state_mut().open_session(&p);
    until(&mut h, |h| h.state().solved_review().is_some());
    let s = h.state().solved_review().unwrap().clone();
    let mut sum = 0.;
    for sp in &s.speaker_plots {
        let (lo, hi) = sp.scored_range.unwrap();
        let indices: Vec<_> = sp
            .overall_measured
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                (p.y.is_finite() && (lo.log10()..=hi.log10()).contains(&p.x)).then_some(i)
            })
            .collect();
        let rms = |y: &dyn Fn(usize) -> f64| {
            (indices
                .iter()
                .map(|&i| (y(i) + sp.correction[i].y - sp.target_curve[i].y).powi(2))
                .sum::<f64>()
                / indices.len() as f64)
                .sqrt()
        };
        let miss = rms(&|i| sp.overall_measured[i].y);
        assert!((miss - sp.miss_after_db).abs() < 1e-8);
        sum += miss * miss;
        let spots: Vec<_> = sp.spot_curves.iter().map(|c| rms(&|i| c[i].y)).collect();
        eprintln!(
            "{} {lo}..{hi}, rms {miss}, spots {spots:?}, {}",
            sp.name, sp.loudness
        );
    }
    let score = (sum / s.speaker_plots.len() as f64).sqrt();
    assert!((s.session_miss().1 - score).abs() < 1e-8);
    eprintln!(
        "{} gain {} / {}",
        s.summary_sentence, s.exported_gain_db, s.exported_gain_restored_db
    );
    let ctx = h.ctx.clone();
    let export = h.state_mut().export_state_mut();
    export.set_parent_folder(&dir.0);
    export.set_name("Desk");
    let start = Instant::now();
    while !export.is_ready_for(&s) {
        assert!(start.elapsed().as_secs() < 240);
        export.poll(&ctx, &s);
        std::thread::sleep(Duration::from_millis(10));
    }
    let root = export.folder();
    fs::create_dir_all(root.join("Notes")).unwrap();
    let notes = root.join("Notes/draft.txt");
    fs::write(&notes, b"personal").unwrap();
    fs::write(root.join(".flatfield-files"), "Notes/draft.txt\n").unwrap();
    assert!(export.save_all(&ctx, &s));
    while export.is_saving() {
        assert!(start.elapsed().as_secs() < 360);
        export.poll_save(&ctx);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(export.readme().contains(&s.summary_sentence));
    let names: Vec<_> = s.speaker_plots.iter().map(|p| p.name.clone()).collect();
    let grid = flatfield_export::log_grid_48ppo(100., 16000.);
    for result in export.results() {
        let mut profile = export
            .profiles()
            .iter()
            .find(|p| p.id == result.profile_id)
            .unwrap()
            .clone();
        let saved = result.outcome.as_ref().unwrap();
        assert!(saved.verification.as_ref().unwrap().passed);
        eprintln!("{} gain {}", profile.id, saved.output_gain_db);
        for rate in [44100, 48000, 96000] {
            profile.constraints.sample_rate = f64::from(rate);
            let paths = &saved.written_files;
            let files = if profile.format == FormatId::Convolver {
                let Some(wav) = paths.iter().find(|p| {
                    p.extension().is_some_and(|x| x == "wav")
                        && flatfield_export::fir::read_wav(p).unwrap().0 == rate
                }) else {
                    continue;
                };
                std::slice::from_ref(wav)
            } else {
                paths.as_slice()
            };
            let curves = read_back_response_db(&profile, files, &names, &grid).unwrap();
            let mut sq = 0.;
            let mut n = 0;
            for (i, curve) in curves.iter().enumerate() {
                let expected = s.primary.correction.response_db(i, 48000., &grid);
                let avg = curve.iter().zip(&expected).map(|(a, b)| a - b).sum::<f64>()
                    / grid.len() as f64;
                for (a, b) in curve.iter().zip(&expected) {
                    sq += (a - b - avg).powi(2);
                    n += 1;
                }
            }
            eprintln!(
                "{} {rate} shape RMS {}",
                profile.id,
                (sq / f64::from(n)).sqrt()
            );
        }
    }
    assert_eq!(fs::read(notes).unwrap(), b"personal");
}

#[test]
fn edited_packed_session_keeps_reviews_score() {
    let dir = Scratch::new("score");
    let p = dir.fixture();
    let mut h = dir.home();
    until(&mut h, |h| !h.state().devices_loading());
    h.state_mut().open_session(&p);
    let mut d = h.state().decisions().clone();
    d.correct_up_to_hz = 1500.;
    h.state_mut().set_decisions(d);
    until(&mut h, |h| {
        h.state()
            .solved_review()
            .is_some_and(|s| s.decisions.correct_up_to_hz == 1500.)
    });
    let score = h.state().solved_review().unwrap().session_miss().1;
    h.state_mut().set_screen(flatfield_app::Screen::Export);
    h.state_mut().finish_autosave();
    let saved = flatfield_session::Session::open(p).unwrap().session;
    assert_eq!(saved.decisions["correct_up_to_hz"], 1500.);
    assert_eq!(saved.manifest.error_db, Some(score));
}

#[test]
fn interrupted_undo_cannot_silently_restore_an_older_version() {
    use flatfield_session::{AutosaveSession, Session};
    let dir = Scratch::new("undo");
    let p = dir.fixture();
    let (mut a, _) = AutosaveSession::resume(&p).unwrap();
    a.update_manifest(|m| m.notes = "new".into()).unwrap();
    drop(a);
    remove(&mut dir.home());
    let trash = dir.0.join(".flatfield-removed");
    let boxes = fs::read_dir(trash).unwrap();
    for b in boxes {
        let archive = b.unwrap().path().join("Desk.flatfield");
        if archive.exists() {
            fs::rename(archive, &p).unwrap();
        }
    }
    // Restart after Undo's first rename, before its second.
    let h = dir.home();
    let old = Session::peek_manifest(&p).unwrap().notes != "new";
    assert!(!old || h.state().recovery_notice().is_some());
}
