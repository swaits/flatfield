//! The whole visible path on a fake backend that reports this laptop's real
//! device names: Home → What you're tuning → Connect → Level → Measure (2 spots, one
//! sweep spoiled by a noise and measured again) → Review → Export. Clicks every rail
//! item and every primary button and checks what each one does (project
//! rule); Back works from every step; the rail lists no step that cannot be entered
//! (no Verify).

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::theme::{self, BOTTOM_BAR_HEIGHT};
use flatfield_app::{Dot, FlatfieldApp, Scenario, Screen};
use flatfield_audio::{
    AudioError, Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, PlayRecordRequest,
    RecordRequest, Result, StreamConfigDesc,
};
use flatfield_dsp::sim::{Rng, SimSystem};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

pub(super) const CAL: &str = include_str!("../fixtures/umik2_8199999.txt");

/// This laptop's devices (after collapsing aliases), with fake audio behind
/// them. The first `fail_first` mic opens fail as "not found"; play call
/// number `bark_on` (1-based, counted over the whole run; one call is one
/// speaker's stream of 3 sweeps, or a single re-take) gets a loud noise in its
/// second sweep.
pub(super) struct Laptop {
    level: FakeBackend,
    measure: FakeBackend,
    fail_first: AtomicUsize,
    /// Measure streams played so far.
    played: Arc<AtomicUsize>,
    /// The stream (1-based count) a noise spoils; `usize::MAX` for none.
    bark_on: Arc<AtomicUsize>,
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
    pub(super) fn new(fail_first: usize, bark_on: Option<usize>) -> Arc<Self> {
        let mut level = FakeBackend::delay_gain(240, 0.092); // ~70 dB per band with the UMIK-2 cal
        level.ambient = (0..48_000)
            .map(|i| 1e-4 * ((i * 7919 % 1000) as f64 / 500.0 - 1.0))
            .collect();
        let played = Arc::new(AtomicUsize::new(0));
        let bark = Arc::new(AtomicUsize::new(bark_on.unwrap_or(usize::MAX)));
        let (n, b) = (Arc::clone(&played), Arc::clone(&bark));
        Arc::new(Self {
            level,
            measure: FakeBackend::with_closure(move |played| {
                let k = n.fetch_add(1, Ordering::SeqCst) + 1;
                let mut sys = SimSystem::laptop(48_000.0);
                sys.seed = k as u64;
                let mut y = sys.run(played, 48_000);
                if b.load(Ordering::SeqCst) == k {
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
            fail_first: AtomicUsize::new(fail_first),
            played,
            bark_on: bark,
        })
    }

    /// Spoil the stream `ahead` streams from now (1 = the next one).
    fn bark_in(&self, ahead: usize) {
        self.bark_on
            .store(self.played.load(Ordering::SeqCst) + ahead, Ordering::SeqCst);
    }

    fn gate(&self, input: &str) -> Result<()> {
        if self.fail_first.load(Ordering::SeqCst) > 0 {
            self.fail_first.fetch_sub(1, Ordering::SeqCst);
            return Err(AudioError::DeviceNotFound(input.to_string()));
        }
        Ok(())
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
            dev("hdmi:CARD=PCH,DEV=0", "HDA Intel PCH", false, true),
            dev(
                "front:CARD=DemoCamera,DEV=0",
                "Demo USB Camera",
                true,
                false,
            ),
            dev("front:CARD=UMIK2,DEV=0", "UMIK-2", true, false),
        ];
        d[0].card_desc = None;
        d[0].is_default_output = true;
        Ok(d)
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        self.gate(i)?;
        self.measure.play_record(o, i, req)
    }
    fn record(&self, i: &str, req: RecordRequest) -> Result<Capture> {
        self.gate(i)?;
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
    fn play_listen(&self, o: &str, req: flatfield_audio::ListenStreamRequest) -> Result<()> {
        self.level.play_listen(o, req)
    }
}

const FRAME_CAP: usize = 2_000_000;

/// The pause between frames while waiting for background work that stays done once
/// reached. Frames drawn back to back take as much CPU as the solver being waited
/// for; the wait is still counted in frames, never wall-clock time, so a loaded
/// machine cannot make a correct run fail.
const WAIT_PAUSE: std::time::Duration = std::time::Duration::from_millis(40);

/// Draw frames until `cond` holds. For states that stay once reached: a state
/// that only passes through needs its own frame-by-frame loop.
pub(super) fn step_until(h: &mut Harness<'_, FlatfieldApp>, cond: impl Fn(&FlatfieldApp) -> bool) {
    for _ in 0..FRAME_CAP {
        h.step();
        if cond(h.state()) {
            return;
        }
        std::thread::sleep(WAIT_PAUSE);
    }
    panic!("condition never held");
}

pub(super) fn click(h: &mut Harness<'_, FlatfieldApp>, label: &str, button: bool) {
    h.get_all_by_label(label)
        .find(|n| !button || n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no {label}"))
        .click();
    h.step();
    h.step();
}

/// Click a control that may be scrolled out of view (the content area scrolls):
/// scroll it into view, then click through the accessibility action, which egui
/// turns into the same widget click a pointer press produces.
fn click_scrolled(h: &mut Harness<'_, FlatfieldApp>, label: &str, button: bool) {
    h.get_all_by_label(label)
        .find(|n| !button || n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no {label}"))
        .scroll_to_me();
    h.step();
    h.step();
    h.get_all_by_label(label)
        .find(|n| !button || n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no {label}"))
        .click_accesskit();
    h.step();
    h.step();
}

/// Wait until Export has worked out every app's numbers for the current correction.
pub(super) fn wait_export_ready(h: &mut Harness<'_, FlatfieldApp>) {
    step_until(h, |s| {
        s.solved_review()
            .is_some_and(|r| s.export_state().is_ready_for(r))
    });
    h.step();
}

pub(super) fn wait_saved(h: &mut Harness<'_, FlatfieldApp>) {
    step_until(h, |s| !s.export_state().is_saving());
    // The README card appears once its layout is measured, a few frames later.
    step_until(h, |s| {
        s.export_state().readme().is_empty() || s.export_state().readme_shown()
    });
    h.step();
}

/// Navigate via the guided flow from Home to Measure (loading the UMIK-2 calibration on Connect).
pub(super) fn go_to_measure(h: &mut Harness<'_, FlatfieldApp>, load_cal: bool) {
    click(h, "New measurement", true);
    click(h, "Next: Connect", true);
    if load_cal {
        h.state_mut().load_cal_bytes("8199999.txt", CAL.as_bytes());
        h.step();
    }
    click(h, "Next: Level", true);
    h.state_mut()
        .assume_level_reading(flatfield_app::safe_level::LevelReading {
            bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
            calibrated: load_cal,
        });
    h.step();
    click(h, "Next: Measure", true);
    assert_eq!(h.state().screen(), Screen::Measure);
}

/// Finish all measurement spots (and any close-mic sweeps) on Measure.
pub(super) fn finish_all_spots(h: &mut Harness<'_, FlatfieldApp>) {
    let total = h.state().spot_count();
    for spot in 1..=total {
        if spot > 1 {
            click(h, "Next spot", true);
        }
        click(h, &format!("Measure spot {spot}"), true);
        step_until(h, |s| !s.is_measuring());
        h.step();
    }
    while let Some(label) = h.state().close_mic_next() {
        click(
            h,
            &format!("Measure {} speaker up close", label.to_lowercase()),
            true,
        );
        step_until(h, |s| !s.is_measuring());
        h.step();
    }
}

/// Measured spots, reviewed, on the Export screen with every app's numbers ready.
fn app_on_export() -> Harness<'static, FlatfieldApp> {
    let mut h = app(Laptop::new(0, None));
    go_to_measure(&mut h, true);
    finish_all_spots(&mut h);
    click(&mut h, "Next: Review", true);
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    h.step();
    click(&mut h, "Next: Export", true);
    assert_eq!(h.state().screen(), Screen::Export);
    assert!(
        h.query_by_label(WORKING).is_some(),
        "no working state while fitting each app's limits"
    );
    wait_export_ready(&mut h);
    assert!(h.query_by_label(WORKING).is_none());
    h
}

const WORKING: &str = "Working out your correction…";

/// A fresh temp folder for one test, with the Export screen pointed at `<it>/<name>`.
pub(super) fn save_into(
    h: &mut Harness<'_, FlatfieldApp>,
    tag: &str,
    name: &str,
) -> std::path::PathBuf {
    let tmp = std::env::temp_dir().join(format!("flatfield-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    h.state_mut().export_state_mut().set_parent_folder(&tmp);
    h.state_mut().export_state_mut().set_name(name);
    h.step();
    tmp
}

/// Every file under `dir`, relative, sorted.
fn files_under(dir: &std::path::Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p.strip_prefix(dir).unwrap().display().to_string());
            }
        }
    }
    out.sort();
    out
}

fn app(backend: Arc<Laptop>) -> Harness<'static, FlatfieldApp> {
    app_sized(backend, Vec2::new(1280.0, 800.0))
}

/// The same app in a window of a chosen size. Ordinary tests use the laptop
/// 1280×800; the pointer-drag test needs a window tall enough to show Review's
/// whole Advanced section, because a pointer drag only reaches a visible widget.
pub(super) fn app_sized(backend: Arc<Laptop>, size: Vec2) -> Harness<'static, FlatfieldApp> {
    let mut h = Harness::builder().with_size(size).build_eframe(move |cc| {
        let mut a = FlatfieldApp::new(cc, backend, true);
        a.set_countdown_s(0.2);
        a
    });
    step_until(&mut h, |s| !s.devices_loading());
    h.step();
    h
}

#[test]
fn check_1_review_shows_2_graphs_3_curves_and_max_boost_3_caps_correction() {
    let mut h = app(Laptop::new(0, None));
    go_to_measure(&mut h, true);
    finish_all_spots(&mut h);
    let total = h.state().spot_count();
    assert_eq!(h.state().measured_spots(), total);

    click(&mut h, "Next: Review", true);
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    h.step();

    // 2 graphs ("Left speaker", "Right speaker"), each with 3 curve kinds ("Measured", "Target", "With correction").
    assert!(h.query_by_label("Left speaker").is_some());
    assert!(h.query_by_label("Right speaker").is_some());
    let solved = h.state().solved_review().expect("solved");
    assert_eq!(solved.speaker_plots.len(), 2);
    for sp in &solved.speaker_plots {
        assert!(!sp.overall_measured.is_empty());
        assert!(!sp.target_curve.is_empty());
        assert!(!sp.predicted_curve.is_empty());
        assert_eq!(sp.spot_curves.len(), total);
    }
    // Each speaker's chart is the shared chart (chart.rs), its layers painted in the
    // spec's order: context first, the answer (After) last.
    for name in ["Left", "Right"] {
        let painted = flatfield_app::chart::painted(&h.ctx, &format!("review:{name}"));
        let lines: Vec<&str> = painted
            .iter()
            .copied()
            .filter(|l| ["Grid", "Before", "Target", "After", "Lane", "Labels"].contains(l))
            .collect();
        assert_eq!(
            lines,
            ["Grid", "Lane", "Before", "Target", "After", "Labels"],
            "{name}: {painted:?}"
        );
    }

    // Setting the "Maximum boost" slider to 3 re-solves, and the resulting
    // correction's largest boost stays at the 3 dB cap. The slider lives in the
    // one "Advanced settings" section, so open that first.
    click_scrolled(&mut h, "Advanced settings ▶", true);
    assert!(h.query_by_label("Maximum boost").is_some());
    h.get_all_by_label("Maximum boost")
        .find(|n| n.accesskit_node().role() == egui::Role::Slider)
        .expect("Maximum boost slider")
        .set_value_accesskit(3.0);
    h.step();
    h.step();
    assert!(
        (h.state().decisions().max_boost_db - 3.0).abs() < 1e-9,
        "slider must drive the knob state, got {}",
        h.state().decisions().max_boost_db
    );
    step_until(&mut h, |s| {
        !s.is_solving()
            && s.solved_review()
                .is_some_and(|r| (r.decisions.max_boost_db - 3.0).abs() < 1e-9)
    });
    h.step();
    let solved3 = h.state().solved_review().expect("solved with max_boost 3");
    let max_boost =
        flatfield_app::review::max_filter_boost_db(&solved3.primary.correction, 48_000.0);
    // 0.05 dB slack: `optimize.rs` enforces limits within `LIMIT_SLACK_DB` (0.04 dB)
    // plus profile quantization.
    assert!(
        max_boost <= 3.0 + 0.05,
        "max boost was {max_boost:.3} dB, cap is 3 dB"
    );
    assert!(
        max_boost > 1.0,
        "correction should actually boost somewhere"
    );
}

/// Each Review knob drives a re-solve, and dragging one re-solves once, after the
/// knob is released, not on every move.
#[test]
fn review_knobs_drive_one_resolve_per_settled_drag() {
    // Tall window: the drag below is a real pointer drag, which only reaches a
    // widget that is actually on screen, and the knobs sit in the Advanced
    // section at the bottom of Review.
    let mut h = app_sized(Laptop::new(0, None), Vec2::new(1280.0, 1600.0));
    go_to_measure(&mut h, true);
    finish_all_spots(&mut h);
    click(&mut h, "Next: Review", true);
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    h.step();
    // The four plain-language knobs live in the one "Advanced settings" section.
    click_scrolled(&mut h, "Advanced settings ▶", true);
    let g0 = h.state().solved_review().unwrap().generation;
    let target_before = h.state().solved_review().unwrap().speaker_plots[0]
        .target_curve
        .clone();

    // Bass, Treble tilt and Correct up to each change the knob state and reach the solve.
    for (label, value) in [
        ("Bass", 2.0),
        ("Treble tilt", -1.0),
        ("Correct up to", 8000.0),
    ] {
        h.get_all_by_label(label)
            .find(|n| n.accesskit_node().role() == egui::Role::Slider)
            .unwrap_or_else(|| panic!("{label} slider"))
            .set_value_accesskit(value);
        h.step();
        h.step();
    }
    let d = h.state().decisions().clone();
    assert!((d.bass_db - 2.0).abs() < 1e-9, "bass {}", d.bass_db);
    assert!((d.treble_tilt_db_per_oct + 1.0).abs() < 1e-9);
    assert!(
        (d.correct_up_to_hz - 8000.0).abs() < 1.0,
        "{}",
        d.correct_up_to_hz
    );
    step_until(&mut h, |s| {
        !s.is_solving()
            && s.solved_review()
                .is_some_and(|r| r.decisions == *s.decisions())
    });
    let solved_now = h.state().solved_review().unwrap();
    assert!(solved_now.generation > g0);
    let moved = solved_now.speaker_plots[0]
        .target_curve
        .iter()
        .zip(&target_before)
        .map(|(a, b)| (a.y - b.y).abs())
        .fold(0.0, f64::max);
    assert!(
        moved > 0.5,
        "bass and tilt must move the target, moved {moved} dB"
    );

    // A drag: moving the knob only marks "Working out your correction…"; the solve starts on release.
    h.state_mut().review_state_mut().set_debounce_ms(600_000);
    let g1 = h.state().solved_review().unwrap().generation;
    // The chart cards can push the knob below the fold: bring it on screen first, as a
    // pointer only reaches what is shown.
    let slider = |h: &Harness<'_, FlatfieldApp>| {
        h.get_all_by_label("Maximum boost")
            .find(|n| n.accesskit_node().role() == egui::Role::Slider)
            .expect("Maximum boost slider")
            .rect()
    };
    h.get_all_by_label("Maximum boost")
        .find(|n| n.accesskit_node().role() == egui::Role::Slider)
        .expect("Maximum boost slider")
        .scroll_to_me();
    h.run_steps(30);
    let rect = slider(&h);
    assert!(
        rect.bottom() <= 1600.0 - BOTTOM_BAR_HEIGHT,
        "the slider is on screen: {rect:?}"
    );
    let y = rect.center().y;
    let at = |t: f32| egui::pos2(rect.left() + rect.width() * t, y);
    h.hover_at(at(0.5));
    h.step();
    h.drag_at(at(0.5));
    h.step();
    for t in [0.4, 0.3, 0.2] {
        h.hover_at(at(t));
        h.step();
        h.step();
    }
    let dragged_to = h.state().decisions().max_boost_db;
    assert!(
        dragged_to < 6.0,
        "drag should lower the boost, got {dragged_to}"
    );
    assert!(
        h.state().is_solving(),
        "an unsettled knob shows as updating"
    );
    assert!(h.query_by_label("Working out your correction…").is_some());
    assert_eq!(
        h.state().solved_review().unwrap().generation,
        g1,
        "no solve may start while the knob is still moving"
    );
    h.drop_at(at(0.2));
    h.step();
    step_until(&mut h, |s| {
        !s.is_solving() && s.solved_review().is_some_and(|r| r.generation > g1)
    });
    let solved = h.state().solved_review().unwrap();
    assert_eq!(solved.generation, g1 + 1, "one solve for the whole drag");
    assert!((solved.decisions.max_boost_db - dragged_to).abs() < 1e-9);
}

