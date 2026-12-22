use super::*;
use crate::review::TargetPreset;
use crate::session_io::*;
use crate::views::measure::level::*;
use flatfield_audio::level::band_centers;
use flatfield_audio::{Instruction, MeasureRequest, NOMINAL_SENSITIVITY_DBFS};
use flatfield_dsp::timing::RefParams;
use flatfield_session::{ChannelLayout, Manifest, Session, work_dir_for};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

/// 2.3's gap: a UMIK-2 whose volume nothing checks (raw ALSA) reads as uncalibrated
/// with its margin; where it is checked (PipeWire) the request is exactly main's.
#[test]
fn umik2_is_trusted_only_where_its_volume_is_checked() {
    let cal =
        Calibration::parse_bytes(include_bytes!("../../tests/fixtures/umik2_8199999.txt")).unwrap();
    let bands = band_centers(50.0, 20_000.0);
    let req = |checked| {
        level_request_in_bands(
            "o".into(),
            "pipewire:NODE=alsa_input.usb-miniDSP_UMIK-2".into(),
            0,
            Some(&cal),
            bands.clone(),
            crate::safe_level::MicTrust::decide(
                Some(&cal),
                &["pipewire:NODE=alsa_input.usb-miniDSP_UMIK-2"],
                checked,
            ),
        )
    };
    let raw = req(false);
    assert_eq!(raw.sensitivity_dbfs_at_94, NOMINAL_SENSITIVITY_DBFS);
    assert!(!raw.needs_full_mic_volume);
    assert_eq!(raw.ear_limit_spl, 79.0);
    let pw = req(true);
    // main (3183701): these two lines, unchanged.
    let main_sens =
        crate::safe_level::trusted_sensitivity(&cal).unwrap_or(NOMINAL_SENSITIVITY_DBFS);
    let main_full = crate::safe_level::needs_full_mic_volume(Some(&cal));
    assert_eq!(pw.sensitivity_dbfs_at_94.to_bits(), main_sens.to_bits());
    assert_eq!(pw.needs_full_mic_volume, main_full);
    assert!(main_full, "a UMIK-2 is trusted on Linux");
    assert_eq!(
        pw.cal_db, raw.cal_db,
        "per-band corrections apply either way"
    );
    assert_eq!(pw.ear_limit_spl, 85.0);
}
use flatfield_audio::level::{BandReading, LevelJudge};
use flatfield_dsp::curves::HouseCurve;

/// A fake whose device listing can crash once and whose sweeps play until
/// stopped, then take 150 ms to fall silent.
struct Stubborn {
    fake: flatfield_audio::FakeBackend,
    crash_listing: AtomicBool,
    playing: Arc<AtomicBool>,
}

impl Backend for Stubborn {
    fn devices(&self) -> flatfield_audio::Result<Vec<DeviceInfo>> {
        let crash = self.crash_listing.swap(false, Ordering::SeqCst);
        assert!(!crash, "forced device listing failure");
        self.fake.devices()
    }
    fn play_record(
        &self,
        _: &str,
        _: &str,
        req: flatfield_audio::PlayRecordRequest,
    ) -> flatfield_audio::Result<Capture> {
        self.playing.store(true, Ordering::SeqCst);
        while !req.stop.is_stopped() {
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(Duration::from_millis(150));
        self.playing.store(false, Ordering::SeqCst);
        Ok(Capture {
            samples: Vec::new(),
            input_sample_rate: req.sample_rate,
            output_sample_rate: req.sample_rate,
            playback_start: 0,
            stopped: true,
        })
    }
    fn record(
        &self,
        input: &str,
        req: flatfield_audio::RecordRequest,
    ) -> flatfield_audio::Result<Capture> {
        self.fake.record(input, req)
    }
    fn play_loop(
        &self,
        output: &str,
        input: &str,
        req: flatfield_audio::LoopStreamRequest,
        on_chunk: &mut dyn FnMut(&[f64]),
    ) -> flatfield_audio::Result<()> {
        self.fake.play_loop(output, input, req, on_chunk)
    }
}

fn stubborn(crash_listing: bool) -> (Stubborn, Arc<AtomicBool>) {
    let playing = Arc::new(AtomicBool::new(false));
    let fake = flatfield_audio::FakeBackend::delay_gain(240, 0.1);
    let crash_listing = AtomicBool::new(crash_listing);
    let playing2 = Arc::clone(&playing);
    let backend = Stubborn {
        fake,
        crash_listing,
        playing: playing2,
    };
    (backend, playing)
}

/// Review 2.5-F2: a device search that crashes says so and offers Try again.
#[test]
fn a_crashed_device_search_offers_try_again() {
    let (backend, _) = stubborn(true);
    let mut h = egui_kittest::Harness::builder()
        .build_eframe(move |cc| FlatfieldApp::new(cc, Arc::new(backend), true));
    let start = Instant::now();
    while h.state().devices_loading() {
        assert!(start.elapsed() < Duration::from_secs(5), "stuck looking");
        std::thread::sleep(Duration::from_millis(5));
        h.step();
    }
    assert!(h.state().error_message().is_some());
    assert_eq!(h.state().retry, Some(Retry::Devices));
    let ctx = h.state().repaint_ctx.clone();
    h.state_mut().try_again(&ctx);
    while h.state().devices_loading() {
        std::thread::sleep(Duration::from_millis(5));
        h.step();
    }
    assert!(h.state().error_message().is_none() && !h.state().devices.is_empty());
}

/// Review 2.5-F3: closing the window mid-sweep waits until the sound has
/// stopped and the measurement is saved, at most a second.
#[test]
fn closing_the_window_mid_sweep_waits_for_silence_and_the_save() {
    let root = std::env::temp_dir().join(format!("flatfield-close-{}", std::process::id()));
    let (backend, playing) = stubborn(false);
    let mut h = fake_measurement(backend, &root);
    let app = h.state_mut();
    app.ensure_autosave().unwrap();
    let path = app.active_session_path.clone().unwrap();
    let ctx = app.repaint_ctx.clone();
    app.start_spot(&ctx);
    while !playing.load(Ordering::SeqCst) {
        app.poll_spot(&ctx);
        std::thread::sleep(Duration::from_millis(2));
    }
    let closing = Instant::now();
    eframe::App::on_exit(app);
    assert!(closing.elapsed() < Duration::from_millis(1100));
    assert!(!playing.load(Ordering::SeqCst), "still playing");
    assert!(path.is_file() && !work_dir_for(&path).exists(), "not saved");
    std::fs::remove_dir_all(root).unwrap();
}

fn fake_measurement(
    backend: impl Backend + 'static,
    root: &Path,
) -> egui_kittest::Harness<'static, FlatfieldApp> {
    use crate::safe_level::{Ceiling, HeldBy};
    use flatfield_dsp::push;
    let builder = egui_kittest::Harness::builder().with_render_cursor(false);
    let builder = if std::env::var_os("FLATFIELD_SHOTS").is_some() {
        builder.wgpu()
    } else {
        builder
    };
    let mut h = builder.build_eframe(move |cc| FlatfieldApp::new(cc, Arc::new(backend), true));
    let app = h.state_mut();
    app.start_new_measurement();
    app.devices = app.backend.devices().unwrap();
    let _ = app
        .connected
        .reconcile(&app.devices, &[], app.scenario(), false);
    app.assume_level_reading(crate::safe_level::LevelReading {
        bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
        calibrated: false,
    });
    app.set_countdown_s(0.0);
    app.set_session_store(Some(root.to_path_buf()), None);
    app.screen = Screen::Measure;
    let n = push::centres().len();
    app.set_safe_ceiling(
        ["Left", "Right"]
            .map(|name| Ceiling {
                label: name.to_string(),
                db: vec![push::CEILING_DB; n],
                held_by: vec![HeldBy::Hard; n],
                probe: push::Limits::new(),
            })
            .to_vec(),
    );
    h
}

