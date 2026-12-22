//! Saved sessions end to end (SPEC §4 last paragraph, §5.5): measuring with
//! the fake backend autosaves every take (kept and spoiled) plus the
//! room-noise recording and a calibration copy into a `.flatfield`; Home
//! lists it and reopening rebuilds the same curves from the raw captures.
//! A measurement that stops without finishing (crash) is listed as
//! unfinished and resumes; a recent whose file is gone vanishes.

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::safe_level::{Ceiling, HeldBy};
use flatfield_app::{FlatfieldApp, Screen, ThemeMode};
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, PlayRecordRequest, RecordRequest,
    Result, StreamConfigDesc,
};
use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::sim::{Rng, SimSystem};
use flatfield_session::{
    AutosaveSession, CURRENT_SCHEMA_VERSION, CaptureKind, ChannelLayout, Manifest, RecentSessions,
    ScenarioKind, Session, work_dir_for,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const CAL: &str = include_str!("../fixtures/umik2_8199999.txt");

/// This laptop's devices with fake audio behind them, as in
/// `every_button.rs`; play call number `bark_on` (1-based over the whole
/// measurement; one call is one speaker's stream of 3 sweeps, or a single
/// re-take) gets a loud noise in its second sweep, so that sweep is spoiled
/// and measured again.
struct Laptop {
    level: FakeBackend,
    measure: FakeBackend,
}

fn dev(name: &str, desc: &str, input: bool, output: bool) -> DeviceInfo {
    DeviceInfo {
        name: name.into(),
        is_input: input,
        is_output: output,
        is_default_input: false,
        is_default_output: false,
        is_measurement_mic: input && name.contains("UMIK"),
        default_input_config: input.then(|| StreamConfigDesc {
            channels: 2,
            sample_rate: 48_000,
            sample_format: "I32".into(),
        }),
        default_output_config: None,
        supported_sample_rates: vec![48_000],
        max_channels: 2,
        card_desc: Some(desc.into()),
    }
}

impl Laptop {
    fn new(bark_on: Option<usize>) -> Arc<Self> {
        Self::with(bark_on, None, false)
    }

    /// As [`Laptop::new`], with a −2 dB mismatch around 3 kHz on sweeps after round 1
    /// so the Measure loop's model learns a real adjustment (> 0.01 dB) on both
    /// speakers.
    fn with_mismatch() -> Arc<Self> {
        Self::with(None, None, true)
    }

    /// As [`Laptop::new`]; while `shaky` is set, every stream's response is off by its
    /// own random up to ±3 dB at each of [`SHAKY_HZ`] (a room that does not hold still:
    /// a level change alone the loop takes out), so no band settles and the spot takes
    /// every round.
    fn with(bark_on: Option<usize>, shaky: Option<Arc<AtomicBool>>, mismatch: bool) -> Arc<Self> {
        let mut level = FakeBackend::delay_gain(240, 0.092);
        level.ambient = (0..48_000)
            .map(|i| 1e-4 * ((i * 7919 % 1000) as f64 / 500.0 - 1.0))
            .collect();
        let n = AtomicUsize::new(0);
        Arc::new(Self {
            level,
            measure: FakeBackend::with_closure(move |played| {
                let k = n.fetch_add(1, Ordering::SeqCst) + 1;
                let mut sys = SimSystem::laptop(48_000.0);
                sys.seed = k as u64;
                // A room's noise does not follow the sweep's level (the sim's own
                // noise does): steady noise at a fixed level instead.
                sys.snr_db = None;
                let mut y = sys.run(played, 48_000);
                let mut room = Rng::new(1_000 + k as u64);
                for v in &mut y {
                    *v += ROOM_NOISE * room.gaussian();
                }
                if shaky.as_ref().is_some_and(|s| s.load(Ordering::SeqCst)) {
                    let mut rng = Rng::new(7 + k as u64);
                    let specs: Vec<FilterSpec> = SHAKY_HZ
                        .iter()
                        .map(|&f0| FilterSpec::Peaking {
                            f0,
                            q: 1.4,
                            gain_db: 3.0 * rng.gaussian().clamp(-1.0, 1.0),
                        })
                        .collect();
                    Cascade::from_specs(&specs, 48_000.0).process(&mut y);
                }
                if mismatch && k > 3 {
                    Cascade::from_specs(
                        &[FilterSpec::Peaking {
                            f0: 3_000.0,
                            q: 1.4,
                            gain_db: -2.0,
                        }],
                        48_000.0,
                    )
                    .process(&mut y);
                }
                if bark_on == Some(k) {
                    let mut rng = Rng::new(99);
                    // Halfway through the stream: inside its one sweep.
                    let at = played.len() / 2;
                    for v in &mut y[at..at + 9_600] {
                        *v += 0.15 * rng.gaussian();
                    }
                }
                // As loud at the mic as the Level fake above, like the app's own laptop.
                y.iter().map(|v| v * flatfield_app::SYNTH_GAIN).collect()
            }),
        })
    }
}

impl Backend for Laptop {
    fn checks_mic_volume(&self, i: &str) -> bool {
        self.level.checks_mic_volume(i)
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        let mut d = vec![
            dev("default", "", true, true),
            dev("front:CARD=PCH,DEV=0", "HDA Intel PCH", true, true),
            dev("front:CARD=UMIK2,DEV=0", "UMIK-2", true, false),
        ];
        d[0].card_desc = None;
        d[0].is_default_output = true;
        Ok(d)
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

/// The pause between frames while waiting for background work that stays done once
/// reached. Frames drawn back to back take as much CPU as the solver being waited
/// for; the wait is still counted in frames, never wall-clock time, so a loaded
/// machine cannot make a correct run fail.
const WAIT_PAUSE: std::time::Duration = std::time::Duration::from_millis(40);

const FRAME_CAP: usize = 2_000_000;

/// Where an unsettled room's response moves from stream to stream, Hz.
const SHAKY_HZ: [f64; 7] = [150.0, 350.0, 800.0, 1_800.0, 3_500.0, 7_000.0, 12_000.0];

/// Room noise in every capture (rms, full scale 1): about 60 dB under the laptop's
/// plain sweep, as the sim's own noise was.
const ROOM_NOISE: f64 = 3e-5;

fn step_until(h: &mut Harness<'_, FlatfieldApp>, cond: impl Fn(&FlatfieldApp) -> bool) {
    for _ in 0..FRAME_CAP {
        h.step();
        if cond(h.state()) {
            return;
        }
        std::thread::sleep(WAIT_PAUSE);
    }
    panic!("condition never held: {:?}", h.state().error_message());
}

/// As [`step_until`] while a spot is measured: a run that ends first fails at once,
/// with its message, instead of waiting for a condition that can no longer hold.
fn step_while_measuring(h: &mut Harness<'_, FlatfieldApp>, cond: impl Fn(&FlatfieldApp) -> bool) {
    step_until(h, |s| cond(s) || !s.is_measuring());
    assert!(
        cond(h.state()),
        "the run ended first: {:?}",
        h.state().error_message()
    );
}

fn click(h: &mut Harness<'_, FlatfieldApp>, label: &str, button: bool) {
    h.get_all_by_label(label)
        .find(|n| !button || n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no {label}"))
        .click();
    h.step();
    h.step();
}

/// Wait for a session being read or zipped in the background, then draw it.
fn settle_files(h: &mut Harness<'_, FlatfieldApp>) {
    while h.state().is_opening() || h.state().is_saving_session() {
        std::thread::sleep(std::time::Duration::from_millis(2));
        h.step();
    }
    h.step();
}

fn test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "flatfield-sessions-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn app(backend: Arc<Laptop>, dir: &Path) -> Harness<'static, FlatfieldApp> {
    let sessions_dir = dir.join("sessions");
    let recents = RecentSessions::at(dir.join("recent.json"));
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, backend, true);
            a.set_countdown_s(0.0);
            a.set_session_store(Some(sessions_dir), Some(recents));
            a
        });
    step_until(&mut h, |s| !s.devices_loading());
    h.step();
    h
}

