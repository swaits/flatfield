//! The subwoofer (owner 2026-12-04: "Just need to make sure people include their sub
//! when they measure and don't try to do a sub only and non sub only measurement."):
//! the setup question, the reminder, the check that a declared subwoofer really played,
//! old session files, and the EasyEffects presets' high-pass. Every
//! path drives the real app on a fake speaker whose bass the test switches, over a room
//! with steady noise.

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::measure_loop::{LoopView, status_line};
use flatfield_app::sub::{DEEP_BASS_HZ, QUESTION, REMINDER};
use flatfield_app::theme::BOTTOM_BAR_HEIGHT;
use flatfield_app::{Decisions, FlatfieldApp, RecentSessions, Screen, TargetPreset};
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, PlayRecordRequest, RecordRequest,
    Result, StreamConfigDesc,
};
use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::sim::{Rng, SimSystem};
use flatfield_session::{ChannelLayout, Manifest, ScenarioKind, Session};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

const CAL: &str = include_str!("../fixtures/umik2_8199999.txt");
/// The fake speakers' low end with the subwoofer playing, and without it, Hz.
const WITH_SUB_HZ: f64 = 35.0;
const WITHOUT_SUB_HZ: f64 = 120.0;

/// Straining speakers clip what they play below this, Hz.
const STRAIN_BELOW_HZ: f64 = 120.0;

/// Speakers whose bass stops at a corner the test sets, in a room with steady noise.
struct Speakers {
    corner: AtomicU64,
    /// The amplitude the bass clips above (infinite: never).
    clip: AtomicU64,
    level: FakeBackend,
    take: AtomicU64,
    /// Zero keeps the plain bass-test speaker. Seats 1 and 2 hear different room modes.
    seat: AtomicUsize,
}