/// The Review knob state survives a JSON round-trip (it is what session
/// saving stores), and the defaults are the laptop ones.
#[test]
fn decisions_round_trip_through_json_with_laptop_defaults() {
    let d = flatfield_app::Decisions::default();
    assert_eq!(d.target, flatfield_app::TargetPreset::Nearfield);
    assert_eq!(d.max_boost_db, flatfield_dsp::push::CEILING_DB);
    assert_eq!(d.channel_mode, flatfield_app::ChannelModeChoice::Linked);

    let mut changed = d.clone();
    changed.bass_db = 2.5;
    changed.treble_tilt_db_per_oct = -1.0;
    changed.max_boost_db = 3.0;
    changed.correct_up_to_hz = 8_000.0;
    changed.channel_mode = flatfield_app::ChannelModeChoice::PerSpeaker;
    let json = serde_json::to_string(&changed).expect("serialize decisions");
    let back: flatfield_app::Decisions =
        serde_json::from_str(&json).expect("deserialize decisions");
    assert_eq!(back, changed);

    // Every knob reaches the optimizer's target and rules.
    let t = changed.to_target();
    assert_eq!(t.bass_db, 2.5);
    assert_eq!(t.tilt_db_per_octave, -1.0);
    let r = changed.to_rules();
    assert_eq!(r.boost_cap_db, 3.0);
    assert_eq!(r.upper_limit_hz, Some(8_000.0));
}