/// Home → new measurement → Level (records the room noise) → Measure.
fn to_measure(h: &mut Harness<'_, FlatfieldApp>) {
    assert_eq!(h.state().screen(), Screen::Home);
    click(h, "New measurement", true);
    assert_eq!(h.state().screen(), Screen::Scenario);
    click(h, "Next: Connect", true);
    h.state_mut().load_cal_bytes("8199999.txt", CAL.as_bytes());
    h.step();
    click(h, "Next: Level", true);
    click(h, "Start test sound", true);
    step_until(h, |s| {
        s.level_view()
            .and_then(|v| v.assessment.as_ref())
            .is_some_and(|a| a.instruction.is_settled())
    });
    click(h, "Next: Measure", true);
    step_until(h, |s| {
        s.screen() == Screen::Measure && !s.is_level_running()
    });
    // No speaker probe: its sweeps would shift the fake's play-call count, so
    // `bark_on` would land on a probe step instead of the sweep it names (the
    // probe itself is tested in measure_loop.rs). The hard ceiling everywhere.
    let n = flatfield_dsp::push::centres().len();
    let hard = ["Left", "Right"]
        .map(|label| Ceiling {
            label: label.into(),
            db: vec![flatfield_dsp::push::CEILING_DB; n],
            held_by: vec![HeldBy::Hard; n],
            probe: flatfield_dsp::push::Limits::new(),
        })
        .to_vec();
    h.state_mut().set_safe_ceiling(hard);
    h.step();
}