fn run_measurement(app: &mut FlatfieldApp) {
    let ctx = app.repaint_ctx.clone();
    app.start_spot(&ctx);
    let start = Instant::now();
    while app.is_measuring() {
        assert!(start.elapsed() < Duration::from_secs(120), "spot timed out");
        app.poll_spot(&ctx);
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn full_disk_gives_a_plain_message() {
    let err = SessionError::Io(std::io::ErrorKind::StorageFull.into());
    let message = save_error(&err);
    assert!(message.contains("disk is full") && message.contains("try again"));
    assert!(!message.contains("error"));
}

#[test]
fn saves_the_channel_mode_review_choices_and_each_changed_level() {
    use crate::review::ChannelModeChoice;
    let root = std::env::temp_dir().join(format!("flatfield-settings-{}", std::process::id()));
    let mut h = fake_measurement(flatfield_audio::FakeBackend::delay_gain(240, 0.1), &root);
    let app = h.state_mut();
    let mut choices = app.decisions().clone();
    choices.channel_mode = ChannelModeChoice::PerSpeaker;
    choices.bass_db = 2.0;
    choices.treble_tilt_db_per_oct = -0.5;
    choices.correct_up_to_hz = 12_500.0;
    app.review.set_decisions(choices);
    for digital_dbfs in [-28., -25., -25., -22.] {
        app.connected
            .record_level(LevelUpdate {
                bands: vec![1_000.],
                noise_spl: vec![30.],
                level_spl: vec![Some(65.)],
                t_s: 3.,
                assessment: Some(flatfield_dsp::level::LevelAssessment {
                    instruction: Instruction::Good,
                    reading_spl: Some(65.0),
                    bands: vec![],
                    usable: true,
                }),
                digital_dbfs,
                quieter_db: 0.0,
                ended: None,
            })
            .unwrap();
        app.ensure_autosave().unwrap();
    }
    let path = app.active_session_path.clone().unwrap();
    let checkpoint = Session::open(&path).unwrap().session;
    assert_eq!(
        checkpoint.decisions,
        serde_json::to_value(app.decisions()).unwrap()
    );
    let mut changed = app.decisions().clone();
    changed.max_boost_db = 3.0;
    app.review.set_decisions(changed);
    app.finish_autosave();
    let packed = Session::open(&path).unwrap().session;
    assert_eq!(
        packed.decisions,
        serde_json::to_value(app.decisions()).unwrap()
    );
    assert_eq!(packed.manifest.level.as_ref().unwrap().digital_dbfs, -22.);
    assert_eq!(
        packed
            .manifest
            .level_history
            .iter()
            .map(|l| l.digital_dbfs)
            .collect::<Vec<_>>(),
        [-28., -25.]
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn unreadable_saved_choices_do_not_open_with_defaults() {
    let root = std::env::temp_dir().join(format!("flatfield-bad-settings-{}", std::process::id()));
    let path = root.join("saved.flatfield");
    let mut session = Session::new(Manifest::new(ScenarioKind::Laptop, ChannelLayout::stereo()));
    session.decisions = serde_json::json!({"channel_mode":"unreadable"});
    session.save(&path).unwrap();
    let Err(message) = read_session(path) else {
        panic!("opened damaged settings")
    };
    assert!(message.contains("settings"));
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_failed_sweep_save_never_counts_as_measured() {
    let root = std::env::temp_dir().join(format!("flatfield-sweep-{}", std::process::id()));
    let fake = flatfield_audio::FakeBackend::delay_gain(240, 0.1);
    let mut h = fake_measurement(fake, &root);
    let app = h.state_mut();
    app.ensure_autosave().unwrap();
    let path = app.active_session_path.clone().unwrap();
    // No new file can be made in a read-only folder.
    use std::os::unix::fs::PermissionsExt as _;
    let captures = work_dir_for(&path).join("captures");
    let mode = |m| std::fs::Permissions::from_mode(m);
    std::fs::set_permissions(&captures, mode(0o555)).unwrap();
    run_measurement(app);
    assert_eq!(app.measured_spots(), 0);
    assert!(app.error_message().unwrap().contains("save"));
    assert_eq!(app.retry, Some(Retry::Measure));
    assert!(Session::open(&path).unwrap().session.captures.is_empty());
    std::fs::set_permissions(&captures, mode(0o755)).unwrap();
    app.finish_autosave();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn a_partial_round_is_saved_but_does_not_change_reopened_curves_or_limits() {
    use flatfield_dsp::sim::Rng;
    use flatfield_dsp::{sweep::Sweep, timing::StimulusPlan};
    let _pool_guard = crate::review::pool_test_read();
    let root = std::env::temp_dir().join(format!("flatfield-partial-{}", std::process::id()));
    let saved = Arc::new(OnceLock::<PathBuf>::new());
    let path_in_loop = Arc::clone(&saved);
    let observed = Arc::new(OnceLock::new());
    let seen = Arc::clone(&observed);
    let count = AtomicUsize::new(0);
    let fake = flatfield_audio::FakeBackend::with_closure(move |played| {
        let k = count.fetch_add(1, Ordering::SeqCst);
        // A delayed loopback. Make the extra Left sweep 3 dB quieter so
        // including it in the saved curve would be easy to detect (6 dB is a
        // volume change: the sweep guard ends the run there).
        let gain = if k == 3 { 0.0708 } else { 0.1 };
        let mut y = vec![0.0; 240];
        y.extend(played.iter().map(|s| gain * s));
        if k >= 4 {
            if k == 4 {
                let s = Session::open(path_in_loop.get().unwrap()).unwrap().session;
                seen.set(s.manifest.unfinished).unwrap();
            }
            // The timing chirp is obscured on every retry of Right in round 2.
            let base = MeasureRequest::new("out", "in");
            let sweep = Sweep::new(base.preset.params(48_000.0, 1.0));
            let plan = StimulusPlan::new(
                1,
                0,
                0,
                &sweep,
                &RefParams::default_at(48_000.0),
                base.tail_s,
            );
            let mut noise = Rng::new(k as u64);
            for sample in y.iter_mut().take(plan.sweep_pos) {
                *sample += noise.gaussian();
            }
        }
        y
    });
    let mut h = fake_measurement(fake, &root);
    let app = h.state_mut();
    app.ensure_autosave().unwrap();
    let path = app.active_session_path.clone().unwrap();
    saved.set(path.clone()).unwrap();
    run_measurement(app);
    assert_eq!(app.error_message(), None);
    let pending = observed.get().unwrap();
    assert_eq!(pending.len(), 4);
    assert_eq!(
        (pending[3].target_label.as_str(), pending[3].take),
        ("Left", 2)
    );
    assert_eq!(app.loop_view_of(0).unwrap().rounds, 1);
    let live = app.spot_measurement(0).unwrap().clone();
    let learned = app.decisions().proven.clone();
    assert!(!learned.is_empty());
    let checkpoint = Session::open(&path).unwrap().session;
    assert_eq!(checkpoint.captures.len(), 3);
    assert!(checkpoint.captures.iter().all(|c| c.entry.take == 1));
    let d: Decisions = serde_json::from_value(checkpoint.decisions).unwrap();
    assert_eq!(d.proven, learned);
    app.finish_autosave();
    app.open_session(&path);
    assert_eq!(app.error_message(), None);
    assert_eq!(app.decisions().proven, learned);
    let after = app.spot_measurement(0).unwrap();
    assert_eq!(after.curves.len(), live.curves.len());
    for (a, b) in live.curves.iter().zip(&after.curves) {
        assert_eq!(a.label, b.label);
        assert_eq!(a.curve.uncalibrated_db.len(), b.curve.uncalibrated_db.len());
        for (x, y) in a.curve.uncalibrated_db.iter().zip(&b.curve.uncalibrated_db) {
            assert!(
                (x - y).abs() < 0.1,
                "{} differs by {} dB after reopening",
                a.label,
                x - y
            );
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn cannot_start_a_measurement_without_its_save_folder() {
    let root = std::env::temp_dir().join(format!("flatfield-denied-{}", std::process::id()));
    std::fs::write(&root, "not a folder").unwrap();
    let mut h = egui_kittest::Harness::builder().build_eframe(|cc| {
        FlatfieldApp::new(
            cc,
            Arc::new(flatfield_audio::FakeBackend::delay_gain(240, 0.1)),
            true,
        )
    });
    let app = h.state_mut();
    app.start_new_measurement();
    app.devices = app.backend.devices().unwrap();
    let _ = app
        .connected
        .reconcile(&app.devices, &[], app.scenario(), false);
    app.assume_level_reading(crate::safe_level::LevelReading {
        bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
        calibrated: false,
    });
    app.set_session_store(Some(root.clone()), None);
    app.start_spot(&app.repaint_ctx.clone());
    std::fs::remove_file(&root).unwrap();
    assert!(!app.is_measuring());
    assert_eq!(app.measured_spots(), 0);
    assert!(app.error_message().unwrap().contains("save"));
    assert_eq!(app.retry, Some(Retry::Measure));
}

#[test]
fn packing_failure_offers_retry_and_keeps_the_autosave() {
    let root = std::env::temp_dir().join(format!("flatfield-retry-{}", std::process::id()));
    let path = root.join("retry.flatfield");
    let mut h = egui_kittest::Harness::builder().build_eframe(|cc| {
        FlatfieldApp::new(
            cc,
            Arc::new(flatfield_audio::FakeBackend::delay_gain(240, 0.1)),
            true,
        )
    });
    let app = h.state_mut();
    let auto = AutosaveSession::create(&path, app.build_session_manifest()).unwrap();
    app.active_session_path = Some(path.clone());
    app.autosave = Some(Arc::new(Mutex::new(auto)));
    // Prevent promotion of the packed file (a file in its way would only move it to a free name).
    use std::os::unix::fs::PermissionsExt as _;
    let mode = |m| std::fs::set_permissions(&root, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o555);
    app.start_packing();
    // The worker can finish after the person has already started another measurement.
    app.start_new_measurement();
    app.wait_for_packing(None);
    assert!(app.error_message().unwrap().contains("save"));
    assert!(app.retry.is_some());
    assert!(Session::open(work_dir_for(&path)).is_ok());
    mode(0o755);
    app.try_again(&app.repaint_ctx.clone());
    app.wait_for_packing(None);
    assert!(path.is_file());
    assert!(app.active_session_path.is_none());
    assert!(!work_dir_for(&path).exists());
    assert!(app.error_message().is_none());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn stereo_requires_a_pair_even_when_the_sub_plays_with_it() {
    let mut h = egui_kittest::Harness::builder().build_eframe(|cc| {
        FlatfieldApp::new(
            cc,
            Arc::new(flatfield_audio::FakeBackend::delay_gain(240, 0.1)),
            true,
        )
    });
    let app = h.state_mut();
    app.start_new_measurement();
    app.kind = ScenarioKind::StereoRoom;
    app.sub_count = Some(1);
    app.screen = Screen::Connect;
    app.devices = app.backend.devices().unwrap();
    let sc = app.scenario();
    app.connected.reconcile(&app.devices, &[], sc, false);
    let output = app.devices.iter().position(|d| d.is_output).unwrap();
    for channels in [2, 8, 1] {
        app.devices[output].max_channels = channels;
        assert_eq!(app.primary(false).unwrap().1, channels >= 2);
        if channels >= 2 {
            assert_eq!(
                app.spot_channels()
                    .iter()
                    .map(|c| c.index)
                    .collect::<Vec<_>>(),
                [0, 1]
            );
        }
    }
    assert_eq!(app.level_bands().first(), Some(&31.5));
    assert!(app.device_hint().contains("two channels"));
}

/// Flat speaker reading `level` dB SPL in every band over a quiet room.
fn judge_flat(level: f64) -> Instruction {
    let readings: Vec<BandReading> = band_centers(50.0, 20_000.0)
        .into_iter()
        .map(|fc| BandReading {
            center_hz: fc,
            level_spl: level,
            noise_spl: 25.0,
        })
        .collect();
    LevelJudge::new(LEVEL_TARGETS).assess(&readings).instruction
}

/// A session on disk of `kind`, opened in a fresh app with its own folders.
fn opened(
    path: &std::path::Path,
    dir: &std::path::Path,
) -> egui_kittest::Harness<'static, FlatfieldApp> {
    let backend = Arc::new(flatfield_audio::FakeBackend::delay_gain(240, 0.1));
    let sessions = dir.join("sessions");
    let recents = RecentSessions::at(dir.join("recent.json"));
    let mut h = egui_kittest::Harness::builder().build_eframe(move |cc| {
        let mut a = FlatfieldApp::new(cc, backend, true);
        a.set_session_store(Some(sessions), Some(recents));
        a
    });
    h.state_mut().open_session(path);
    assert_eq!(h.state().error_message(), None);
    h
}

/// Fault 38: a Stereo room session reopened and saved again is stored as Stereo
/// room, and its export is named for a Stereo room even with the Harman room
/// sound chosen.
#[test]
fn session_kind_survives_save_reopen_save() {
    let dir =
        std::env::temp_dir().join(format!("flatfield-app-session-kind-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    for (kind, title) in [
        (ScenarioKind::StereoRoom, "Stereo room"),
        (ScenarioKind::Stereo, "Stereo"),
    ] {
        let first = dir.join(format!("{kind:?}-1.flatfield"));
        Session::new(Manifest::new(kind, ChannelLayout::stereo()))
            .save(&first)
            .expect("save");
        let mut path = first;
        for round in 2..4 {
            let mut h = opened(&path, &dir);
            let app = h.state_mut();
            let mut d = app.decisions().clone();
            d.target = TargetPreset::from_curve(HouseCurve::HarmanRoom);
            app.set_decisions(d);
            assert_eq!(app.scenario(), Scenario::Stereo);
            let name = app.export_state().name().to_string();
            assert!(name.ends_with(title), "{kind:?}: export named {name:?}");
            // Saved again as a new file, from what the app holds.
            let manifest = app.build_session_manifest();
            assert_eq!(manifest.scenario, kind, "round {round}");
            path = dir.join(format!("{kind:?}-{round}.flatfield"));
            Session::new(manifest).save(&path).expect("save again");
            assert_eq!(
                Session::open(&path)
                    .expect("reopen")
                    .session
                    .manifest
                    .scenario,
                kind
            );
        }
        // Starting afresh offers what the picker shows, and saves that.
        let mut h = opened(&path, &dir);
        h.state_mut().start_new_measurement();
        assert_eq!(
            h.state().build_session_manifest().scenario,
            ScenarioKind::Stereo
        );
        assert!(h.state().export_state().name().ends_with("Stereo"));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The window drawn on the meter and the Good decision are the same
/// thing: every reading inside it says Good, none outside does.
#[test]
fn drawn_target_window_is_exactly_the_good_range() {
    let (lo, hi) = level_window();
    assert!((hi - lo - 2.0 * LEVEL_GOOD_DB).abs() < 1e-9);
    for k in 0..=200 {
        let level = 60.03 + f64::from(k) * 0.1;
        let good = judge_flat(level) == Instruction::Good;
        let inside = level >= lo && level <= hi;
        assert_eq!(good, inside, "{level} dB: good={good} inside={inside}");
    }
}

/// The hotplug watcher is the app's: once the app is gone, so is its thread.
#[test]
fn the_device_watcher_ends_with_the_app() {
    let changed = Arc::new(AtomicBool::new(false));
    let watcher = spawn_device_watcher(&changed, egui::Context::default());
    drop(changed);
    let ended = watcher.wait(Some(Instant::now() + Duration::from_secs(3)));
    assert!(
        ended.is_some(),
        "the watcher still runs after its app is gone"
    );
}

#[test]
fn device_problems_and_late_pass_name_the_next_step() {
    let root = std::env::temp_dir().join(format!("flatfield-extra-pass-{}", std::process::id()));
    let (backend, playing) = stubborn(false);
    let mut h = fake_measurement(backend, &root);
    let capture = |h: &mut egui_kittest::Harness<'_, FlatfieldApp>, name: &str| {
        if let Some(d) = std::env::var_os("FLATFIELD_SHOTS") {
            std::fs::create_dir_all(&d).unwrap();
            for (w, height) in [(1280., 800.), (960., 600.), (390., 844.)] {
                h.set_size(egui::vec2(w, height));
                h.run_steps(4);
                h.render()
                    .unwrap()
                    .save(Path::new(&d).join(format!("{name}-{w}.png")))
                    .unwrap();
            }
        }
    };
    for (name, err) in [
        ("same-name", AudioError::AmbiguousDevice("hw:1".into())),
        (
            "missing-channel",
            AudioError::ChannelOutOfRange {
                channel: 1,
                channels: 1,
            },
        ),
    ] {
        let msg = h.state().plain_error(&MeasureError::Audio(err));
        assert!(
            msg.contains("Try again") && !msg.contains("hw:") && !msg.contains("output channel"),
            "{msg}"
        );
        h.state_mut().show_error(msg, Some(Retry::Measure));
        capture(&mut h, name);
    }
    let ctx = h.ctx.clone();
    h.state_mut().try_again(&ctx);
    let start = Instant::now();
    while !playing.load(Ordering::SeqCst) {
        assert!(start.elapsed() < Duration::from_secs(10));
        h.step();
    }
    let view = h.state_mut().loop_view(0);
    view.lock().unwrap().rounds = 5;
    h.state_mut().spot_status.as_mut().unwrap().countdown_s = None;
    let time = h.state().measure_guide(false).time;
    capture(&mut h, "extra-pass");
    view.lock().unwrap().work = crate::measure_loop::Work::Combining { rounds: 5 };
    let last_pass = h.state().measure_guide(false).time;
    h.state().trigger_stop();
    eframe::App::on_exit(h.state_mut());
    std::fs::remove_dir_all(root).unwrap();
    assert_ne!(last_pass, time);
    assert_eq!(time, "A little longer: this speaker needs more passes");
}

#[test]
fn second_copy_opens_read_only_with_notice_and_killed_copy_frees_lock() {
    if let Some(target) = std::env::var_os("FLATFIELD_LOCK_CHILD") {
        let _lock = flatfield_session::SessionLock::acquire(flatfield_session::lock_path_for(
            Path::new(&target),
        ))
        .unwrap();
        println!("LOCKED");
        std::thread::park_timeout(Duration::from_secs(60));
        return;
    }

    let dir = std::env::temp_dir().join(format!("flatfield-lock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/old_session_2spot.flatfield");
    let packed = dir.join("packed.flatfield");
    std::fs::copy(&fixture, &packed).unwrap();

    // Two copies on a packed session: second copy opens read-only and says so.
    let h1 = opened(&packed, &dir);
    assert!(!h1.state().is_read_only());
    let mut h2 = opened(&packed, &dir);
    assert!(h2.state().is_read_only());
    assert_eq!(h2.state().measured_spots(), 2);
    let notice = h2.state().recovery_notice().unwrap_or("");
    assert!(
        notice.contains("look at only"),
        "expected read-only notice on second copy, got {notice:?}"
    );
    assert!(h2.state_mut().ensure_autosave().is_err());
    drop(h1);
    drop(h2);

    // Two copies on an active .work session: second copy still opens read-only.
    let work_target = dir.join("working.flatfield");
    std::fs::copy(&packed, &work_target).unwrap();
    let (auto, _) = AutosaveSession::resume(&work_target).unwrap();
    let h3 = opened(&work_target, &dir);
    assert!(h3.state().is_read_only());
    assert_eq!(h3.state().measured_spots(), 2);
    assert!(
        h3.state()
            .recovery_notice()
            .unwrap_or("")
            .contains("look at only")
    );
    drop(h3);
    drop(auto);

    // A killed copy's lock is free again.
    use std::io::BufRead as _;
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "app::tests::second_copy_opens_read_only_with_notice_and_killed_copy_frees_lock",
            "--nocapture",
        ])
        .env("FLATFIELD_LOCK_CHILD", &packed)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let ready = std::io::BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(Result::unwrap)
        .any(|l| l.trim() == "LOCKED");
    assert!(ready, "child never acquired lock");
    let locked_view = opened(&packed, &dir);
    assert!(locked_view.state().is_read_only());
    drop(locked_view);
    child.kill().unwrap();
    let _ = child.wait();

    let after_kill = opened(&packed, &dir);
    assert!(
        !after_kill.state().is_read_only(),
        "killed copy's lock must be free again"
    );
    drop(after_kill);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reopen_restores_every_setting_and_opens_at_the_right_step() {
    use crate::review::{ChannelModeChoice, TargetPreset};
    use flatfield_dsp::{curves::HouseCurve, push};

    let dir = std::env::temp_dir().join(format!("flatfield-reopen-all-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let lvl = |digital_dbfs, spl| flatfield_session::LevelRecord {
        digital_dbfs,
        target_spl: 70.0,
        measured_spl: Some(spl),
        band_centers_hz: vec![1000.0],
        noise_floor_spl: vec![30.0],
    };
    let (lvl_old, lvl_cur) = (lvl(-20.0, 65.0), lvl(-14.0, 70.2));

    // 1. Unfinished Laptop .work opens at Measure on next spot with Review & level history restored.
    let unfinished_path = {
        let mut hm = fake_measurement(flatfield_audio::FakeBackend::delay_gain(240, 0.1), &dir);
        let app = hm.state_mut();
        app.ensure_autosave().unwrap();
        let p = app.active_session_path.clone().unwrap();
        run_measurement(app);
        p
    };
    let mut d = Decisions::for_scenario(ScenarioKind::Laptop);
    d.target = TargetPreset::HarmanRoom;
    d.bass_db = 2.5;
    d.treble_tilt_db_per_oct = -0.8;
    d.max_boost_db = 5.0;
    d.correct_up_to_hz = 8_000.0;
    d.channel_mode = ChannelModeChoice::PerSpeaker;
    d.close_mic_skipped = true;
    d.set_proven(&[("Left".into(), push::Limits::new())], false);
    {
        let (mut auto, _) = AutosaveSession::resume(&unfinished_path).unwrap();
        auto.update_manifest(|m| {
            m.level = Some(lvl_cur.clone());
            m.level_history = vec![lvl_old.clone()];
        })
        .unwrap();
        auto.set_decisions(serde_json::to_value(&d).unwrap())
            .unwrap();
    }

    let h = opened(&unfinished_path, &dir);
    let st = h.state();
    assert_eq!((st.screen(), st.current_spot()), (Screen::Measure, 1));
    assert!(!st.step_unlocked(Screen::Review) && !st.step_unlocked(Screen::Export));
    assert_eq!(st.decisions(), &d);
    assert_eq!(st.saved_level(), Some(&lvl_cur));
    assert_eq!(st.saved_level_history(), std::slice::from_ref(&lvl_old));
    drop(h);

    // 2. Finished Stereo (2 seats, 2 subs) opens at Review and persists Review edits across on_exit.
    let stereo_path = dir.join("stereo.flatfield");
    let mut sm = Manifest::new(ScenarioKind::Stereo, ChannelLayout::stereo());
    sm.has_subwoofer = Some(true);
    sm.subwoofer_count = Some(2);
    sm.spots = crate::spots::stereo_plan(2);
    sm.devices.output = Some(flatfield_session::DeviceRecord {
        plain_name: Some("USB DAC".into()),
        technical_id: Some("dac:0".into()),
        actual_sample_rate_hz: 48_000,
        channels: Some(2),
    });
    sm.level = Some(lvl_cur.clone());
    sm.level_history = vec![lvl_old.clone()];
    let mut sd = Decisions::for_scenario(ScenarioKind::Stereo);
    sd.target = TargetPreset::from_curve(HouseCurve::Flat);
    sd.bass_db = -3.0;
    sd.treble_tilt_db_per_oct = 0.5;
    sd.max_boost_db = 4.0;
    sd.correct_up_to_hz = 12_500.0;
    sd.channel_mode = ChannelModeChoice::SameForBoth;
    let mut ss = Session::new(sm);
    ss.decisions = serde_json::to_value(&sd).unwrap();
    ss.save(&stereo_path).unwrap();

    let mut h = opened(&stereo_path, &dir);
    let st = h.state();
    assert_eq!(st.screen(), Screen::Review);
    assert!(st.step_unlocked(Screen::Export));
    assert_eq!(
        (st.scenario(), st.stereo_seats(), st.subwoofer_count()),
        (Scenario::Stereo, 2, 2)
    );
    assert_eq!(st.decisions(), &sd);
    assert_eq!(st.saved_level(), Some(&lvl_cur));
    assert_eq!(st.saved_level_history(), std::slice::from_ref(&lvl_old));
    assert_eq!(
        st.saved_devices()
            .output
            .as_ref()
            .and_then(|d| d.plain_name.as_deref()),
        Some("USB DAC")
    );
    assert_eq!(st.saved_channel_layout(), Some(&ChannelLayout::stereo()));
    let mut edited = st.decisions().clone();
    edited.bass_db = 4.0;
    h.state_mut().set_decisions(edited);
    eframe::App::on_exit(h.state_mut());
    drop(h);
    let h2 = opened(&stereo_path, &dir);
    assert_eq!(h2.state().decisions().bass_db, 4.0);
    drop(h2);

    // 3. StereoRoom preserves exact ScenarioKind and settings across reopen.
    let room_path = dir.join("room.flatfield");
    let mut rs = Session::new(Manifest::new(
        ScenarioKind::StereoRoom,
        ChannelLayout::stereo(),
    ));
    let mut rd = Decisions::for_scenario(ScenarioKind::StereoRoom);
    rd.bass_db = 1.5;
    rd.max_boost_db = 2.0;
    rs.decisions = serde_json::to_value(&rd).unwrap();
    rs.save(&room_path).unwrap();
    let hr = opened(&room_path, &dir);
    assert_eq!(
        (hr.state().screen(), hr.state().kind),
        (Screen::Review, ScenarioKind::StereoRoom)
    );
    assert_eq!(hr.state().decisions(), &rd);
    drop(hr);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn home_hides_zero_spot_and_remove_undo_and_privacy_line() {
    use egui_kittest::kittest::Queryable as _;
    let dir = std::env::temp_dir().join(format!("flatfield-home-tidy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (sdir, ext) = (dir.join("sessions"), dir.join("outside.flatfield"));
    std::fs::create_dir_all(&sdir).unwrap();
    let recents = RecentSessions::at(dir.join("recent.json"));
    let (zero_p, one_p) = (sdir.join("zero.flatfield"), sdir.join("one.flatfield"));
    let stim = flatfield_session::StimulusParams::standard(
        flatfield_dsp::sweep::SweepParams::laptop(48_000.0),
        RefParams::default_at(48_000.0),
        1.0,
        -14.0,
        -10.0,
    );
    for (p, spots) in [(&zero_p, 0), (&one_p, 1), (&ext, 1)] {
        let mut s = Session::new(Manifest::new(ScenarioKind::Laptop, ChannelLayout::stereo()));
        if spots > 0 {
            let e = flatfield_session::CaptureEntry::sweep(1, "Left", vec![0], 1, 48_000, stim);
            s.manifest.captures.push(e.clone());
            s.captures
                .push(flatfield_session::SessionCapture::new(e, vec![0.0; 64]));
        }
        s.save(p).unwrap();
        recents.record(p, &s).unwrap();
    }
    let (orig_bytes, ext_bytes) = (std::fs::read(&one_p).unwrap(), std::fs::read(&ext).unwrap());
    let mut h = egui_kittest::Harness::builder().build_eframe({
        let (sdir, recents) = (sdir.clone(), recents.clone());
        move |cc| {
            let mut a = FlatfieldApp::new(
                cc,
                Arc::new(flatfield_audio::FakeBackend::delay_gain(240, 0.1)),
                true,
            );
            a.set_session_store(Some(sdir), Some(recents));
            a
        }
    });
    h.step();
    assert!(h.query_by_label_contains("Nothing ever leaves").is_some());
    assert_eq!(h.state().recent_entries().len(), 2);
    assert!(!h.state().recent_entries().iter().any(|e| e.path == zero_p));
    h.query_all_by_label("Remove").next().unwrap().click();
    h.step();
    assert_eq!(std::fs::read(&ext).unwrap(), ext_bytes);
    assert!(!h.state().recent_entries().iter().any(|e| e.path == ext));
    h.get_by_label("Remove").click();
    h.step();
    assert!(!one_p.exists());
    h.get_by_label("Undo").click();
    h.step();
    assert_eq!(std::fs::read(&one_p).unwrap(), orig_bytes);
    std::fs::write(recents.path(), "{damaged").unwrap();
    h.state_mut().refresh_recents();
    assert_eq!(
        std::fs::read(dir.join("recent.json.damaged")).unwrap(),
        b"{damaged"
    );
    assert!(h.state().recent_entries().iter().any(|e| e.path == one_p));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn trash_pruning_rollback_safe_undo_and_remove_messages() {
    use egui_kittest::kittest::Queryable as _;
    use flatfield_audio::FakeBackend;
    use std::os::unix::fs::PermissionsExt as _;

    let dir = std::env::temp_dir().join(format!("flatfield-trash-hard-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let sdir = dir.join("sessions");
    let ext = dir.join("outside.flatfield");
    let decoy_trash = dir.join("trash");
    let decoy_file = decoy_trash.join("my-note.txt");
    let outside_target = dir.join("external-keep");
    std::fs::create_dir_all(&sdir).unwrap();
    std::fs::create_dir_all(&decoy_trash).unwrap();
    std::fs::create_dir_all(&outside_target).unwrap();
    std::fs::write(&decoy_file, b"keep my trash folder").unwrap();
    std::fs::write(outside_target.join("keep.txt"), b"outside").unwrap();

    // 1. Strange neighbours inside <sessions_dir>/.flatfield-removed with >30d age must survive.
    let removed_dir = sdir.join(".flatfield-removed");
    std::fs::create_dir_all(&removed_dir).unwrap();
    let loose_file = removed_dir.join("loose.txt");
    std::fs::write(&loose_file, b"keep").unwrap();
    let outside_link = removed_dir.join("111-1");
    std::os::unix::fs::symlink(&outside_target, &outside_link).unwrap();
    let extra_box = removed_dir.join("222-2");
    std::fs::create_dir_all(&extra_box).unwrap();
    std::fs::write(extra_box.join("a.flatfield"), b"zip").unwrap();
    std::fs::write(extra_box.join("extra.txt"), b"stray").unwrap();
    let wrong_name_box = removed_dir.join("not-ours");
    std::fs::create_dir_all(&wrong_name_box).unwrap();
    std::fs::write(wrong_name_box.join("a.flatfield"), b"zip").unwrap();
    let expired_box = removed_dir.join("333-3");
    std::fs::create_dir_all(&expired_box).unwrap();
    let expired_session = expired_box.join("old.flatfield");
    // Expiry removes only what reads as a Flatfield session.
    Session::new(Manifest::new(ScenarioKind::Laptop, ChannelLayout::stereo()))
        .save(&expired_session)
        .unwrap();

    // Backdate everything to 35 days ago.
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;
        let old_sec = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - 35 * 86_400) as libc::time_t;
        let ts = [
            libc::timespec {
                tv_sec: old_sec,
                tv_nsec: 0,
            },
            libc::timespec {
                tv_sec: old_sec,
                tv_nsec: 0,
            },
        ];
        for p in [
            &decoy_file,
            &decoy_trash,
            &loose_file,
            &outside_link,
            &extra_box,
            &wrong_name_box,
            &expired_session,
            &expired_box,
        ] {
            let c = CString::new(p.as_os_str().as_bytes()).unwrap();
            let rc = unsafe {
                libc::utimensat(
                    libc::AT_FDCWD,
                    c.as_ptr(),
                    ts.as_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            assert_eq!(rc, 0, "utimensat failed on {p:?}");
        }
    }

    let stim = flatfield_session::StimulusParams::standard(
        flatfield_dsp::sweep::SweepParams::laptop(48_000.0),
        flatfield_dsp::timing::RefParams::default_at(48_000.0),
        1.0,
        -14.0,
        -10.0,
    );
    let make_sess = |p: &Path, mark: f32| {
        let mut s = Session::new(Manifest::new(ScenarioKind::Laptop, ChannelLayout::stereo()));
        let e = flatfield_session::CaptureEntry::sweep(1, "Left", vec![0], 1, 48_000, stim);
        s.manifest.captures.push(e.clone());
        s.captures
            .push(flatfield_session::SessionCapture::new(e, vec![mark; 64]));
        s.save(p).unwrap();
    };
    let in_p = sdir.join("KeepName.flatfield");
    let fail_p = sdir.join("RollbackTest.flatfield");
    make_sess(&in_p, 0.25);
    make_sess(&fail_p, 0.5);
    let _ = AutosaveSession::resume(&fail_p).unwrap();
    make_sess(&ext, 0.75);

    let recents = RecentSessions::at(dir.join("recent.json"));
    recents
        .record(&ext, &Session::open(&ext).unwrap().session)
        .unwrap();
    recents
        .record(&in_p, &Session::open(&in_p).unwrap().session)
        .unwrap();
    recents
        .record(&fail_p, &Session::open(&fail_p).unwrap().session)
        .unwrap();

    let mut h = egui_kittest::Harness::builder().build_eframe({
        let (sdir, recents) = (sdir.clone(), recents.clone());
        move |cc| {
            let mut a = FlatfieldApp::new(cc, Arc::new(FakeBackend::delay_gain(240, 0.1)), true);
            a.set_session_store(Some(sdir), Some(recents));
            a
        }
    });
    h.step();

    // Decoy <parent>/trash untouched; only valid old box in .flatfield-removed pruned; neighbours survive.
    assert!(decoy_file.exists(), "must never touch <parent>/trash");
    assert!(loose_file.exists(), "loose file must survive");
    assert!(
        outside_link.symlink_metadata().is_ok(),
        "symlink must survive"
    );
    assert!(
        outside_target.join("keep.txt").exists(),
        "symlink target must survive"
    );
    assert!(
        extra_box.join("extra.txt").exists(),
        "folder with extra file must survive"
    );
    assert!(
        wrong_name_box.exists(),
        "non-<digits>-<digits> folder must survive"
    );
    assert!(
        !expired_box.exists(),
        "valid expired .flatfield-removed entry should be pruned"
    );

    // 2. If moving the .work dir (2nd move) fails, the .flatfield file (1st move) is put back.
    let fail_work = flatfield_session::work_dir_for(&fail_p);
    std::fs::set_permissions(&fail_work, std::fs::Permissions::from_mode(0o555)).unwrap();
    h.state_mut().remove_recent(&fail_p);
    std::fs::set_permissions(&fail_work, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        fail_p.exists(),
        "first moved file must be rolled back when 2nd move fails"
    );
    assert!(fail_work.exists(), "work dir still present");
    assert!(
        h.state().error_message().is_some(),
        "failure must be reported"
    );

    // 3. Remove inside sessions_dir -> exact message + file moved into .flatfield-removed.
    h.state_mut().remove_recent(&in_p);
    h.step();
    assert!(!in_p.exists());
    assert!(
        h.query_by_label_contains("Removed KeepName. Kept for 30 days.")
            .is_some(),
        "expected exact Remove message with 30 days"
    );

    // 4. Undo when something now occupies the old path restores under a free name without overwriting.
    make_sess(&in_p, 0.125);
    let replacement = std::fs::read(&in_p).unwrap();
    h.get_by_label("Undo").click();
    h.step();
    assert_eq!(
        std::fs::read(&in_p).unwrap(),
        replacement,
        "Undo must never overwrite"
    );
    assert!(
        h.state()
            .recent_entries()
            .iter()
            .any(|e| e.path != in_p && e.path.exists() && e.title.contains("KeepName")),
        "restored session must appear under a free name"
    );
    assert!(
        h.query_by_label_contains("The old name was taken")
            .is_some(),
        "must tell user Undo restored under a free name"
    );

    // 5. Remove outside sessions_dir -> exact message, file untouched.
    h.state_mut().remove_recent(&ext);
    h.step();
    assert!(ext.exists());
    assert!(
        h.query_by_label_contains("Taken off this list. The file stays where it is.")
            .is_some(),
        "expected outside-folder message"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn crash_and_support_file_show_version_steps_and_strip_serials_and_home() {
    use egui_kittest::kittest::Queryable as _;
    if std::env::var_os("FLATFIELD_CRASH_CHILD").is_some() {
        crate::install_crash_hook();
        let mut h = egui_kittest::Harness::builder().build_eframe(|cc| {
            let mut a = FlatfieldApp::new(
                cc,
                Arc::new(flatfield_audio::FakeBackend::delay_gain(240, 0.1)),
                true,
            );
            a.load_cal_bytes(
                "umik.txt",
                include_bytes!("../../tests/fixtures/umik2_8199999.txt"),
            );
            a.start_new_measurement();
            a.advance_screen(Screen::Connect);
            a
        });
        h.step();
        panic!(
            "forced test crash 8199999 at {}",
            std::env::var("HOME").unwrap_or_default()
        );
    }
    let dir = std::env::temp_dir().join(format!("flatfield-support-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let state = dir.join("state");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "app::tests::crash_and_support_file_show_version_steps_and_strip_serials_and_home",
        ])
        .env("FLATFIELD_CRASH_CHILD", "1")
        .env("XDG_STATE_HOME", &state)
        .output()
        .unwrap();
    assert!(!status.status.success());

    let sdir = state.join("flatfield");
    assert!(sdir.join("last-crash.txt").is_file());
    // Bounded log rotation keeps active + .old within size cap.
    for _ in 0..2_500 {
        crate::session_io::support::append_bounded_log(&sdir, &"x".repeat(120)).unwrap();
    }
    let log_sz = std::fs::metadata(sdir.join("flatfield.log")).unwrap().len();
    let old_sz = std::fs::metadata(sdir.join("flatfield.log.old"))
        .unwrap()
        .len();
    assert!(
        log_sz + old_sz <= 300 * 1024,
        "log exceeded cap: {}",
        log_sz + old_sz
    );

    let mut h = egui_kittest::Harness::builder().build_eframe(|cc| {
        let mut a = FlatfieldApp::new(
            cc,
            Arc::new(flatfield_audio::FakeBackend::delay_gain(240, 0.1)),
            true,
        );
        a.set_state_dir(Some(sdir));
        a.devices = a.backend.devices().unwrap();
        let _ = a.connected.reconcile(&a.devices, &[], a.scenario(), false);
        a.load_cal_bytes(
            "umik.txt",
            include_bytes!("../../tests/fixtures/umik2_8199999.txt"),
        );
        a.show_error(
            format!(
                "test error #8199999 at {}",
                std::env::var("HOME").unwrap_or_default()
            ),
            None,
        );
        a.start_new_measurement();
        a.set_screen(Screen::Home);
        a
    });
    h.step();
    assert!(
        h.query_by_label_contains(env!("CARGO_PKG_VERSION"))
            .is_some()
    );
    assert!(h.query_by_label("Save support file").is_some());
    let out = dir.join("support.txt");
    h.state().save_support_file_to(&out).unwrap();
    let body = std::fs::read_to_string(&out).unwrap();
    assert!(body.contains(env!("CARGO_PKG_VERSION")));
    assert!(body.contains("Screen -> Connect"));
    assert!(body.contains("forced test crash"));
    assert!(body.contains("Devices:"));
    assert!(!body.contains("8199999"), "serial leaked:\n{body}");
    if let Ok(home) = std::env::var("HOME")
        && !home.is_empty()
    {
        assert!(!body.contains(&home), "$HOME leaked:\n{body}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