fn dev(name: &str, desc: &str, input: bool, output: bool) -> DeviceInfo {
    DeviceInfo {
        name: name.into(),
        is_input: input,
        is_output: output,
        is_default_input: false,
        is_default_output: output,
        is_measurement_mic: input,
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

impl Speakers {
    fn new(corner_hz: f64) -> Arc<Self> {
        let mut level = FakeBackend::delay_gain(240, 0.092);
        level.ambient = (0..48_000)
            .map(|i| 1e-4 * ((i * 7919 % 1000) as f64 / 500.0 - 1.0))
            .collect();
        Arc::new(Self {
            corner: AtomicU64::new(corner_hz.to_bits()),
            clip: AtomicU64::new(f64::INFINITY.to_bits()),
            level,
            take: AtomicU64::new(0),
            seat: AtomicUsize::new(0),
        })
    }

    /// From now on the bass clips just above a sweep at `dbfs`: clean at that level,
    /// straining at any louder one.
    fn strain_above(&self, dbfs: f64) {
        let limit = 1.05 * 10f64.powf(dbfs / 20.0);
        self.clip.store(limit.to_bits(), Ordering::SeqCst);
    }

    fn set_corner(&self, hz: f64) {
        self.corner.store(hz.to_bits(), Ordering::SeqCst);
    }
}

/// `played` with its content below [`STRAIN_BELOW_HZ`] clipped at `limit`: a speaker
/// that plays low notes cleanly up to there, then distorts and stops getting louder.
fn strain(played: &[f64], limit: f64) -> Vec<f64> {
    if limit.is_infinite() {
        return played.to_vec();
    }
    let lp = FilterSpec::Lowpass {
        f0: STRAIN_BELOW_HZ,
        q: 0.707,
    };
    let mut low = played.to_vec();
    Cascade::from_specs(&[lp, lp], 48_000.0).process(&mut low);
    played
        .iter()
        .zip(&low)
        .map(|(&x, &l)| x - l + l.clamp(-limit, limit))
        .collect()
}

impl Backend for Speakers {
    fn checks_mic_volume(&self, i: &str) -> bool {
        self.level.checks_mic_volume(i)
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        Ok(vec![
            dev("front:CARD=PCH,DEV=0", "HDA Intel PCH", false, true),
            dev("front:CARD=UMIK2,DEV=0", "UMIK-2", true, false),
        ])
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        let f0 = f64::from_bits(self.corner.load(Ordering::SeqCst));
        let limit = f64::from_bits(self.clip.load(Ordering::SeqCst));
        let seed = 1 + self.take.fetch_add(1, Ordering::SeqCst);
        let seat = self.seat.load(Ordering::SeqCst);
        let channels = req.output_channels();
        FakeBackend::with_closure(move |played| {
            let mut sys = SimSystem::flat(48_000.0);
            let hp = FilterSpec::Highpass { f0, q: 0.707 };
            sys.speaker = Cascade::from_specs(&[hp, hp], sys.fs);
            sys.gain = 0.3;
            sys.latency_s = 0.012;
            let driven = if seat == 0 {
                strain(played, limit)
            } else {
                // Feed the actual, possibly corrected sweep to each active speaker.
                // The dip needs boost, the 900 Hz peak identifies Left, and the
                // 250 Hz room mode swaps from peak to dip at the second seat.
                let mut driven = vec![0.0; played.len()];
                for &channel in &channels {
                    let mut path = played.to_vec();
                    let peak = |f0, gain_db| FilterSpec::Peaking {
                        f0,
                        q: 1.5,
                        gain_db,
                    };
                    Cascade::from_specs(
                        &[
                            peak(3_200.0, -9.0),
                            peak(900.0, if channel == 0 { 5.0 } else { -1.0 }),
                            peak(250.0, if seat == 1 { 3.0 } else { -3.0 }),
                        ],
                        sys.fs,
                    )
                    .process(&mut path);
                    for (sum, x) in driven.iter_mut().zip(path) {
                        *sum += x;
                    }
                }
                driven
            };
            let mut y = sys.run(&driven, 48_000);
            let mut room = Rng::new(seed);
            // 0.3: as loud at the mic as the Level fake (0.092), so the sweeps
            // agree with the level that was checked.
            for v in &mut y {
                *v = (*v + 3e-5 * room.gaussian()) * 0.3;
            }
            y
        })
        .play_record(o, i, req)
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

/// A fresh folder for one test.
fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("flatfield-sub-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).expect("temp dir");
    d
}

fn app_sized(
    speakers: &Arc<Speakers>,
    dir: &Path,
    size: Vec2,
    wgpu: bool,
) -> Harness<'static, FlatfieldApp> {
    let backend: Arc<Speakers> = Arc::clone(speakers);
    let sessions = dir.join("sessions");
    let recents = RecentSessions::at(dir.join("recent.json"));
    let b = Harness::builder().with_size(size).with_render_cursor(false);
    let b = if wgpu { b.wgpu() } else { b };
    let mut h = b.build_eframe(move |cc| {
        let mut a = FlatfieldApp::new(cc, backend, true);
        a.set_countdown_s(0.0);
        a.set_session_store(Some(sessions), Some(recents));
        a.set_theme_mode(flatfield_app::ThemeMode::Dark);
        a
    });
    wait(&mut h, |s| !s.devices_loading());
    h.state_mut().load_cal_bytes("8199999.txt", CAL.as_bytes());
    h.step();
    h
}

fn app(speakers: &Arc<Speakers>, dir: &Path) -> Harness<'static, FlatfieldApp> {
    app_sized(speakers, dir, Vec2::new(1280.0, 800.0), false)
}

fn wait(h: &mut Harness<'_, FlatfieldApp>, done: impl Fn(&FlatfieldApp) -> bool) {
    let started = std::time::Instant::now();
    while !done(h.state()) {
        h.step();
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(started.elapsed().as_secs() < 600, "condition never held");
    }
    h.step();
    h.step();
}

/// Click the first control named `label` (the rail, the page or the bottom bar).
fn click(h: &mut Harness<'_, FlatfieldApp>, label: &str) {
    h.get_all_by_label(label)
        .next()
        .unwrap_or_else(|| panic!("no {label}"))
        .click();
    h.step();
    h.step();
}

/// As [`click`], for a button (a heading or a rail row may share its words).
fn press(h: &mut Harness<'_, FlatfieldApp>, label: &str) {
    h.get_all_by_label(label)
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no {label} button"))
        .click();
    h.step();
    h.step();
}

fn enabled(h: &Harness<'_, FlatfieldApp>, label: &str) -> bool {
    !h.get_all_by_label(label)
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no {label} button"))
        .accesskit_node()
        .is_disabled()
}

fn shows(h: &Harness<'_, FlatfieldApp>, words: &str) -> bool {
    h.query_all_by_label_contains(words).next().is_some()
}

/// From Home: a new measurement of the setup on `card`, with the subwoofer question
/// answered by `answer` when given; left on the setup page.
fn new_setup(h: &mut Harness<'_, FlatfieldApp>, card: &str, answer: Option<&str>) {
    h.state_mut().start_new_measurement();
    h.step();
    h.step();
    click(h, card);
    if answer == Some("Yes") {
        press(h, "Add subwoofer");
    }
}

/// Measure the spot shown, whichever button offers it.
fn measure_with(h: &mut Harness<'_, FlatfieldApp>, button: &str) {
    press(h, button);
    assert!(h.state().is_measuring(), "{button} starts measuring");
    wait(h, |s| !s.is_measuring());
    assert_eq!(h.state().error_message(), None);
}

fn advance_to_level(h: &mut Harness<'_, FlatfieldApp>) {
    press(h, "Next: Connect");
    press(h, "Next: Level");
    assert_eq!(h.state().screen(), Screen::Level);
}

fn advance_to_measure(h: &mut Harness<'_, FlatfieldApp>) {
    advance_to_level(h);
    h.state_mut()
        .assume_level_reading(flatfield_app::safe_level::LevelReading {
            bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
            calibrated: true,
        });
    h.step();
    press(h, "Next: Measure");
    assert_eq!(h.state().screen(), Screen::Measure);
}

/// A saved session of one measured spot on speakers whose bass stops at `corner_hz`,
/// of a stereo setup with the subwoofer question answered by `answer`.
fn measured_file(dir: &Path, corner_hz: f64, answer: &str) -> PathBuf {
    let speakers = Speakers::new(corner_hz);
    let mut h = app(&speakers, dir);
    new_setup(&mut h, "Stereo", Some(answer));
    advance_to_measure(&mut h);
    measure_with(&mut h, "Measure spot 1");
    saved_path(h)
}

fn set_level_and_advance(h: &mut Harness<'_, FlatfieldApp>) {
    advance_to_level(h);
    press(h, "Start test sound");
    wait(h, |s| {
        s.level_view()
            .and_then(|v| v.assessment.as_ref())
            .is_some_and(|a| a.instruction.is_settled())
    });
    press(h, "Next: Measure");
    wait(h, |s| {
        s.screen() == Screen::Measure && !s.is_level_running()
    });
}

/// As [`measured_file`] with a subwoofer, after setting the level (which gives Measure
/// the headroom to try the speakers louder), on speakers whose bass stops at `corner_hz`
/// and, if `strains`, clips above that level.
fn measured_after_level(dir: &Path, corner_hz: f64, strains: bool) -> PathBuf {
    let speakers = Speakers::new(corner_hz);
    let mut h = app(&speakers, dir);
    new_setup(&mut h, "Stereo", Some("Yes"));
    set_level_and_advance(&mut h);
    if strains {
        speakers.strain_above(h.state().level_dbfs());
    }
    measure_with(&mut h, "Measure spot 1");
    saved_path(h)
}

/// The finished session file of the measurement in `h`.
fn saved_path(mut h: Harness<'static, FlatfieldApp>) -> PathBuf {
    let path = h
        .state()
        .active_session_path()
        .expect("autosaved")
        .to_path_buf();
    h.state_mut().finish_autosave();
    path
}

/// `file` as saved before the subwoofer question existed: the same, without the answer.
fn as_old_file(file: &Path, dir: &Path) -> PathBuf {
    let mut session = Session::open(file).expect("open").session;
    session.manifest.has_subwoofer = None;
    let old = dir.join("old.flatfield");
    session.save(&old).expect("save");
    let json = serde_json::to_string(&session.manifest).expect("manifest");
    assert!(!json.contains("has_subwoofer"), "an old file has no answer");
    old
}

fn stored_answer(path: &Path) -> Option<bool> {
    Session::open(path)
        .expect("open")
        .session
        .manifest
        .has_subwoofer
}

#[test]
fn setup_asks_about_a_subwoofer_where_there_may_be_one() {
    let dir = temp("question");
    let speakers = Speakers::new(WITH_SUB_HZ);
    let mut h = app(&speakers, &dir);

    new_setup(&mut h, "Laptop", None);
    assert!(!shows(&h, QUESTION) && !shows(&h, "Subwoofer"));
    assert!(enabled(&h, "Next: Connect"));

    for removed in ["Desktop speakers", "Stereo room", "Car"] {
        assert!(h.query_by_label(removed).is_none(), "{removed}");
    }
    click(&mut h, "Stereo");
    assert!(!shows(&h, QUESTION));
    assert_eq!(h.state().subwoofer_count(), 0);
    assert!(enabled(&h, "Next: Connect"));
    assert!(!enabled(&h, "Remove subwoofer"));
    press(&mut h, "Add subwoofer");
    press(&mut h, "Add subwoofer");
    assert_eq!(h.state().subwoofer_count(), 2);
    assert!(h.state().has_subwoofer());
    press(&mut h, "Remove subwoofer");
    press(&mut h, "Remove subwoofer");
    assert!(!h.state().has_subwoofer() && !h.state().needs_sub_answer());
    click(&mut h, "Home theater");
    assert!(!enabled(&h, "Next: Connect"));
    assert!(shows(&h, "Home theater preview"));
    assert!(shows(&h, "5.1"));
    press(&mut h, "Soundbar");
    assert!(shows(&h, "Count only speakers outside"));
    press(&mut h, "Add extra speaker");
    press(&mut h, "Add subwoofer");
    press(&mut h, "Customize");
    assert!(shows(&h, "Extras 1 · Subs 1"));
    press(&mut h, "Done");
    press(&mut h, "Speakers");
    assert!(shows(&h, "5.1"));
    press(&mut h, "Center");
    assert!(shows(&h, "4.1"));
    assert!(!enabled(&h, "Next: Connect"));

    // A saved file without an answer is asked on the setup page, never forced.
    for kind in [
        ScenarioKind::StereoRoom,
        ScenarioKind::DesktopWorkstation,
        ScenarioKind::Van,
    ] {
        let file = dir.join(format!("{kind:?}.flatfield"));
        Session::new(Manifest::new(kind, ChannelLayout::stereo()))
            .save(&file)
            .expect("save");
        h.state_mut().open_session(&file);
        h.step();
        h.step();
        assert_eq!(h.state().screen(), Screen::Review);
        assert!(!shows(&h, QUESTION), "{kind:?}: nothing asked on opening");
        click(&mut h, "What you're tuning");
        assert!(shows(&h, QUESTION), "{kind:?}");
        assert!(enabled(&h, "Next: Connect"), "{kind:?}: not forced");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stereo_seats_allow_large_groups_and_three_spots_for_a_single_listener() {
    let dir = temp("seat-count");
    let speakers = Speakers::new(WITHOUT_SUB_HZ);
    let mut h = app(&speakers, &dir);
    new_setup(&mut h, "Stereo", Some("No"));
    assert_eq!(h.state().spot_weights(), [1.0, 0.5, 1.0]);
    assert!(!enabled(&h, "Remove seat"));
    click(&mut h, "Flat");
    for setup in ["Laptop", "Home theater", "Stereo"] {
        click(&mut h, setup);
        assert_eq!(h.state().decisions().target, TargetPreset::Flat);
    }
    for seats in 2..=12 {
        press(&mut h, "Add seat");
        assert_eq!(h.state().spot_count(), seats);
        assert_eq!(h.state().spot_weights(), vec![1.0; seats]);
    }
    for _ in 1..12 {
        press(&mut h, "Remove seat");
    }
    assert_eq!(h.state().spot_count(), 3);
    assert_eq!(h.state().spot_weights(), [1.0, 0.5, 1.0]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Three seats have the same number of recordings as one seat. Record the last
/// one first, so a count alone cannot reconstruct either the plan or progress.
#[test]
fn stereo_resumes_three_seats_and_the_chosen_curve_in_any_order() {
    let dir = temp("three-seats");
    let speakers = Speakers::new(WITH_SUB_HZ);
    let mut h = app(&speakers, &dir);
    new_setup(&mut h, "Stereo", Some("Yes"));
    press(&mut h, "Add seat");
    press(&mut h, "Add seat");
    click(&mut h, "Flat");
    set_level_and_advance(&mut h);
    h.state_mut().select_spot(2);
    h.step();
    measure_with(&mut h, "Measure spot 3");
    let path = saved_path(h);
    let mut h = app(&speakers, &dir);
    h.state_mut().open_session(&path);
    h.step();
    assert_eq!(h.state().decisions().target, TargetPreset::Flat);
    assert_eq!(h.state().stereo_seats(), 3);
    assert_eq!(h.state().spot_weights(), [1.0; 3]);
    assert_eq!(h.state().measured_spots(), 1);
    assert!(h.state().spot_measurement(2).is_some());
    assert_eq!(h.state().current_spot(), 0);
    assert_eq!(h.state().subwoofer_count(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_reminder_shows_on_level_and_measure_only_with_a_subwoofer() {
    let dir = temp("reminder");
    let speakers = Speakers::new(WITH_SUB_HZ);
    let mut h = app(&speakers, &dir);
    for (card, answer, sub) in [
        ("Laptop", None, false),
        ("Stereo", Some("Yes"), true),
        ("Stereo", Some("No"), false),
    ] {
        new_setup(&mut h, card, answer);
        advance_to_level(&mut h);
        assert_eq!(shows(&h, REMINDER), sub, "{card} {answer:?} on Level");
        assert!(!shows(&h, QUESTION), "{card}: answered");
        h.state_mut()
            .assume_level_reading(flatfield_app::safe_level::LevelReading {
                bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
                calibrated: true,
            });
        h.step();
        press(&mut h, "Next: Measure");
        assert_eq!(h.state().screen(), Screen::Measure);
        assert_eq!(shows(&h, REMINDER), sub, "{card} {answer:?} on Measure");
        assert!(!shows(&h, QUESTION), "{card}: answered");
    }

    // A changed system needs a fresh level check even when the old setup had reached Measure.
    new_setup(&mut h, "Laptop", None);
    advance_to_measure(&mut h);
    click(&mut h, "What you're tuning");
    click(&mut h, "Stereo");
    assert!(!h.state().step_unlocked(Screen::Measure));
    press(&mut h, "Add subwoofer");
    advance_to_measure(&mut h);
    assert!(shows(&h, REMINDER) && enabled(&h, "Measure spot 1"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_spot_without_deep_bass_is_pointed_out_and_can_be_measured_again() {
    let dir = temp("missing");
    let speakers = Speakers::new(WITH_SUB_HZ);
    let mut h = app(&speakers, &dir);
    new_setup(&mut h, "Stereo", Some("Yes"));
    advance_to_measure(&mut h);

    // The subwoofer playing (35 Hz): nothing to say.
    measure_with(&mut h, "Measure spot 1");
    let low = h.state().spot_low_ends()[0].expect("spot 1 low end");
    assert!(low <= DEEP_BASS_HZ, "with the sub: {low:.0} Hz");
    assert_eq!(h.state().missing_sub(), None);
    assert!(!shows(&h, "deep bass") && shows(&h, REMINDER));

    // Switched off part way (120 Hz at spot 2).
    speakers.set_corner(WITHOUT_SUB_HZ);
    press(&mut h, "Next spot");
    measure_with(&mut h, "Measure spot 2");
    let low = h.state().spot_low_ends()[1].expect("spot 2 low end");
    assert!((90.0..180.0).contains(&low), "without the sub: {low:.0} Hz");
    assert!(shows(&h, "Spot 2 has much less deep bass than spot 1"));
    assert!(enabled(&h, "Next spot"), "going on is never blocked");

    // Finish spot 3 so Measure completes and unlocks Review & Export.
    speakers.set_corner(WITH_SUB_HZ);
    press(&mut h, "Next spot");
    measure_with(&mut h, "Measure spot 3");
    wait(&mut h, |s| !s.is_solving() && s.solved_review().is_some());

    // The two good spots have the same simulated speaker but different
    // room noise. Either can measure deeper. Check the actual comparison.
    let ends = h.state().spot_low_ends().to_vec();
    let first = ends[0].expect("spot 1 low end");
    let third = ends[2].expect("spot 3 low end");
    assert!(first <= DEEP_BASS_HZ && third <= DEEP_BASS_HZ, "{ends:?}");
    let reference = if third < first { 3 } else { 1 };
    let warning = format!("Spot 2 has much less deep bass than spot {reference}");

    // Review and Export say it too, and lead back to the spot.
    for step in ["Review", "Export"] {
        click(&mut h, step);
        assert!(shows(&h, &warning), "on {step}: {warning}, {ends:?}");
        press(&mut h, "Go to spot 2");
        assert_eq!(h.state().screen(), Screen::Measure, "from {step}");
        assert_eq!(h.state().current_spot(), 1);
        assert!(!h.state().is_measuring(), "no sound before it is asked for");
    }

    // The sub back on, measured again from the offer: settled.
    speakers.set_corner(WITH_SUB_HZ);
    press(&mut h, "Measure spot 2 again");
    wait(&mut h, |s| !s.is_measuring());
    assert_eq!(h.state().missing_sub(), None);
    assert!(!shows(&h, "deep bass"));

    // Never on: no spot has deep bass. Without a declared sub, nothing to say.
    speakers.set_corner(WITHOUT_SUB_HZ);
    for (answer, warned) in [("Yes", true), ("No", false)] {
        new_setup(&mut h, "Stereo", Some(answer));
        advance_to_measure(&mut h);
        measure_with(&mut h, "Measure spot 1");
        assert_eq!(shows(&h, "Spot 1 has no deep bass"), warned, "{answer}");
        assert_eq!(h.state().missing_sub().is_some(), warned);
        assert!(enabled(&h, "Next spot"));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_old_session_opens_unchanged_and_asks_only_to_measure_again() {
    let dir = temp("old");
    let old = as_old_file(&measured_file(&dir, WITHOUT_SUB_HZ, "Yes"), &dir);
    let before = std::fs::read(&old).expect("read");

    let speakers = Speakers::new(WITH_SUB_HZ);
    let mut h = app(&speakers, &dir);
    h.state_mut().open_session(&old);
    h.step();
    h.step();
    assert_eq!(h.state().error_message(), None);
    assert_eq!(h.state().screen(), Screen::Review);
    assert_eq!(h.state().stereo_seats(), 1);
    assert_eq!(h.state().spot_weights(), [1.0, 0.5, 1.0]);
    assert!(!h.state().has_subwoofer(), "unknown counts as none");
    for step in ["Review", "Export", "Home"] {
        click(&mut h, step);
        assert!(!shows(&h, QUESTION), "not asked on {step}");
        assert!(!shows(&h, "deep bass") && !shows(&h, REMINDER), "{step}");
    }
    h.state_mut().finish_autosave();
    assert!(
        std::fs::read(&old).expect("read") == before,
        "file untouched"
    );

    // Measuring a spot again: the question first.
    h.state_mut().open_session(&old);
    h.step();
    click(&mut h, "Measure");
    h.state_mut().select_spot(0);
    h.step();
    h.step();
    assert!(shows(&h, QUESTION));
    assert!(!enabled(&h, "Measure this spot again"));
    click(&mut h, "Yes");
    // That spot was measured without the sub: said at once.
    assert!(shows(&h, "Spot 1 has no deep bass"));
    // Reopened sessions require a fresh Level check before retaking a spot.
    h.state_mut()
        .assume_level_reading(flatfield_app::safe_level::LevelReading {
            bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
            calibrated: true,
        });
    h.step();
    // The sub is on now: this spot is re-measured with it, and saved with the answer.
    measure_with(&mut h, "Measure this spot again");
    h.state_mut().finish_autosave();
    assert_eq!(stored_answer(&old), Some(true));
    h.state_mut().open_session(&old);
    assert!(h.state().has_subwoofer(), "kept across reopening");
    assert_eq!(h.state().missing_sub(), None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn answering_on_an_opened_session_is_saved_without_measuring() {
    let dir = temp("answer");
    let old = as_old_file(&measured_file(&dir, WITHOUT_SUB_HZ, "No"), &dir);
    let speakers = Speakers::new(WITHOUT_SUB_HZ);
    let mut h = app(&speakers, &dir);
    h.state_mut().open_session(&old);
    h.step();
    click(&mut h, "What you're tuning");
    click(&mut h, "Yes");
    h.state_mut().finish_autosave();
    assert_eq!(stored_answer(&old), Some(true));
    // And the check applies to what was measured: this one lacked the sub.
    h.state_mut().open_session(&old);
    h.step();
    h.step();
    assert!(shows(&h, "Spot 1 has no deep bass"));
    // A captured session keeps both its setup and the answer.
    click(&mut h, "What you're tuning");
    let setup = h.state().scenario();
    for card in ["Laptop", "Home theater"] {
        click(&mut h, card);
        assert_eq!(h.state().scenario(), setup);
        assert_eq!(h.state().measured_spots(), 1);
        assert!(h.state().has_subwoofer(), "{card}: the answer is kept");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// What the export says about one app's preset(s): whether the written files carry a
/// high-pass, the corner (for EasyEffects), and its steps and web page.
struct PresetExport {
    app: &'static str,
    has_high_pass: bool,
    high_pass: Option<f64>,
    steps: String,
    page: String,
    has_volume_section: bool,
}

/// Save every format of the session open in `h` and return what every format says about
/// its high-pass, and the README.
fn export_presets(
    h: &mut Harness<'_, FlatfieldApp>,
    dir: &Path,
    name: &str,
) -> (Vec<PresetExport>, String) {
    wait(h, |s| !s.is_solving() && s.solved_review().is_some());
    click(h, "Export");
    wait(h, |s| {
        s.solved_review()
            .is_some_and(|r| s.export_state().is_ready_for(r))
    });
    h.state_mut().export_state_mut().set_parent_folder(dir);
    h.state_mut().export_state_mut().set_name(name);
    h.step();
    press(h, "Save all formats");
    wait(h, |s| !s.export_state().is_saving());
    let state = h.state().export_state();
    let mut apps = Vec::new();
    for (app, format, has_volume_section) in [
        ("easyeffects", flatfield_export::FormatId::Easyeffects, true),
        ("convolver", flatfield_export::FormatId::Convolver, true),
        ("pipewire", flatfield_export::FormatId::Pipewire, false),
        ("camilladsp", flatfield_export::FormatId::Camilladsp, false),
        (
            "equalizer-apo",
            flatfield_export::FormatId::EqualizerApo,
            false,
        ),
        ("generic-peq", flatfield_export::FormatId::GenericPeq, false),
    ] {
        let result = state
            .results()
            .iter()
            .find(|r| r.profile_id == app)
            .unwrap_or_else(|| panic!("{app}: no result"));
        let saved = result.outcome.as_ref().expect("saved");
        assert!(
            saved
                .verification
                .as_ref()
                .is_ok_and(|v| v.passed || (app == "convolver" && v.max_error_db <= 0.10)),
            "{app}: round-trip verification failed: {:?}",
            saved.verification
        );
        let page = std::fs::read_to_string(result.dir.join("index.html")).expect("page");
        if app == "easyeffects" {
            let presets: Vec<PathBuf> = std::fs::read_dir(&result.dir)
                .expect("app folder")
                .map(|e| e.expect("entry").path())
                .filter(|f| f.extension().is_some_and(|e| e == "json"))
                .collect();
            assert!(!presets.is_empty(), "{app}: presets saved");
            for preset in presets {
                let high_pass = flatfield_export::read_limiting(&preset)
                    .expect("read")
                    .unwrap_or_else(|| panic!("{}: no limiter", preset.display()))
                    .high_pass_hz;
                apps.push(PresetExport {
                    app,
                    has_high_pass: high_pass.is_some(),
                    high_pass,
                    steps: saved.instructions_markdown.clone(),
                    page: page.clone(),
                    has_volume_section,
                });
            }
        } else {
            let hp = flatfield_export::has_high_pass(format, &saved.written_files);
            apps.push(PresetExport {
                app,
                has_high_pass: hp,
                high_pass: None,
                steps: saved.instructions_markdown.clone(),
                page,
                has_volume_section,
            });
        }
    }
    (apps, state.readme().to_string())
}

/// Open `file` and save every format; check that every format has a high-pass exactly
/// when `high_pass`, that EasyEffects/Convolver texts say so, and that the README notes
/// the subwoofer's missing high-pass exactly when `sub`. Returns the high-pass corners
/// and the evidenced playable low edges of the speakers.
fn check_presets(
    h: &mut Harness<'_, FlatfieldApp>,
    dir: &Path,
    file: &Path,
    name: &str,
    sub: bool,
    high_pass: bool,
) -> (Vec<f64>, Vec<f64>) {
    h.state_mut().open_session(file);
    h.step();
    assert_eq!(h.state().has_subwoofer(), sub, "{name}");
    let (apps, readme) = export_presets(h, &dir.join("out"), name);
    for a in &apps {
        let app = a.app;
        assert_eq!(
            a.has_high_pass, high_pass,
            "{name}, {app}: high-pass {:?}",
            a.high_pass
        );
        if a.has_volume_section {
            for (kind, text) in [("steps", &a.steps), ("web page", &a.page)] {
                assert!(
                    !text.contains("exact, quieter") && !text.contains("volume back"),
                    "{name}, {app} {kind}: the old pair is gone"
                );
                assert!(text.contains("About the volume"), "{name}, {app} {kind}");
                assert_eq!(
                    text.contains("high-pass"),
                    high_pass,
                    "{name}, {app} {kind}: {text}"
                );
            }
        }
    }
    let note = "The exported presets have **no high-pass filter** here";
    assert_eq!(readme.contains(note), sub, "{name}: {readme}");
    // With a subwoofer the note saying there is none is the only mention.
    if sub {
        assert_eq!(readme.matches("high-pass").count(), 1, "{readme}");
    }
    let corners = apps.iter().filter_map(|a| a.high_pass).collect();
    let solved = h.state().solved_review().expect("solved");
    let low_ends = solved.regions.iter().map(|r| r.playable_low_hz).collect();
    (corners, low_ends)
}

fn assert_stereo_solve(h: &mut Harness<'_, FlatfieldApp>) -> [f64; 2] {
    wait(h, |s| !s.is_solving() && s.solved_review().is_some());
    let solved = h.state().solved_review().unwrap();
    assert_eq!(solved.spot_count, 2);
    assert_eq!(solved.decisions.target, TargetPreset::HarmanRoom);
    assert_eq!(solved.decisions.room_free_from_hz, None);
    assert!(solved.decisions.to_rules().bank_density.is_empty());
    assert_eq!(solved.speaker_plots.len(), 2);
    assert!(solved.after_error_db < solved.before_error_db);
    assert_eq!(h.state().spot_weights(), [1.0, 1.0]);
    assert_eq!(h.state().measured_spots(), 2);
    // Distinct peaks should survive reconstruction from the raw sweeps.
    let level = |spot, speaker, hz| {
        let curves = &h.state().spot_measurement(spot).unwrap().curves;
        let c = &curves.iter().find(|c| c.label == speaker).unwrap().curve;
        c.uncalibrated_db[c.freqs_hz.partition_point(|&f| f < hz)]
    };
    for i in 0..2 {
        assert!(level(i, "Left", 900.0) - level(i, "Right", 900.0) > 3.0);
    }
    for label in ["Left", "Right"] {
        assert!(level(0, label, 250.0) - level(1, label, 250.0) > 3.0);
    }
    [solved.before_error_db, solved.after_error_db]
}

fn assert_stereo_archive(path: &Path, kind: ScenarioKind, sub: bool) {
    let session = Session::open(path).expect("open").session;
    let m = &session.manifest;
    assert_eq!(m.scenario, kind);
    assert_eq!(m.channel_layout, ChannelLayout::stereo());
    assert_eq!(m.has_subwoofer, Some(sub));
    assert_eq!(m.subwoofer_count, sub.then_some(2));
    assert_eq!(m.spots.len(), 2);
    for (i, spot) in m.spots.iter().enumerate() {
        assert_eq!(spot.index, i + 1);
        assert_eq!(spot.seat, Some(format!("Seat {}", i + 1)));
        assert_eq!(spot.weight, 1.0);
        assert!(
            session.captures.iter().any(|c| {
                c.entry.spot_index == Some(spot.index) && c.entry.channels_played == [0, 1]
            }),
            "both speakers play together at seat {}",
            spot.index
        );
        for channel in 0..=1 {
            assert!(session.captures.iter().any(|c| {
                c.entry.spot_index == Some(spot.index)
                    && c.entry.channels_played == [channel]
                    && c.entry
                        .played_through
                        .as_ref()
                        .is_some_and(|p| !p.filters.is_empty())
            }));
        }
    }
    let quietest = session
        .captures
        .iter()
        .filter_map(|c| c.entry.played_through.as_ref())
        .map(|p| p.gain_db)
        .fold(f64::INFINITY, f64::min);
    assert!(quietest < -6.0, "quietest played correction {quietest} dB");
    let d: Decisions = serde_json::from_value(session.decisions).expect("saved decisions");
    assert_eq!(d.target, TargetPreset::HarmanRoom);
}

fn assert_stereo_exports(h: &Harness<'_, FlatfieldApp>) {
    for profile in flatfield_export::builtin_profiles() {
        let result = h
            .state()
            .export_state()
            .results()
            .iter()
            .find(|r| r.profile_id == profile.id)
            .unwrap_or_else(|| panic!("missing {}", profile.id));
        let saved = result.outcome.as_ref().expect("saved");
        assert_eq!(saved.steps_curve, "Harman room");
        let db = flatfield_export::read_back_response_db(
            &profile,
            &saved.written_files,
            &["Left".into(), "Right".into()],
            &[900.0, 3_200.0],
        )
        .unwrap_or_else(|e| panic!("{}: {e}", profile.id));
        assert_eq!(db.len(), 2);
        // The left peak needs a deeper cut. Both speakers need the 3.2 kHz dip filled.
        if profile.takes_one_eq_only() {
            assert_eq!(db[0], db[1], "{}: one EQ for both", profile.id);
        } else {
            assert!(db[1][0] - db[0][0] > 3.0, "{} {db:?}", profile.id);
        }
        assert!(
            db.iter().all(|v| v[1] > v[0] + 1.0),
            "{} {db:?}",
            profile.id
        );
    }
}

#[test]
fn stereo_measures_refines_saves_and_exports_two_seats() {
    // A capable sub extends below the 31.5 Hz band used to stop refinement.
    for (answer, corner) in [("Yes", 20.0), ("No", WITHOUT_SUB_HZ)] {
        let dir = temp(&format!("stereo-{answer}"));
        let speakers = Speakers::new(corner);
        let mut h = app(&speakers, &dir);
        let sub = answer == "Yes";
        press(&mut h, "New measurement");
        assert_eq!(h.state().screen(), Screen::Scenario);
        click(&mut h, "Stereo");
        assert_eq!(h.state().decisions().target, TargetPreset::HarmanRoom);
        if sub {
            press(&mut h, "Add subwoofer");
            press(&mut h, "Add subwoofer");
        }
        press(&mut h, "Add seat");
        assert_eq!(h.state().spot_count(), 2);
        assert_eq!(h.state().has_subwoofer(), sub);
        advance_to_measure(&mut h);
        assert_eq!(shows(&h, REMINDER), sub);
        for seat in 1..=2 {
            speakers.seat.store(seat, Ordering::SeqCst);
            measure_with(&mut h, &format!("Measure spot {seat}"));
            let view = h.state().loop_view_of(seat - 1).unwrap();
            assert!(view.rounds >= 2);
            if sub {
                assert!(
                    view.bands.iter().any(|f| (31.0..32.0).contains(f)),
                    "{:?}",
                    view.bands
                );
            }
            for label in ["Left", "Right"] {
                let c = view.charts.iter().find(|c| c.label == label).unwrap();
                assert!(c.through.is_some() && !c.measured.is_empty());
            }
            if seat == 1 {
                press(&mut h, "Next spot");
            }
        }
        assert_eq!(h.state().missing_sub(), None);
        press(&mut h, "Next: Review");
        assert_eq!(h.state().screen(), Screen::Review);
        let errors = assert_stereo_solve(&mut h);
        eprintln!("Two seats with sub = {sub}, error before/after EQ in dB: {errors:?}");
        let kind = h.state().scenario().to_session_kind();
        let path = saved_path(h);
        assert_stereo_archive(&path, kind, sub);

        let mut h = app(&speakers, &dir);
        h.state_mut().open_session(&path);
        h.step();
        assert_eq!(h.state().screen(), Screen::Review);
        assert_eq!(h.state().has_subwoofer(), sub);
        assert_eq!(h.state().scenario().to_session_kind(), kind);
        assert_eq!(h.state().stereo_seats(), 2);
        assert_eq!(h.state().subwoofer_count(), if sub { 2 } else { 0 });
        let restored = assert_stereo_solve(&mut h);
        for (live, reopened) in errors.into_iter().zip(restored) {
            assert!(
                (live - reopened).abs() < 0.01,
                "{live} became {reopened} dB"
            );
        }
        let (apps, readme) = export_presets(&mut h, &dir, "Stereo");
        assert!(readme.contains("Harman room"));
        if sub {
            assert!(apps.iter().all(|a| !a.has_high_pass));
        }
        assert_stereo_exports(&h);
        h.state_mut().change_target_and_remeasure();
        assert_eq!(h.state().spot_count(), 2);
        assert_eq!(h.state().subwoofer_count(), if sub { 2 } else { 0 });
        assert_eq!(h.state().measured_spots(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The presets' steep high-pass (owner 2026-12-05, 2026-12-07: only from clean evidence,
/// in every format): never with a subwoofer, even on band-limited/straining speakers;
/// none without one on clean full-range speakers; one in EVERY format on band-limited
/// speakers with an evidenced out-of-bounds low end, placed well below their playable
/// low edge.
#[test]
fn the_preset_never_high_passes_a_subwoofer() {
    for (tag, corner_hz, strains, expect_hp_without_sub) in [
        ("bandlimited-strain", WITHOUT_SUB_HZ, true, true),
        ("fullrange-clean", WITH_SUB_HZ, false, false),
    ] {
        let dir = temp(&format!("export-{tag}"));
        let with = measured_after_level(&dir, corner_hz, strains);
        let without = as_old_file(&with, &dir);
        let speakers = Speakers::new(corner_hz);
        let mut h = app(&speakers, &dir);

        // With a subwoofer: never a high-pass in any format.
        check_presets(&mut h, &dir, &with, &format!("{tag}-sub"), true, false);

        // Without one: high-pass in every format iff evidenced out-of-band / strain.
        let (corners, low_ends) = check_presets(
            &mut h,
            &dir,
            &without,
            &format!("{tag}-no-sub"),
            false,
            expect_hp_without_sub,
        );
        println!("{tag}: playable low edges {low_ends:.1?} Hz, high-pass {corners:.1?} Hz");
        if expect_hp_without_sub {
            let low = low_ends.iter().copied().fold(f64::INFINITY, f64::min);
            let want = flatfield_export::high_pass_for(&low_ends).expect("a corner");
            assert!(!corners.is_empty());
            for c in corners {
                assert!((c - want).abs() < 0.05, "corner {c} Hz, want {want} Hz");
                assert!(c < low, "corner {c} Hz under the playable edge {low} Hz");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Texts painted cut short with "…" whose middle lies in `area`.
fn cut_in(h: &Harness<'_, FlatfieldApp>, area: egui::Rect) -> Vec<String> {
    fn walk(s: &egui::Shape, area: egui::Rect, out: &mut Vec<String>) {
        match s {
            egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, area, out)),
            egui::Shape::Text(t)
                if t.galley.elided
                    && area.contains(t.galley.rect.translate(t.pos.to_vec2()).center()) =>
            {
                out.push(t.galley.text().to_string());
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for c in &h.output().shapes {
        walk(&c.shape, area, &mut out);
    }
    out
}

fn assert_measure_fits(h: &Harness<'_, FlatfieldApp>, size: Vec2, state: &str) {
    // The page may scroll down to the charts (Review's own chart per speaker); it is
    // never wider than the window.
    let page = h.state().page_content_rect().expect("page");
    let charts = h.state().measure_charts_rect().expect("charts");
    assert!(
        charts.height() >= 300.0 && charts.right() <= size.x + 0.5,
        "{state} at {size:?}: charts {charts:?}"
    );
    assert!(
        page.right() <= size.x + 0.5,
        "{state} at {size:?}: page {page:?}"
    );
    let cut = cut_in(
        h,
        egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(size.x, charts.top())),
    );
    assert!(
        !cut.iter().any(|t| t.contains("sub")),
        "{state} at {size:?}: cut short {cut:?}"
    );
}

/// With a subwoofer the Measure page still fits a phone and a 720p window, unanswered,
/// with the reminder and with the finding; and no "…" is left against "Next: Export".
#[test]
fn the_subwoofer_words_fit_and_no_stray_dots_sit_by_next_export() {
    for size in [Vec2::new(420.0, 860.0), Vec2::new(1280.0, 720.0)] {
        let dir = temp(&format!("fit-{}", size.x));
        let speakers = Speakers::new(WITHOUT_SUB_HZ);
        let mut h = app_sized(&speakers, &dir, size, false);
        h.state_mut().start_new_measurement();
        h.step();
        advance_to_measure(&mut h);
        h.state_mut().set_screen(Screen::Scenario);
        h.step();
        click(&mut h, "Stereo");
        press(&mut h, "Add subwoofer");
        advance_to_measure(&mut h);
        assert_measure_fits(&h, size, "reminder");
        measure_with(&mut h, "Measure spot 1");
        // The together sweep played uncorrected (no part of the correction is shared):
        // its chart shows the estimate, not a "prediction" lying on top of it.
        let view = h.state().loop_view_of(0).expect("view");
        for c in &view.charts {
            assert!(c.steady.is_some(), "{}", c.label);
            assert_eq!(
                c.predicted.is_some(),
                c.label != "All together",
                "{}",
                c.label
            );
            assert_eq!(
                c.through.is_some(),
                c.label != "All together",
                "{}",
                c.label
            );
        }
        assert!(shows(&h, "Spot 1 has no deep bass"));
        assert_measure_fits(&h, size, "finding");
        for spot in 2..=h.state().spot_count() {
            press(&mut h, "Next spot");
            measure_with(&mut h, &format!("Measure spot {spot}"));
        }
        press(&mut h, "Next: Review");
        assert_eq!(h.state().screen(), Screen::Review);
        wait(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
        let bar =
            egui::Rect::from_min_max(egui::pos2(0.0, size.y - BOTTOM_BAR_HEIGHT), size.to_pos2());
        if size.x < 700.0 {
            assert_eq!(
                cut_in(&h, bar),
                Vec::<String>::new(),
                "stray … by Next: Export"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn the_measure_headline_is_never_blank_while_measuring() {
    let starting = status_line(&LoopView::default(), None, "Spot 1 of 3");
    assert_eq!(starting, "Spot 1 of 3 · getting ready");
    let ending = LoopView {
        rounds: 2,
        ..LoopView::default()
    };
    assert_eq!(
        status_line(&ending, None, "Spot 1 of 3"),
        "Spot 1 of 3 · finishing"
    );
}

/// Offscreen wgpu renders (never a window): setup with the question at 420 px, and
/// Measure with the finding, into `$FLATFIELD_SHOTS`.
#[test]
#[ignore = "writes screenshots to $FLATFIELD_SHOTS"]
fn sub_screenshots() {
    let out = PathBuf::from(std::env::var("FLATFIELD_SHOTS").expect("FLATFIELD_SHOTS"));
    std::fs::create_dir_all(&out).unwrap();
    let dir = temp("shots");
    let speakers = Speakers::new(WITHOUT_SUB_HZ);
    let mut h = app_sized(&speakers, &dir, Vec2::new(420.0, 860.0), true);
    new_setup(&mut h, "Stereo", None);
    h.run_steps(3);
    h.render()
        .expect("render")
        .save(out.join("sub-setup-420.png"))
        .unwrap();
    press(&mut h, "Add subwoofer");
    advance_to_measure(&mut h);
    measure_with(&mut h, "Measure spot 1");
    h.run_steps(5);
    h.render()
        .expect("render")
        .save(out.join("sub-measure-420.png"))
        .unwrap();
    for spot in 2..=h.state().spot_count() {
        press(&mut h, "Next spot");
        measure_with(&mut h, &format!("Measure spot {spot}"));
    }
    press(&mut h, "Next: Review");
    wait(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    h.run_steps(5);
    h.render()
        .expect("render")
        .save(out.join("sub-review-420.png"))
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