fn measure_current_spot(h: &mut Harness<'_, FlatfieldApp>) {
    let label = format!("Measure spot {}", h.state().current_spot() + 1);
    click(h, &label, true);
    step_until(h, |s| !s.is_measuring());
    h.step();
    assert_eq!(h.state().error_message(), None);
}

/// Each measured spot's curves as `(speaker label, uncalibrated dB)`.
fn curves_of(h: &Harness<'_, FlatfieldApp>) -> Vec<Vec<(String, Vec<f64>)>> {
    let st = h.state();
    (0..st.spot_count())
        .filter_map(|i| st.spot_measurement(i))
        .map(|m| {
            m.curves
                .iter()
                .map(|c| (c.label.clone(), c.curve.uncalibrated_db.clone()))
                .collect()
        })
        .collect()
}

fn assert_same_curves(before: &[Vec<(String, Vec<f64>)>], after: &[Vec<(String, Vec<f64>)>]) {
    assert_eq!(before.len(), after.len(), "same spots");
    for (b_spot, a_spot) in before.iter().zip(after) {
        assert_eq!(b_spot.len(), a_spot.len(), "same speakers per spot");
        for ((b_label, b_db), (a_label, a_db)) in b_spot.iter().zip(a_spot) {
            assert_eq!(b_label, a_label);
            assert_eq!(b_db.len(), a_db.len(), "{b_label} grid");
            let worst = b_db
                .iter()
                .zip(a_db)
                .map(|(x, y)| (x - y).abs())
                .fold(0.0f64, f64::max);
            assert!(worst < 0.1, "{b_label} curve differs by {worst:.3} dB");
        }
    }
}