#[test]
fn connect_page_reads_in_plain_words() {
    let mut h = app(Laptop::new(0, None));
    click(&mut h, "New measurement", true);
    click(&mut h, "Next: Connect", true);
    assert!(
        h.query_by_label_contains("CARD=").is_none(),
        "raw ALSA id shown"
    );
    assert!(
        h.query_by_label_contains("hw:").is_none(),
        "raw ALSA id shown"
    );
    assert!(h.query_by_value("Built-in speakers").is_some());
    assert!(h.query_by_value("UMIK-2 measurement microphone").is_some());
    assert!(
        h.query_by_label("Found your UMIK-2 — load its calibration file below.")
            .is_some()
    );
}

#[test]
fn whole_path_every_rail_item_and_primary_button() {
    // Spot 2's round 2 Left sweep is spoiled (armed once spot 1 is done, so it does not
    // depend on how many rounds spot 1 took).
    let backend = Laptop::new(0, None);
    let mut h = app(Arc::clone(&backend));
    let st = |h: &Harness<'_, FlatfieldApp>| h.state().screen();

    // Home: the app opens here, with no Back; "New measurement" starts.
    assert_eq!(st(&h), Screen::Home);
    assert!(h.query_by_label("Back").is_none(), "no Back on Home");
    click(&mut h, "New measurement", true);

    // What you're tuning offers Laptop and Stereo.
    assert_eq!(st(&h), Screen::Scenario);
    assert!(h.query_by_label("What are you tuning?").is_some());
    assert!(h.query_by_label("Car").is_none(), "no Car card");
    assert!(
        h.query_by_label("Desktop speakers").is_none(),
        "no separate Desktop card"
    );
    click(&mut h, "Stereo", false);
    assert_eq!(h.state().scenario(), Scenario::Stereo);
    assert!(h.query_by_label_contains("isn't built yet").is_none());
    assert!(h.query_by_label("Home theater").is_none());
    click(&mut h, "Laptop", false);
    assert_eq!(h.state().scenario(), Scenario::Laptop);
    assert!(h.query_by_label_contains("isn't built yet").is_none());

    // The rail lists only steps that can be entered: no Verify.
    assert!(h.query_by_label("Verify").is_none(), "no Verify step");
    assert!(h.query_by_label("Not built yet").is_none());

    // Next: Connect.
    click(&mut h, "Next: Connect", true);
    assert_eq!(st(&h), Screen::Connect);
    step_until(&mut h, |s| !s.devices_loading());
    h.step();
    assert!(h.query_by_value("UMIK-2 measurement microphone").is_some());
    h.state_mut().load_cal_bytes("8199999.txt", CAL.as_bytes());
    h.step();
    assert!(
        h.query_by_label("Using calibration file 8199999.txt")
            .is_some()
    );
    assert!(
        h.query_by_label("Found your UMIK-2 — calibration loaded. Next: Level.")
            .is_some()
    );

    // Next: Level. Start test sound -> a reading with the noise number and limit.
    click(&mut h, "Next: Level", true);
    assert_eq!(st(&h), Screen::Level);
    click(&mut h, "Start test sound", true);
    step_until(&mut h, |s| {
        s.level_view()
            .and_then(|v| v.assessment.as_ref())
            .is_some_and(|a| a.instruction.is_settled())
    });
    h.step();
    assert!(h.query_by_label_contains("— fine (limit 46 dB)").is_some());
    // One plain sentence on how much louder Measure may play.
    let says = h.state().safe_level_sentence();
    assert!(
        says.starts_with("During measuring, some sweeps play up to "),
        "{says}"
    );
    assert!(h.query_by_label(&says).is_some(), "shown: {says}");
    click(&mut h, "Next: Measure", true);
    step_until(&mut h, |s| {
        s.screen() == Screen::Measure && !s.is_level_running()
    });
    assert!(h.state().level_setting().is_some(), "setting noted");

    // Measure spot 1.
    h.step();
    assert!(
        h.query_by_label("Put the mic at your left ear, then press Measure spot 1")
            .is_some()
    );
    assert!(h.query_by_label("Measure this spot again").is_none());
    click(&mut h, "Measure spot 1", true);
    assert!(h.state().is_measuring());
    assert!(h.query_by_label("Stop sound").is_some());
    step_until(&mut h, |s| !s.is_measuring());
    h.step();
    assert_eq!(h.state().error_message(), None);
    let m = h.state().spot_measurement(0).expect("spot 1 kept");
    assert_eq!(m.curves.len(), 3, "left, right, together");
    assert!(m.curves.iter().all(|c| c.curve.calibrated));
    assert!(
        h.query_by_label(
            "Spot 1 done. Next: move the mic to your right ear (spot 2), then press Next spot"
        )
        .is_some()
    );
    assert!(h.query_by_label("Measure this spot again").is_some());

    // Next spot, then measure spot 2: its second Left sweep is spoiled (each round plays
    // Left, Right, Both: round 2 Left is the 4th stream from here).
    backend.bark_in(4);
    click(&mut h, "Next spot", true);
    assert_eq!(h.state().current_spot(), 1);
    assert!(h.query_by_label("Spot 2 of 3 · your right ear").is_some());
    click(&mut h, "Measure spot 2", true);
    let mut saw_round_status = false;
    for _ in 0..FRAME_CAP {
        h.step();
        if h.query_by_label_contains("Pass 2 · Left speaker").is_some()
            || h.query_by_label_contains("working out the correction")
                .is_some()
        {
            saw_round_status = true;
        }
        if !h.state().is_measuring() {
            break;
        }
        std::thread::yield_now();
    }
    h.step();
    assert!(saw_round_status, "live status names the real work");
    let m = h.state().spot_measurement(1).expect("spot 2 kept");
    let left = &m.targets[0];
    assert_eq!(
        left.dots[1],
        Dot::Retaken,
        "round 2 spoiled: {:?}",
        left.dots
    );
    assert!(
        left.dots.len() >= 3,
        "another round replaced it: {:?}",
        left.dots
    );
    let view = h.state().loop_view_of(1).expect("spot 2 loop");
    assert!(
        view.notes
            .iter()
            .any(|n| n.contains("a noise spoiled the sweep")),
        "{:?}",
        view.notes
    );
    assert_eq!(h.state().measured_spots(), 2);

    // Measure this spot again, then Stop: the earlier result stays.
    click(&mut h, "Measure this spot again", true);
    assert!(h.state().is_measuring());
    click(&mut h, "Stop sound", true);
    step_until(&mut h, |s| !s.is_measuring());
    assert!(h.state().spot_measurement(1).is_some());

    // Clicking a spot in the drawing picks it.
    click(&mut h, "Spot 1", true);
    assert_eq!(h.state().current_spot(), 0);

    // Finish spot 3 (and any close-mic sweeps) so Measure completes and unlocks Review.
    click(&mut h, "Next spot", true);
    assert_eq!(h.state().current_spot(), 2);
    click(&mut h, "Measure spot 3", true);
    step_until(&mut h, |s| !s.is_measuring());
    h.step();
    while let Some(label) = h.state().close_mic_next() {
        click(
            &mut h,
            &format!("Measure {} speaker up close", label.to_lowercase()),
            true,
        );
        step_until(&mut h, |s| !s.is_measuring());
        h.step();
    }
    assert_eq!(h.state().measured_spots(), 3);

    // Review: solve finishes, shows summary sentence, 2 speaker graphs, Advanced fold-out, Next: Export.
    click(&mut h, "Next: Review", true);
    assert_eq!(st(&h), Screen::Review);
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    h.step();
    // The verdict is Review's one session number, at the top of the page.
    let solved = h.state().solved_review().unwrap().clone();
    let (_, after) = solved.session_miss();
    assert!(
        solved
            .summary_sentence
            .starts_with(&format!("On average {after:.1} dB from "))
    );
    assert!(h.query_by_label(&solved.summary_sentence).is_some());

    // Every Review button: the one Advanced disclosure, then the channel mode
    // choices (in plain words) and everything else it holds.
    click_scrolled(&mut h, "Advanced settings ▶", true);
    assert!(h.query_by_label("Advanced settings ▼").is_some());
    assert!(h.query_by_label("No added delay").is_some());
    click_scrolled(&mut h, "Each speaker separately", false);
    assert_eq!(
        h.state().decisions().channel_mode,
        flatfield_app::ChannelModeChoice::PerSpeaker
    );
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    click_scrolled(&mut h, "One correction for both speakers", false);
    assert_eq!(
        h.state().decisions().channel_mode,
        flatfield_app::ChannelModeChoice::SameForBoth
    );
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    click_scrolled(&mut h, "Bass separate, treble shared (default)", false);
    assert_eq!(
        h.state().decisions().channel_mode,
        flatfield_app::ChannelModeChoice::Linked
    );
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    click_scrolled(&mut h, "Advanced settings ▼", true);
    assert!(h.query_by_label("Advanced settings ▶").is_some());

    // Primary button on Review is "Next: Export": there is no Refine step.
    assert!(h.query_by_label("Refine").is_none(), "no Refine step");
    click(&mut h, "Next: Export", true);
    assert_eq!(st(&h), Screen::Export);
    assert!(h.query_by_label_contains("Verify").is_none());
    wait_export_ready(&mut h);
    // One primary action; saving writes every format, then asks before overwriting.
    let tmp = std::env::temp_dir().join(format!("flatfield-every-btn-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    h.state_mut().export_state_mut().set_parent_folder(&tmp);
    h.state_mut().export_state_mut().set_name("Every button");
    h.step();
    click(&mut h, "Save all formats", true);
    wait_saved(&mut h);
    assert!(h.state().export_state().has_saved());
    assert!(h.query_by_label_contains("Saved to ").is_some());
    assert!(h.query_by_label("Open folder").is_some());
    click_scrolled(&mut h, "Open folder", true);
    // Saving again into the same folder asks first; Cancel keeps things as they are.
    click(&mut h, "Save all formats", true);
    assert!(h.state().export_state().is_asking_to_overwrite());
    assert!(
        h.query_by_label_contains("already has files in it")
            .is_some()
    );
    click_scrolled(&mut h, "Cancel", true);
    assert!(!h.state().export_state().is_asking_to_overwrite());
    click(&mut h, "Save all formats", true);
    click_scrolled(&mut h, "Save over them", true);
    assert!(!h.state().export_state().is_asking_to_overwrite());
    wait_saved(&mut h);
    assert!(h.state().export_state().has_saved());
    // "Change folder…" opens the folder field.
    click_scrolled(&mut h, "Change folder…", false);
    assert!(h.query_by_label("Save inside this folder").is_some());
    let _ = std::fs::remove_dir_all(&tmp);

    // Back from every step.
    for (from, to) in [
        (Screen::Export, Screen::Review),
        (Screen::Review, Screen::Measure),
        (Screen::Measure, Screen::Level),
        (Screen::Level, Screen::Connect),
        (Screen::Connect, Screen::Scenario),
        (Screen::Scenario, Screen::Home),
    ] {
        assert_eq!(st(&h), from);
        click(&mut h, "Back", true);
        assert_eq!(st(&h), to, "Back from {from:?}");
    }

    // Every rail item, in any order, and finished steps reopen.
    for (label, screen) in [
        ("Export", Screen::Export),
        ("Review", Screen::Review),
        ("Level", Screen::Level),
        ("What you're tuning", Screen::Scenario),
        ("Measure", Screen::Measure),
        ("Connect", Screen::Connect),
        ("Home", Screen::Home),
    ] {
        click(&mut h, label, false);
        assert_eq!(st(&h), screen, "rail {label}");
    }
    // Measurements survive moving around.
    assert_eq!(h.state().measured_spots(), 3);
}

#[test]
fn export_saves_every_format_with_one_readme_and_easyeffects_refusal_keeps_others() {
    let mut h = app_on_export();

    // The default name is "<date> Laptop" and the folder sits under ~/Documents/Flatfield.
    let default_name = h.state().export_state().name().to_string();
    assert!(default_name.ends_with(" Laptop"), "{default_name}");
    assert!(
        h.state()
            .export_state()
            .folder()
            .ends_with(format!("Documents/Flatfield/{default_name}"))
    );

    let tmp = save_into(&mut h, "export-test", "All formats");
    // Writing and checking run in the background while the screen says "Saving…".
    h.state_mut().export_state_mut().set_save_delay_ms(200);
    click(&mut h, "Save all formats", true);
    assert!(
        h.state().export_state().is_saving(),
        "saved on the UI thread"
    );
    h.step();
    assert!(h.query_by_label("Saving…").is_some());
    assert!(!h.state().export_state().has_saved());
    wait_saved(&mut h);
    assert!(h.query_by_label("Saving…").is_none());
    // The same save without the test delay, timed from the click to the result.
    h.state_mut().export_state_mut().set_save_delay_ms(0);
    let clicked = std::time::Instant::now();
    click(&mut h, "Save all formats", true);
    click_scrolled(&mut h, "Save over them", true);
    let mut worst_frame_ms = 0.0f64;
    while h.state().export_state().is_saving() {
        let t = std::time::Instant::now();
        h.step();
        worst_frame_ms = worst_frame_ms.max(t.elapsed().as_secs_f64() * 1e3);
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    println!(
        "SAVE_TIMING write+check={:.1} ms click-to-result={:.1} ms worst frame while saving={worst_frame_ms:.1} ms (wall) load={}",
        h.state()
            .export_state()
            .last_save_duration()
            .unwrap()
            .as_secs_f64()
            * 1e3,
        clicked.elapsed().as_secs_f64() * 1e3,
        std::fs::read_to_string("/proc/loadavg")
            .unwrap_or_default()
            .trim(),
    );
    // The README card shows a few frames after saving ends.
    wait_saved(&mut h);

    let root = tmp.join("All formats");
    let profiles = h.state().export_state().profiles().len();
    let results = h.state().export_state().results().to_vec();
    assert_eq!(results.len(), profiles);
    assert!(profiles >= 6);
    let readme = std::fs::read_to_string(root.join("README.md")).expect("README.md written");
    assert_eq!(readme, h.state().export_state().readme());
    // What was measured and the summary result.
    assert!(readme.contains("3 listening spots"), "{readme}");
    assert!(readme.contains("(Left and Right)"));
    let summary = h.state().solved_review().unwrap().summary_sentence.clone();
    assert!(readme.contains(&summary), "summary result in README");
    let mut listed = vec![
        ".flatfield-files".to_string(),
        "README.md".to_string(),
        "index.html".to_string(),
    ];
    for res in &results {
        let ok = res
            .outcome
            .as_ref()
            .unwrap_or_else(|e| panic!("{} failed: {e}", res.profile_id));
        assert!(
            root.join(&res.plain_name).is_dir(),
            "no folder for {}",
            res.plain_name
        );
        let ver = ok
            .verification
            .as_ref()
            .unwrap_or_else(|e| panic!("verify {}: {e}", res.profile_id));
        assert!(ver.passed, "{} verify failed: {ver:?}", res.profile_id);
        // This app's own section: what it is for, how close it gets, its files, the
        // full steps and the check.
        let start = readme
            .find(&format!("\n## {}\n", res.plain_name))
            .unwrap_or_else(|| panic!("no section for {}", res.plain_name));
        let section = &readme[start + 1..];
        let section = &section[..section.find("\n## ").unwrap_or(section.len())];
        let how_close = if res.plain_name == "SoundSource (Mac)" {
            "One EQ for both speakers: a compromise"
        } else {
            "from the best possible correction on average"
        };
        for needed in [
            "What it is: ",
            how_close,
            "Files:",
            "Installing your Flatfield correction:",
            "Step-by-step instructions",
            "Check: Checked: saved file matches",
        ] {
            assert!(
                section.contains(needed),
                "{}: README section lacks {needed:?}",
                res.plain_name
            );
        }
        for path in &ok.written_files {
            assert!(path.exists(), "missing {}", path.display());
            let rel = path.strip_prefix(&root).unwrap().display().to_string();
            assert!(section.contains(&rel), "{rel} not named in README");
            listed.push(rel);
        }
        listed.push(format!("{}/index.html", res.plain_name));
    }
    // The README is the one place to read: no other instruction files.
    listed.sort();
    assert_eq!(files_under(&root), listed);
    assert!(!listed.iter().any(|f| f.ends_with("instructions.md")));
    // The README is shown on screen (steps for every app), and the folder is announced.
    assert_eq!(
        h.query_all_by_label_contains("Installing your Flatfield correction:")
            .count(),
        profiles
    );
    assert!(h.query_by_label_contains("####").is_none(), "raw Markdown");
    assert!(h.query_by_label_contains("Saved to ").is_some());
    assert!(h.query_by_label("Open folder").is_some());

    // Left and Right levels further apart than EasyEffects holds (12 dB): it refuses,
    // everything else saves.
    h.state_mut()
        .export_state_mut()
        .set_level_difference_db(-40.0);
    h.state_mut().export_state_mut().set_name("With refusal");
    h.step();
    click(&mut h, "Save all formats", true);
    wait_saved(&mut h);
    let root2 = tmp.join("With refusal");
    let results2 = h.state().export_state().results().to_vec();
    assert_eq!(results2.len(), profiles);
    for res in &results2 {
        if res.profile_id == "easyeffects" {
            let err = res.outcome.as_ref().expect_err("EasyEffects must refuse");
            assert!(
                err.contains("EasyEffects can't hold a left/right level difference"),
                "{err}"
            );
            assert!(
                !root2.join(&res.plain_name).exists(),
                "refused app must not leave files"
            );
        } else {
            let ok = res
                .outcome
                .as_ref()
                .unwrap_or_else(|e| panic!("{} should still save: {e}", res.profile_id));
            assert!(root2.join(&res.plain_name).is_dir());
            assert!(ok.verification.as_ref().unwrap().passed);
        }
    }
    let readme2 = std::fs::read_to_string(root2.join("README.md")).unwrap();
    assert!(readme2.contains("## EasyEffects\n"));
    assert!(
        readme2.contains(
            "Not saved: EasyEffects can't hold a left/right level difference of 40.00 dB — pick the PipeWire export instead\n"
        ),
        "README must carry the refusal: {readme2}"
    );
    assert!(
        h.query_by_label_contains("EasyEffects can't hold a left/right level difference")
            .is_some(),
        "the refusal is shown on screen"
    );
    assert!(
        h.query_by_label_contains("1 app could not be saved")
            .is_some()
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Saving into a folder that already has something in it asks first, and nothing is
/// written or removed until the person says yes.
#[test]
fn export_asks_before_saving_over_a_folder() {
    let mut h = app_on_export();
    let tmp = save_into(&mut h, "overwrite-test", "Mine");
    // A very long folder path must not push anything off the page.
    let tmp = tmp.join("a-very-long-folder-name-".repeat(8));
    h.state_mut().export_state_mut().set_parent_folder(&tmp);
    h.step();
    let root = tmp.join("Mine");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("README.md"), "my own notes").unwrap();

    click(&mut h, "Save all formats", true);
    assert!(
        h.state().export_state().is_asking_to_overwrite(),
        "no question before saving over a folder"
    );
    h.step();
    assert!(
        h.query_by_label_contains("already has files in it")
            .is_some()
    );
    click_scrolled(&mut h, "Cancel", true);
    wait_saved(&mut h);
    assert!(!h.state().export_state().has_saved());
    assert_eq!(files_under(&root), ["README.md"]);
    assert_eq!(
        std::fs::read_to_string(root.join("README.md")).unwrap(),
        "my own notes"
    );

    click(&mut h, "Save all formats", true);
    h.step();
    click_scrolled(&mut h, "Save over them", true);
    wait_saved(&mut h);
    assert!(h.state().export_state().has_saved());
    assert!(
        std::fs::read_to_string(root.join("README.md"))
            .unwrap()
            .starts_with("# Flatfield correction: Mine")
    );
    for label in ["Save all formats", "Change folder…", "Open folder"] {
        let right = h.get_by_label(label).rect().right();
        assert!(
            right <= 1280.0,
            "{label} is off the page: right edge {right}"
        );
    }
    let _ = std::fs::remove_dir_all(tmp.parent().unwrap());
}

/// Saving over an earlier save removes what Flatfield wrote then, so an app that now
/// refuses leaves nothing stale behind; the person's own files all stay.
#[test]
fn export_saving_over_removes_only_the_files_flatfield_wrote() {
    let mut h = app_on_export();
    let tmp = save_into(&mut h, "stale-test", "Again");
    let root = tmp.join("Again");
    click(&mut h, "Save all formats", true);
    wait_saved(&mut h);
    let before = files_under(&root);
    let of = |files: &[String], app: &str| -> Vec<String> {
        files
            .iter()
            .filter(|f| f.starts_with(&format!("{app}/")))
            .cloned()
            .collect()
    };
    let easy = of(&before, "EasyEffects");
    assert!(!easy.is_empty());
    // The person's own things: a file at the top, a folder of theirs, and a file
    // inside one of the app folders.
    std::fs::write(root.join("notes.txt"), "mine").unwrap();
    std::fs::create_dir_all(root.join("Photos")).unwrap();
    std::fs::write(root.join("Photos/desk.jpg"), "mine").unwrap();
    std::fs::write(root.join("PipeWire/my-tweaks.conf"), "mine").unwrap();
    // A tampered list can never reach outside the folder.
    let outside = tmp.join("outside.txt");
    std::fs::write(&outside, "mine").unwrap();
    let list = std::fs::read_to_string(root.join(".flatfield-files")).unwrap();
    std::fs::write(
        root.join(".flatfield-files"),
        format!("{list}../outside.txt\n{}\nPhotos\n", outside.display()),
    )
    .unwrap();

    h.state_mut()
        .export_state_mut()
        .set_level_difference_db(-40.0);
    click(&mut h, "Save all formats", true);
    h.step();
    click_scrolled(&mut h, "Save over them", true);
    wait_saved(&mut h);
    assert!(h.state().export_state().has_saved());

    assert!(
        !root.join("EasyEffects").exists(),
        "stale files of a refused app: {:?}",
        files_under(&root)
    );
    for mine in ["notes.txt", "Photos/desk.jpg", "PipeWire/my-tweaks.conf"] {
        assert_eq!(std::fs::read_to_string(root.join(mine)).unwrap(), "mine");
    }
    assert!(outside.exists(), "nothing outside the folder is touched");

    // When the person has a file inside the app folder that gets refused, the folder
    // stays with just their file.
    h.state_mut()
        .export_state_mut()
        .set_level_difference_db(0.0);
    click(&mut h, "Save all formats", true);
    h.step();
    click_scrolled(&mut h, "Save over them", true);
    wait_saved(&mut h);
    assert_eq!(of(&files_under(&root), "EasyEffects"), easy);
    std::fs::write(root.join("EasyEffects/mine.json"), "mine").unwrap();
    h.state_mut()
        .export_state_mut()
        .set_level_difference_db(-40.0);
    click(&mut h, "Save all formats", true);
    h.step();
    click_scrolled(&mut h, "Save over them", true);
    wait_saved(&mut h);
    assert_eq!(
        of(&files_under(&root), "EasyEffects"),
        ["EasyEffects/mine.json"]
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

/// A busy or missing mic says what happened and what to do, and "Try
/// again" runs the step again.
#[test]
fn device_error_says_what_to_do_and_try_again_works() {
    let mut h = app(Laptop::new(1, None));
    click(&mut h, "New measurement", true);
    click(&mut h, "Next: Connect", true);
    h.state_mut().load_cal_bytes("8199999.txt", CAL.as_bytes());
    h.step();
    click(&mut h, "Next: Level", true);
    click(&mut h, "Start test sound", true);
    step_until(&mut h, |s| {
        !s.is_level_running() && s.error_message().is_some()
    });
    h.step();
    let msg = h.state().error_message().unwrap().to_string();
    assert!(
        msg.contains("UMIK-2 measurement microphone isn't answering"),
        "{msg}"
    );
    assert!(msg.contains("press Try again"), "{msg}");
    assert!(!msg.contains("CARD="), "{msg}");
    click(&mut h, "Try again", true);
    step_until(&mut h, |s| {
        s.level_view()
            .and_then(|v| v.assessment.as_ref())
            .is_some_and(|a| a.instruction.is_settled())
    });
    assert_eq!(h.state().error_message(), None);
}

/// Two offscreen wgpu screenshots (never an on-screen window): Review mid-solve and
/// Export after saving, with 3 laptop spots. Writes to `$FLATFIELD_SHOTS` (default the system temp dir).
/// Run with `-- --ignored`.
#[test]
#[ignore = "writes screenshots; run by hand"]
fn render_review_and_export_screenshots() {
    let out = std::path::PathBuf::from(
        std::env::var("FLATFIELD_SHOTS")
            .unwrap_or_else(|_| std::env::temp_dir().display().to_string()),
    );
    std::fs::create_dir_all(&out).unwrap();
    let backend = Laptop::new(0, None);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_render_cursor(false)
        .wgpu()
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, backend, true);
            a.set_countdown_s(0.0);
            a
        });
    for _ in 0..200 {
        h.step();
        if !h.state().devices_loading() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    h.state_mut().set_theme_mode(flatfield_app::ThemeMode::Dark);
    go_to_measure(&mut h, true);
    finish_all_spots(&mut h);
    click(&mut h, "Next: Review", true);
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    h.run_steps(3);
    // Review mid-solve: a knob changed, the old curves stay under the working state.
    h.state_mut().review_state_mut().set_solve_delay_ms(3_000);
    let mut dec = h.state().decisions().clone();
    dec.max_boost_db = 4.0;
    h.state_mut().set_decisions(dec);
    h.run_steps(3);
    assert!(h.state().is_solving());
    h.render()
        .expect("render review")
        .save(out.join("review-working.png"))
        .unwrap();
    h.state_mut().review_state_mut().set_solve_delay_ms(0);
    step_until(&mut h, |s| !s.is_solving());
    h.step();
    click(&mut h, "Export", false);
    wait_export_ready(&mut h);
    h.state_mut()
        .export_state_mut()
        .set_parent_folder(std::env::temp_dir().join("flatfield-shot/Documents/Flatfield"));
    h.state_mut().export_state_mut().set_name("Desk speakers");
    h.step();
    click(&mut h, "Save all formats", true);
    wait_saved(&mut h);
    h.run_steps(3);
    h.render()
        .expect("render export")
        .save(out.join("export-saved.png"))
        .unwrap();
    let _ = std::fs::remove_dir_all(std::env::temp_dir().join("flatfield-shot"));
}

/// N12: the Measure screen's charts (Review's own chart per speaker) fit the window's
/// width at every size: side by side when wide, stacked when narrow (the page scrolls),
/// each card a readable height.
#[test]
fn measure_charts_fit_the_window_at_every_width() {
    for (w, hgt) in [
        (1920.0, 1080.0),
        (1280.0, 720.0),
        (1099.0, 720.0),
        (900.0, 800.0),
        (700.0, 1000.0),
        (420.0, 860.0),
    ] {
        let mut h = app_sized(Laptop::new(0, None), Vec2::new(w, hgt));
        go_to_measure(&mut h, false);
        h.step();
        let r = h.state().measure_charts_rect().expect("charts drawn");
        eprintln!("{w}x{hgt}: charts {r:?}");
        let wide = w >= 1100.0;
        let card_h = if wide {
            r.height()
        } else {
            (r.height() - 8.0) / 2.0
        };
        assert!(
            card_h >= 300.0,
            "{w}x{hgt}: a chart card {card_h:.0} px tall"
        );
        assert!(
            r.right() <= w + 0.5,
            "{w}x{hgt}: charts wider than the window"
        );
    }
}

/// A measured spot on the Measure screen (charts and all three bottom bar buttons
/// showing) fits the window's width at every size, both with "Next spot" and with
/// "Next: Review": the page is never wider than the window, the charts neither move
/// nor change height as they fill, and no bottom bar button is cut off or covers
/// another.
#[test]
fn measured_spot_page_is_never_wider_than_the_window() {
    const SIZES: [(f32, f32); 5] = [
        (420.0, 860.0),
        (600.0, 900.0),
        (1099.0, 720.0),
        (1280.0, 720.0),
        (1920.0, 1080.0),
    ];
    fn resize(h: &mut Harness<'_, FlatfieldApp>, w: f32, hgt: f32) {
        h.set_size(Vec2::new(w, hgt));
        h.step();
        h.step();
        h.step();
    }
    let mut h = app_sized(Laptop::new(0, None), Vec2::new(1280.0, 720.0));
    go_to_measure(&mut h, true);
    let tops_empty = SIZES.map(|(w, hgt)| {
        resize(&mut h, w, hgt);
        h.state().measure_charts_rect().expect("charts")
    });
    let mut failures = Vec::new();
    for (spots, primary) in [(1, "Next spot"), (3, "Next: Review")] {
        while h.state().measured_spots() < spots {
            if h.state().measured_spots() > 0 {
                click(&mut h, "Next spot", true);
            }
            let measure = format!("Measure spot {}", h.state().current_spot() + 1);
            click(&mut h, &measure, true);
            if h.state().measured_spots() == 0 {
                // While it plays: "Stop sound" is on screen at phone width, covers
                // no words, and does not widen the page.
                resize(&mut h, 420.0, 860.0);
                assert!(h.state().is_playing(), "nothing playing mid-spot");
                let page = h.state().page_content_rect().expect("page drawn");
                let stop = h.get_by_label("Stop sound").rect();
                let words = h
                    .get_by_label_contains("Flatfield plays a sweep from")
                    .rect();
                eprintln!("playing: page {page:?} stop {stop:?} words {words:?}");
                if page.right() > 420.5 {
                    failures.push(format!("playing: page ends at {:.0}", page.right()));
                }
                if stop.left() < 64.0 || stop.right() > 420.5 {
                    failures.push(format!("playing: Stop sound cut off at {stop:?}"));
                }
                if stop.intersects(words) {
                    failures.push(format!("playing: Stop sound {stop:?} covers {words:?}"));
                }
                resize(&mut h, 1280.0, 720.0);
            }
            step_until(&mut h, |s| !s.is_measuring());
            h.step();
        }
        for ((w, hgt), top_empty) in SIZES.into_iter().zip(tops_empty) {
            resize(&mut h, w, hgt);
            let page = h.state().page_content_rect().expect("page drawn");
            let charts = h.state().measure_charts_rect().expect("charts drawn");
            eprintln!("{w}x{hgt}: page {page:?} charts {charts:?}");
            if page.right() > w + 0.5 {
                failures.push(format!("{w}: page ends at {:.0}", page.right()));
            }
            if charts.right() > w + 0.5 {
                failures.push(format!("{w}: charts end at {:.0}", charts.right()));
            }
            if spots == 1
                && ((charts.top() - top_empty.top()).abs() > 0.5
                    || (charts.height() - top_empty.height()).abs() > 0.5)
            {
                failures.push(format!(
                    "{w}: charts went from {top_empty:?} to {charts:?} as they filled"
                ));
            }
            // Review's chart, one per speaker, with its one number.
            for speaker in ["Left", "Right"] {
                if h.query_all_by_label(&format!("{speaker} speaker"))
                    .next()
                    .is_none()
                {
                    failures.push(format!("{w}: no {speaker} speaker chart"));
                }
            }
            if h.query_all_by_label_contains("dB from target on average · was")
                .count()
                != 2
            {
                failures.push(format!("{w}: not one number per speaker"));
            }
            let rail = if w < 1100.0 { 64.0 } else { 272.0 };
            let bar: Vec<(&str, egui::Rect)> = ["Back", "Measure this spot again", primary]
                .into_iter()
                .map(|l| {
                    let r = h
                        .get_all_by_label(l)
                        .find(|n| n.accesskit_node().role() == egui::Role::Button)
                        .unwrap_or_else(|| panic!("{w}: no {l}"))
                        .rect();
                    (l, r)
                })
                .collect();
            eprintln!("{w}x{hgt}: bar {bar:?}");
            for (l, r) in &bar {
                if r.left() < rail || r.right() > w + 0.5 || r.bottom() > hgt + 0.5 {
                    failures.push(format!("{w}: button {l} cut off at {r:?}"));
                }
                if r.height() > 44.5 {
                    failures.push(format!("{w}: button {l} grew to {r:?}"));
                }
            }
            for pair in bar.windows(2) {
                if pair[0].1.right() > pair[1].1.left() + 0.5 {
                    failures.push(format!("{w}: {} covers {}", pair[0].0, pair[1].0));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// At phone width every spot's Measure page is no wider than the window and its
/// charts keep one height whichever spot is shown. Spot 3 has the longest words.
#[test]
fn measure_page_fits_the_width_at_phone_width() {
    let (w, hgt) = (420.0, 860.0);
    let mut h = app_sized(Laptop::new(0, None), Vec2::new(w, hgt));
    go_to_measure(&mut h, false);
    let mut failures = Vec::new();
    let mut height = None;
    for i in 0..h.state().spot_count() {
        h.state_mut().select_spot(i);
        h.step();
        h.step();
        h.step();
        let page = h.state().page_content_rect().expect("page drawn");
        let charts = h.state().measure_charts_rect().expect("charts drawn");
        eprintln!("spot {}: page {page:?} charts {charts:?}", i + 1);
        if *height.get_or_insert(charts.height()) != charts.height() {
            failures.push(format!("spot {}: charts {charts:?}", i + 1));
        }
        if page.right() > w + 0.5 || charts.right() > w + 0.5 {
            failures.push(format!("spot {}: page {page:?}", i + 1));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// At phone width each speaker's chart card says, before the first round, when its
/// chart comes: one line, whole, inside the card, over nothing else (fault 39).
#[test]
fn empty_measure_charts_say_so_on_one_line_at_phone_width() {
    // Tall enough that the first chart card's top is above the fold under the
    // instruction's larger words.
    let (w, hgt) = (420.0, 1100.0);
    let mut h = app_sized(Laptop::new(0, None), Vec2::new(w, hgt));
    go_to_measure(&mut h, false);
    h.step();
    h.step();
    let charts = h.state().measure_charts_rect().expect("charts drawn");
    let words: Vec<(String, usize, egui::Rect, egui::Rect)> = painted(&h)
        .into_iter()
        .filter_map(|(clip, s)| match s {
            egui::Shape::Text(t) => {
                let ink = t.galley.mesh_bounds.translate(t.pos.to_vec2());
                charts
                    .expand(1.0)
                    .contains(ink.center())
                    .then(|| (t.galley.text().to_string(), t.galley.rows.len(), ink, clip))
            }
            _ => None,
        })
        .collect();
    let notes: Vec<_> = words
        .iter()
        .filter(|(t, ..)| t == "The chart appears after the first pass.")
        .collect();
    // Stacked at phone width: the second card is below the fold (the page scrolls).
    assert!(!notes.is_empty(), "a note per card: {words:?}");
    assert!(
        words.iter().any(|w| w.0 == "Left speaker"),
        "the card names its speaker: {words:?}"
    );
    for (text, rows, ink, clip) in &notes {
        assert_eq!(*rows, 1, "{text:?} wraps onto {rows} lines");
        assert!(
            clip.expand(0.5).contains_rect(*ink),
            "{text:?} {ink:?} sliced by {clip:?}"
        );
        for (other, _, o, _) in &words {
            if o != ink {
                assert!(
                    !o.intersects(*ink),
                    "{text:?} {ink:?} runs into {other:?} {o:?}"
                );
            }
        }
    }
}

/// The Export screen says what Save writes: every app's files, a README and the web page
/// to open for the steps; once saved it points at that page again (fault 42).
#[test]
fn export_screen_says_to_open_index_html() {
    let mut h = app_on_export();
    assert!(
        h.query_by_label(
            "Flatfield saves a version for every sound app it supports, plus a README and an \
             index.html page. Open index.html in your web browser for step-by-step instructions."
        )
        .is_some(),
        "the Export screen does not mention the README and index.html"
    );
    assert!(h.query_by_label(OPEN_PAGE).is_none(), "nothing saved yet");
    let tmp = save_into(&mut h, "index-hint-test", "Hint");
    click(&mut h, "Save all formats", true);
    wait_saved(&mut h);
    assert!(tmp.join("Hint/index.html").is_file());
    assert!(
        h.query_by_label(OPEN_PAGE).is_some(),
        "the saved card does not point at index.html"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

const OPEN_PAGE: &str = "Open index.html there in your web browser for step-by-step instructions.";

/// Leaving Export while it is still fitting stops that work (nothing keeps burning the
/// processor behind another screen); coming back fits again and finishes.
#[test]
fn leaving_export_stops_its_fitting() {
    let mut h = app_on_export();
    // A changed correction: Export has to fit again.
    click(&mut h, "Review", false);
    let mut d = h.state().decisions().clone();
    d.correct_up_to_hz *= 0.8;
    h.state_mut().set_decisions(d);
    h.step();
    step_until(&mut h, |s| !s.is_solving());
    h.step();
    click(&mut h, "Export", false);
    assert!(h.state().export_state().is_preparing(), "Export is fitting");
    click(&mut h, "Review", false);
    assert!(
        !h.state().export_state().is_preparing(),
        "Export is still fitting after the person left"
    );
    click(&mut h, "Export", false);
    wait_export_ready(&mut h);
}

/// Every shape painted last frame with its clip rect, nested shapes flattened.
fn painted<'a, S>(h: &'a Harness<'_, S>) -> Vec<(egui::Rect, &'a egui::Shape)> {
    fn walk<'a>(
        clip: egui::Rect,
        s: &'a egui::Shape,
        out: &mut Vec<(egui::Rect, &'a egui::Shape)>,
    ) {
        match s {
            egui::Shape::Vec(v) => v.iter().for_each(|s| walk(clip, s, out)),
            s => out.push((clip, s)),
        }
    }
    let mut out = Vec::new();
    for c in &h.output().shapes {
        walk(c.clip_rect, &c.shape, &mut out);
    }
    out
}

/// Words on screen that a person cannot read whole: cut short with "…", or sliced
/// at the side by the area they are painted in.
fn cut_words<S>(h: &Harness<'_, S>) -> Vec<String> {
    let mut out = Vec::new();
    for (clip, s) in painted(h) {
        let egui::Shape::Text(t) = s else { continue };
        let ink = t.galley.mesh_bounds.translate(t.pos.to_vec2());
        if !ink.is_positive() || !clip.intersects(ink) {
            continue;
        }
        if t.galley.elided {
            out.push(format!("cut short: {:?}", t.galley.text()));
        }
        if ink.left() < clip.left() - 1.0 || ink.right() > clip.right() + 1.0 {
            out.push(format!("sliced: {:?} {ink:?} in {clip:?}", t.galley.text()));
        }
    }
    out
}

/// Labels and markers of the spot drawing that run into each other: every pair of
/// words, every word and spot marker (a spot's own number sits inside it), every
/// pair of markers, and every word against the head and laptop outlines (wholly in
/// or wholly out).
fn diagram_clashes(h: &Harness<'_, FlatfieldApp>) -> Vec<String> {
    let shapes = painted(h);
    let block = shapes
        .iter()
        .find_map(|(clip, s)| match s {
            egui::Shape::Text(t) if t.galley.text() == "forward" => Some(*clip),
            _ => None,
        })
        .expect("spot drawing on screen");
    let mut words: Vec<(String, egui::Rect)> = Vec::new();
    let mut circles: Vec<(egui::Pos2, f32)> = Vec::new();
    let mut boxes: Vec<egui::Rect> = Vec::new();
    let mut out = Vec::new();
    for (clip, s) in shapes {
        if clip != block {
            continue;
        }
        match s {
            egui::Shape::Text(t) => {
                let ink = t.galley.mesh_bounds.translate(t.pos.to_vec2());
                if !block.expand(0.5).contains_rect(ink) {
                    out.push(format!("{:?} {ink:?} leaves the drawing", t.galley.text()));
                }
                words.push((t.galley.text().to_string(), ink));
            }
            egui::Shape::Circle(c) => circles.push((c.center, c.radius)),
            egui::Shape::Rect(r) => boxes.push(r.rect),
            _ => {}
        }
    }
    for want in ["Screen", "forward", "L", "R"] {
        if !words.iter().any(|w| w.0 == want) {
            out.push(format!("no {want:?} label"));
        }
    }
    circles.sort_by(|a, b| b.1.total_cmp(&a.1));
    assert!(circles.len() >= 4, "head and 3 spots: {circles:?}");
    let (head, markers) = (circles[0], &circles[1..]);
    let nearest = |r: egui::Rect, c: egui::Pos2| r.clamp(c).distance(c);
    let farthest = |r: egui::Rect, c: egui::Pos2| {
        [
            r.left_top(),
            r.right_top(),
            r.left_bottom(),
            r.right_bottom(),
        ]
        .iter()
        .map(|p| p.distance(c))
        .fold(0.0, f32::max)
    };
    for (i, (w, r)) in words.iter().enumerate() {
        for (v, q) in &words[i + 1..] {
            if r.intersects(*q) {
                out.push(format!("{w:?} {r:?} overlaps {v:?} {q:?}"));
            }
        }
        let number = w.chars().all(|c| c.is_ascii_digit());
        for &(c, radius) in markers {
            let own = number && c.distance(r.center()) < 2.0;
            if own && farthest(*r, c) > radius + 1.0 {
                out.push(format!("{w:?} {r:?} spills out of its marker"));
            }
            if !own && nearest(*r, c) < radius {
                out.push(format!("{w:?} {r:?} overlaps the marker at {c:?}"));
            }
        }
        if !number && nearest(*r, head.0) < head.1 && farthest(*r, head.0) > head.1 {
            out.push(format!("{w:?} {r:?} runs into the head {head:?}"));
        }
        for b in &boxes {
            if b.intersects(*r) && !b.expand(0.5).contains_rect(*r) {
                out.push(format!("{w:?} {r:?} crosses the outline {b:?}"));
            }
        }
    }
    for (i, a) in markers.iter().enumerate() {
        for b in &markers[i + 1..] {
            if a.0.distance(b.0) < a.1 + b.1 {
                out.push(format!("markers {a:?} and {b:?} overlap"));
            }
        }
    }
    out
}

/// Measure reads whole at every width from phone up, while a spot is measured and
/// after: no status, progress or chart words cut off, nothing in the spot drawing
/// on top of anything else, and the charts neither moving nor changing height.
#[test]
fn measure_words_are_whole_and_the_spot_drawing_never_overlaps() {
    let mut failures = std::collections::BTreeSet::new();
    for (w, hgt) in [(420.0, 860.0), (600.0, 900.0), (1280.0, 720.0)] {
        let mut h = app_sized(Laptop::new(0, None), Vec2::new(w, hgt));
        go_to_measure(&mut h, true);
        h.run_steps(3);
        let first = h.state().measure_charts_rect().expect("charts");
        let mut check = |h: &Harness<'_, FlatfieldApp>, when: &str| {
            for f in cut_words(h).into_iter().chain(diagram_clashes(h)) {
                failures.insert(format!("{w} {when}: {f}"));
            }
            // Nothing moves or changes height as rounds land (the page may scroll).
            let charts = h.state().measure_charts_rect().expect("charts");
            if (charts.top() - first.top()).abs() > 0.5
                || (charts.height() - first.height()).abs() > 0.5
            {
                failures.insert(format!(
                    "{w} {when}: charts went from {first:?} to {charts:?}"
                ));
            }
        };
        check(&h, "ready");
        click(&mut h, "Measure spot 1", true);
        assert!(h.state().is_measuring());
        let mut frames = 0;
        while h.state().is_measuring() {
            h.step();
            check(&h, "measuring");
            frames += 1;
            assert!(frames < FRAME_CAP, "spot never finished");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        h.run_steps(3);
        assert_eq!(h.state().measured_spots(), 1);
        check(&h, "measured");
        eprintln!(
            "{w}x{hgt}: {frames} frames while measuring, charts {:?}",
            h.state().measure_charts_rect()
        );
        // Spot 3 (middle of the head): the longest heading and the middle marker lit.
        h.state_mut().select_spot(2);
        h.run_steps(3);
        for f in cut_words(&h).into_iter().chain(diagram_clashes(&h)) {
            failures.insert(format!("{w} spot 3: {f}"));
        }
    }
    let shown: Vec<&String> = failures.iter().take(60).collect();
    assert!(failures.is_empty(), "{} faults: {shown:#?}", failures.len());
}

/// The app's fonts and sizes for a bare `Ui` (the fonts take effect on the next
/// frame, so they are set once).
fn app_look(ui: &mut egui::Ui, fonts_set: &mut bool) {
    if !std::mem::replace(fonts_set, true) {
        theme::install_fonts(ui.ctx());
    }
    theme::apply_theme_to_ui(ui, flatfield_app::ThemeMode::Dark);
}

/// The longest status, progress and note wordings read whole in the room a
/// 420 px window gives them, though a short measurement never produces them.
#[test]
fn longest_measure_wordings_read_whole_on_a_phone() {
    use flatfield_app::measure_loop as m;
    const CARD: f32 = 282.0;
    let mut fonts = false;
    let mut h = Harness::builder()
        .with_size(Vec2::new(420.0, 400.0))
        .build_ui(move |ui| {
            app_look(ui, &mut fonts);
            let view = m::LoopView {
                rounds: 5,
                bands: vec![1_000.0; 22],
                steady: vec![true; 22],
                filters: 99,
                ..m::LoopView::default()
            };
            let sweep = "Sweep 100%";
            let headline = m::LONGEST_HEADLINE.to_string();
            let short = headline.replacen("Spot 8 of 8 · ", "", 1);
            for (wordings, style, width) in [
                (vec![headline, short], egui::TextStyle::Body, CARD - 26.0),
                (
                    m::progress_wordings(&view, sweep),
                    egui::TextStyle::Small,
                    CARD,
                ),
            ] {
                let (slot, _) =
                    ui.allocate_exact_size(Vec2::new(width, 40.0), egui::Sense::hover());
                m::status_text(ui, slot, &wordings, &style, egui::Color32::WHITE, 2);
            }
            for note in [
                m::mismatch_note("All speakers together", 12_000.0, -12.5),
                m::gave_up_note(6, &[125.0, 2_500.0, 12_500.0]),
                m::gave_up_note(6, &[100.0, 125.0, 160.0, 200.0, 12_500.0]),
            ] {
                let mut job = egui::text::LayoutJob::simple(
                    note,
                    egui::TextStyle::Small.resolve(ui.style()),
                    egui::Color32::WHITE,
                    CARD,
                );
                job.wrap.max_rows = 3;
                let galley = ui.painter().layout_job(job);
                let (slot, _) = ui.allocate_exact_size(Vec2::new(CARD, 48.0), egui::Sense::hover());
                ui.painter().galley(slot.min, galley, egui::Color32::WHITE);
            }
        });
    h.run_steps(3);
    let cut = cut_words(&h);
    assert!(cut.is_empty(), "{cut:#?}");
}