#[test]
fn measure_two_spots_autosaves_and_reopens_with_same_curves() {
    let dir = test_dir("roundtrip");
    // Each round plays Left, Right and Both. Stream 4 is spot 1's round-2 Left: a
    // noise spoils it.
    let mut h = app(Laptop::new(Some(4)), &dir);
    to_measure(&mut h);
    measure_current_spot(&mut h);
    click(&mut h, "Next spot", true);
    measure_current_spot(&mut h);
    click(&mut h, "Next spot", true);
    measure_current_spot(&mut h);
    assert_eq!(h.state().measured_spots(), 3);
    let before = curves_of(&h);

    // The autosave exists as soon as the takes do, still unpacked.
    let path = h
        .state()
        .active_session_path()
        .expect("autosave path")
        .to_path_buf();
    assert!(work_dir_for(&path).is_dir(), "autosave work dir");
    assert!(!path.is_file(), "not zipped yet");
    let opened = Session::open(&path).expect("autosave opens");
    let caps = &opened.session.captures;
    let sweeps = caps
        .iter()
        .filter(|c| c.entry.kind != CaptureKind::NoiseFloor)
        .count();
    let noise = caps
        .iter()
        .filter(|c| c.entry.kind == CaptureKind::NoiseFloor)
        .count();
    // Rounds follow the Measure loop's stop rule (a band off the curve keeps a spot
    // going until it is within tolerance, at its limit or no longer improving), so
    // the count is the loop's own: three sweeps for every round of all spots.
    let rounds: usize = (0..3)
        .map(|i| h.state().loop_view_of(i).expect("view").rounds)
        .sum();
    assert_eq!(
        sweeps,
        3 * rounds,
        "Left, Right, Both for each of {rounds} rounds"
    );
    assert_eq!(noise, 1, "the room-noise recording");
    let spoiled: Vec<_> = caps.iter().filter(|c| c.entry.spoiled).collect();
    assert_eq!(
        spoiled.len(),
        1,
        "one spoiled take kept: {:?}",
        spoiled
            .iter()
            .map(|c| (
                c.entry.spot_index,
                &c.entry.channels_played,
                &c.entry.spoiled_reason
            ))
            .collect::<Vec<_>>()
    );
    assert!(
        spoiled[0].entry.spoiled_reason.is_some(),
        "spoiled take says why"
    );
    assert!(opened.session.calibration.is_some(), "calibration copy");
    let m = &opened.session.manifest;
    assert_eq!(m.scenario, ScenarioKind::Laptop);
    assert_eq!(m.spots.len(), 3, "spots in the manifest");
    assert!(
        m.devices
            .output
            .as_ref()
            .is_some_and(|d| d.plain_name.is_some() && d.actual_sample_rate_hz > 0),
        "output device with plain name and real rate: {:?}",
        m.devices.output
    );

    // Leaving Review for Home finishes (zips) the session; Home lists it.
    click(&mut h, "Next: Review", true);
    assert_eq!(h.state().screen(), Screen::Review);
    click(&mut h, "Home", false);
    assert_eq!(h.state().screen(), Screen::Home);
    settle_files(&mut h);
    assert!(path.is_file(), "finished .flatfield zip");
    assert!(!work_dir_for(&path).exists(), "work dir removed");
    h.step();
    assert!(
        h.query_by_label_contains("3 spots measured").is_some(),
        "recent entry on Home"
    );
    // Title and info line both carry the scenario name.
    assert!(
        h.query_all_by_label_contains("· Laptop ·").next().is_some(),
        "scenario shown on the recent entry"
    );

    // One click opens it again, straight to Review, same curves.
    click(&mut h, "Open", true);
    settle_files(&mut h);
    assert_eq!(h.state().screen(), Screen::Review);
    assert_eq!(h.state().measured_spots(), 3);
    assert_same_curves(&before, &curves_of(&h));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn unfinished_session_is_listed_and_resumes() {
    let dir = test_dir("crash");
    let path = {
        let mut h = app(Laptop::new(None), &dir);
        to_measure(&mut h);
        measure_current_spot(&mut h);
        assert_eq!(h.state().measured_spots(), 1);
        let p = h
            .state()
            .active_session_path()
            .expect("autosave path")
            .to_path_buf();
        assert!(work_dir_for(&p).is_dir());
        p // harness dropped here without finishing: the crash
    };

    let mut h = app(Laptop::new(None), &dir);
    assert_eq!(h.state().screen(), Screen::Home);
    h.step();
    assert!(
        h.query_by_label("Unfinished — open to keep going")
            .is_some(),
        "unfinished session says so on Home"
    );
    assert!(
        h.query_by_label_contains("1 spot measured").is_some(),
        "and how far it got"
    );
    click(&mut h, "Open", true);
    settle_files(&mut h);
    assert_eq!(h.state().screen(), Screen::Measure);
    assert_eq!(h.state().current_spot(), 1);
    assert_eq!(h.state().measured_spots(), 1, "resumed with its captures");
    assert!(
        h.state().recovery_notice().is_some(),
        "recovery is said plainly"
    );

    // Keep going: re-check Level, then measure the next spot into the same session.
    let counts_before = Session::open(&path).unwrap().session.captures.len();
    h.state_mut()
        .assume_level_reading(flatfield_app::safe_level::LevelReading {
            bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
            calibrated: true,
        });
    h.step();
    assert_eq!(h.state().current_spot(), 1);
    measure_current_spot(&mut h);
    assert_eq!(h.state().measured_spots(), 2);
    let counts_after = Session::open(&path).unwrap().session.captures.len();
    assert!(counts_after > counts_before, "new takes appended on resume");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn missing_recent_vanishes_from_home() {
    let dir = test_dir("missing");
    let sessions_dir = dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let path = sessions_dir.join("2026-01-01 10-00 Laptop.flatfield");
    let session = Session::new(Manifest::new(ScenarioKind::Laptop, ChannelLayout::stereo()));
    session.save(&path).unwrap();
    let recents = RecentSessions::at(dir.join("recent.json"));
    recents.record(&path, &session).unwrap();
    std::fs::remove_file(&path).unwrap();

    let mut h = app(Laptop::new(None), &dir);
    h.step();
    assert!(
        h.state().recent_entries().is_empty(),
        "missing file dropped"
    );
    assert!(
        h.query_by_label_contains("2026-01-01").is_none(),
        "and not shown on Home"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn newer_version_session_is_refused_plainly() {
    let dir = test_dir("newer");
    let path = dir.join("from-the-future.flatfield");
    let mut session = Session::new(Manifest::new(ScenarioKind::Laptop, ChannelLayout::stereo()));
    session.manifest.schema_version = CURRENT_SCHEMA_VERSION + 1;
    session.save(&path).unwrap();

    let mut h = app(Laptop::new(None), &dir);
    h.state_mut().open_session(&path);
    h.step();
    let msg = h.state().error_message().unwrap_or_default().to_string();
    assert!(
        msg.contains("newer version of Flatfield"),
        "plain refusal, got: {msg}"
    );
    assert_eq!(h.state().screen(), Screen::Home, "no half-load");
    let _ = std::fs::remove_dir_all(&dir);
}

/// One offscreen wgpu screenshot (never an on-screen window): Home with a
/// finished and an unfinished recent. Run with `-- --ignored --nocapture`.
#[test]
#[ignore = "writes a screenshot to the worktree screenshots/ dir"]
fn render_home_screenshot() {
    let dir = test_dir("shot");
    let sessions_dir = dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let recents = RecentSessions::at(dir.join("recent.json"));
    let done = sessions_dir.join("2026-12-01 19-40 Laptop.flatfield");
    let session = Session::new(Manifest::new(ScenarioKind::Laptop, ChannelLayout::stereo()));
    session.save(&done).unwrap();
    recents.record(&done, &session).unwrap();
    let crashed = sessions_dir.join("2026-12-02 09-15 Laptop.flatfield");
    let auto = AutosaveSession::create(
        &crashed,
        Manifest::new(ScenarioKind::Laptop, ChannelLayout::stereo()),
    )
    .unwrap();
    recents.record(&crashed, auto.session()).unwrap();
    drop(auto);

    let backend = Laptop::new(None);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_render_cursor(false)
        .wgpu()
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, backend, true);
            a.set_session_store(Some(sessions_dir), Some(recents));
            a
        });
    step_until(&mut h, |s| !s.devices_loading());
    h.state_mut().set_theme_mode(ThemeMode::Dark);
    h.run_steps(3);
    let out = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../screenshots")
        .join("home-1280x800.png");
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    h.render().expect("render home").save(&out).unwrap();
    println!("saved {}", out.display());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Spot 1's sweep captures in the session at `path`: `(file, take, played through a
/// correction)`, in file order.
fn spot1_captures(path: &Path) -> Vec<(String, usize, bool)> {
    let opened = Session::open(path).expect("session opens");
    let mut v: Vec<(String, usize, bool)> = opened
        .session
        .captures
        .iter()
        .filter(|c| c.entry.spot_index == Some(1) && c.entry.kind != CaptureKind::NoiseFloor)
        .map(|c| {
            (
                c.entry.file.clone(),
                c.entry.take,
                c.entry.played_through.is_some(),
            )
        })
        .collect();
    v.sort();
    v
}

/// Home, wait for the zip, open the first recent again (straight to Review).
fn reopen(h: &mut Harness<'_, FlatfieldApp>) {
    click(h, "Home", false);
    assert_eq!(h.state().screen(), Screen::Home);
    settle_files(h);
    click(h, "Open", true);
    settle_files(h);
}

/// Stop during the spot's second round (or later).
fn stop_in_round_two(h: &mut Harness<'_, FlatfieldApp>, spot: usize) {
    step_while_measuring(h, |s| {
        s.loop_view_of(spot).is_some_and(|v| v.rounds >= 1)
            && s.spot_status().is_some_and(|st| st.freq_hz.is_some())
    });
    h.get_by_label("Stop sound").click();
    step_until(h, |s| !s.is_measuring());
    h.step();
    assert_eq!(
        h.state().error_message(),
        None,
        "stopping by hand is no error"
    );
    assert!(h.query_by_label_contains("Stopped. ").is_some());
}

/// B4: a spot measured again replaces its captures as a whole. Spot 1 takes every
/// round while the room is unsettled, then once again in a steady room stops at 2;
/// the session holds only the 2 new rounds, and reopening gives the new curves (B6:
/// the Measure screen's charts show them too).
#[test]
fn shorter_remeasure_replaces_every_earlier_take() {
    let dir = test_dir("remeasure");
    let shaky = Arc::new(AtomicBool::new(true));
    let mut h = app(Laptop::with(None, Some(Arc::clone(&shaky)), false), &dir);
    to_measure(&mut h);
    measure_current_spot(&mut h);
    let first = h.state().loop_view_of(0).expect("view").rounds;
    assert!(first >= 4, "an unsettled room takes more rounds: {first}");
    shaky.store(false, Ordering::SeqCst);
    click(&mut h, "Measure this spot again", true);
    step_until(&mut h, |s| !s.is_measuring());
    h.step();
    assert_eq!(h.state().error_message(), None);
    // A steady room takes no more rounds than the unsettled one did (how many is the
    // Measure loop's stop rule: until no band off the curve still improves).
    let rounds = h.state().loop_view_of(0).expect("view").rounds;
    assert!(
        (2..=first).contains(&rounds),
        "{rounds} rounds after {first}"
    );
    let before = curves_of(&h);
    let path = h.state().active_session_path().expect("path").to_path_buf();
    let caps = spot1_captures(&path);
    assert_eq!(
        caps.len(),
        3 * rounds,
        "{rounds} rounds of Left, Right, Both: {caps:?}"
    );
    assert!(caps.iter().all(|c| c.1 <= rounds), "{caps:?}");

    reopen(&mut h);
    assert_eq!(h.state().measured_spots(), 1);
    assert_same_curves(&before, &curves_of(&h));
    h.state_mut().set_screen(Screen::Measure);
    h.state_mut().select_spot(0);
    h.step();
    let v = h
        .state()
        .loop_view_of(0)
        .expect("a view for the reopened spot");
    assert_eq!(v.charts.len(), 3, "Left, Right, Both");
    assert!(
        v.charts.iter().all(|c| c.steady.is_some()),
        "every chart shows its stored curve"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The Measure loop's model stays with the session: what it added to each speaker's
/// estimate is saved with the speaker's last sweep, a reopened session rebuilds the
/// same curves from it, and Review solves the same correction from them as before the
/// session was closed.
#[test]
fn reopened_session_solves_from_the_loops_model() {
    let dir = test_dir("reopen-model");
    let mut h = app(Laptop::with_mismatch(), &dir);
    to_measure(&mut h);
    measure_current_spot(&mut h);
    let adjusted = h
        .state()
        .spot_measurement(0)
        .expect("spot 1")
        .curves
        .iter()
        .filter(|c| c.curve.adjust_db.iter().any(|d| d.abs() > 0.01))
        .count();
    assert_eq!(adjusted, 2, "Left and Right carry the model's adjustment");
    let path = h.state().active_session_path().expect("path").to_path_buf();
    let saved: Vec<(String, usize)> = Session::open(&path)
        .unwrap()
        .session
        .captures
        .iter()
        .filter(|c| c.entry.model_adjust_db.is_some())
        .map(|c| (c.entry.target_label.clone(), c.entry.take))
        .collect();
    assert_eq!(
        saved.len(),
        2,
        "saved with each speaker's last sweep: {saved:?}"
    );
    let before = curves_of(&h);
    let before_spot = h.state().spot_measurement(0).cloned().expect("spot 1");
    // Each speaker's correction, dB on the solve's grid.
    let solve = |h: &mut Harness<'_, FlatfieldApp>| -> Vec<(String, Vec<f64>)> {
        step_until(h, |s| s.solved_review().is_some() && !s.is_solving());
        let s = h.state().solved_review().expect("solved");
        let freqs = flatfield_dsp::target::grid();
        let c = &s.primary.correction;
        (0..c.channels.len())
            .map(|ch| {
                (
                    c.channels[ch].name.clone(),
                    c.response_db(ch, 48_000.0, &freqs),
                )
            })
            .collect()
    };
    // Background Review already solved from spot 1 while on Measure.
    let was = solve(&mut h);
    reopen(&mut h);
    assert_eq!(h.state().screen(), Screen::Review);
    let after = curves_of(&h);
    assert_same_curves(&before, &after);
    let after_spot = h.state().spot_measurement(0).cloned().expect("spot 1");
    for (bc, ac) in before_spot.curves.iter().zip(&after_spot.curves) {
        assert_eq!(bc.label, ac.label);
        assert_eq!(bc.curve.f_lo, ac.curve.f_lo, "{} f_lo", bc.label);
        assert_eq!(
            bc.curve.uncalibrated_db, ac.curve.uncalibrated_db,
            "{} uncalibrated_db bit-identical",
            bc.label
        );
        assert_eq!(
            bc.curve.adjust_db, ac.curve.adjust_db,
            "{} adjust_db bit-identical",
            bc.label
        );
    }
    let now = solve(&mut h);
    assert_eq!(was.len(), now.len());
    for ((name, a), (_, b)) in was.iter().zip(&now) {
        let worst = a
            .iter()
            .zip(b)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0f64, f64::max);
        println!("{name}: correction after reopening differs by {worst:.6} dB at most");
        assert!(worst <= 0.01, "{name}: {worst:.4} dB");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// B4: Stop during a re-measure leaves the earlier run as it was, in the app and in
/// the file.
#[test]
fn stopped_remeasure_keeps_the_earlier_run() {
    let dir = test_dir("remeasure-stop");
    let mut h = app(Laptop::new(None), &dir);
    to_measure(&mut h);
    measure_current_spot(&mut h);
    let before = curves_of(&h);
    let path = h.state().active_session_path().expect("path").to_path_buf();
    let caps = spot1_captures(&path);
    let rounds = h.state().loop_view_of(0).expect("view").rounds;
    assert_eq!(caps.len(), 3 * rounds, "Left, Right, Both each round");
    let samples = |p: &Path| {
        Session::open(p)
            .unwrap()
            .session
            .captures
            .iter()
            .filter(|c| c.entry.spot_index == Some(1))
            .map(|c| c.samples.iter().map(|v| f64::from(*v)).sum::<f64>())
            .collect::<Vec<f64>>()
    };
    let sums = samples(&path);
    click(&mut h, "Measure this spot again", true);
    stop_in_round_two(&mut h, 0);
    assert_same_curves(&before, &curves_of(&h));
    assert_eq!(
        spot1_captures(&path),
        caps,
        "the file still holds the first run"
    );
    assert_eq!(samples(&path), sums, "with the first run's sound");
    reopen(&mut h);
    assert_same_curves(&before, &curves_of(&h));
    let _ = std::fs::remove_dir_all(&dir);
}

/// B4: a first measurement of a spot that is stopped leaves it unmeasured, also after
/// reopening.
#[test]
fn stopped_first_measurement_stays_unmeasured_after_reopen() {
    let dir = test_dir("first-stop");
    let mut h = app(Laptop::new(None), &dir);
    to_measure(&mut h);
    click(&mut h, "Measure spot 1", true);
    stop_in_round_two(&mut h, 0);
    assert_eq!(h.state().measured_spots(), 0);
    let path = h.state().active_session_path().expect("path").to_path_buf();
    assert!(
        spot1_captures(&path).is_empty(),
        "no takes from the stopped run"
    );
    click(&mut h, "Home", false);
    settle_files(&mut h);
    assert!(
        h.state().recent_entries().is_empty(),
        "0-spot session hidden from Home"
    );
    h.state_mut().open_session(&path);
    assert_eq!(
        h.state().measured_spots(),
        0,
        "still unmeasured after reopening"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// B4 and N11: an older session (3 plain takes per speaker at each spot, schema 1)
/// measured again at spot 1 keeps only the new rounds there, and is saved as schema 2.
#[test]
fn remeasure_of_an_old_three_take_session_drops_the_old_takes() {
    assert_eq!(
        CURRENT_SCHEMA_VERSION, 2,
        "played corrections need schema 2"
    );
    let dir = test_dir("old-remeasure");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let path = dir.join("old.flatfield");
    std::fs::copy(fixture.join("old_session_2spot.flatfield"), &path).unwrap();
    assert_eq!(
        Session::open(&path)
            .unwrap()
            .session
            .manifest
            .schema_version,
        1
    );
    let old = spot1_captures(&path);
    assert!(
        old.iter().any(|c| c.1 == 3),
        "the old session has take 3: {old:?}"
    );
    let mut h = app(Laptop::new(None), &dir);
    h.state_mut().open_session(&path);
    h.step();
    // Reopened sessions require a fresh Level check before retaking a spot.
    h.state_mut()
        .assume_level_reading(flatfield_app::safe_level::LevelReading {
            bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
            calibrated: true,
        });
    h.state_mut().set_screen(Screen::Measure);
    h.state_mut().select_spot(0);
    h.step();
    h.step();
    click(&mut h, "Measure this spot again", true);
    step_until(&mut h, |s| !s.is_measuring());
    h.step();
    assert_eq!(h.state().error_message(), None);
    let rounds = h.state().loop_view_of(0).expect("view").rounds;
    h.state_mut().finish_autosave();
    let caps = spot1_captures(&path);
    assert_eq!(
        caps.len(),
        3 * rounds,
        "{rounds} rounds of Left, Right, Both: {caps:?}"
    );
    assert!(caps.iter().all(|c| c.1 <= rounds), "{caps:?}");
    // The old takes were plain; every new take after round 1 played through the
    // correction, so none of the old ones is left.
    assert!(
        caps.iter().all(|c| c.2 == (c.1 > 1)),
        "only the new run's takes: {caps:?}"
    );
    assert_eq!(
        Session::open(&path)
            .unwrap()
            .session
            .manifest
            .schema_version,
        2,
        "saved in this build's schema"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
