//! Guided sidebar stepper & completion ticks:
//! - On cold Home all six calibration steps are dimmed and locked (unclickable, 0 green
//!   checkmarks, no "Spot 1 of 3" subtitle).
//! - Clicking Home from "What you're tuning" does not falsely tick "What you're tuning"
//!   or "Connect".
//! - Steps unlock and tick strictly in forward progression; completed steps stay clickable
//!   to go back; Measure and Review tick only after measuring finishes.
//! - Opening a saved session unlocks "What you're tuning" through "Export", ticks
//!   completed steps, and lands on Review.

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::{FlatfieldApp, Screen, synthetic_laptop_backend};
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, PlayRecordRequest, RecordRequest,
    Result,
};
use std::sync::Arc;

/// Wraps `synthetic_laptop_backend()` with a steady room-level gain for the Level
/// check (same `delay_gain(240, 0.092)` as `three_spots.rs` / `close_mic.rs`) so
/// Level settles to `Good` instead of reading >90 dB (`TurnDown`).
struct SettledLevel {
    level: FakeBackend,
    measure: Arc<dyn Backend>,
}

impl SettledLevel {
    fn new() -> Arc<Self> {
        let mut level = FakeBackend::delay_gain(240, 0.092);
        level.ambient = (0..48_000)
            .map(|i| 1e-4 * ((i * 7919 % 1000) as f64 / 500.0 - 1.0))
            .collect();
        Arc::new(Self {
            level,
            measure: synthetic_laptop_backend(),
        })
    }
}

impl Backend for SettledLevel {
    fn checks_mic_volume(&self, i: &str) -> bool {
        self.level.checks_mic_volume(i)
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        self.measure.devices()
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

const CAL: &str = include_str!("../fixtures/umik2_8199999.txt");

const CALIBRATION_STEPS: [Screen; 6] = [
    Screen::Scenario,
    Screen::Connect,
    Screen::Level,
    Screen::Measure,
    Screen::Review,
    Screen::Export,
];

#[track_caller]
fn step_until(h: &mut Harness<'_, FlatfieldApp>, cond: impl Fn(&FlatfieldApp) -> bool) {
    let t = std::time::Instant::now();
    while t.elapsed().as_secs() < 300 {
        h.step();
        if cond(h.state()) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    panic!(
        "condition never held: {:?} {:?}",
        h.state().screen(),
        h.state().error_message()
    );
}

fn click(h: &mut Harness<'_, FlatfieldApp>, label: &str) {
    h.get_all_by_label(label)
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no {label} button"))
        .click();
    h.step();
}

fn click_rail(h: &mut Harness<'_, FlatfieldApp>, label: &str) {
    h.get_all_by_label(label)
        .next()
        .unwrap_or_else(|| panic!("no rail label {label}"))
        .click();
    h.step();
    h.step();
}

fn new_harness(tag: &str) -> (Harness<'static, FlatfieldApp>, std::path::PathBuf) {
    let dir =
        std::env::temp_dir().join(format!("flatfield-nav-ticks-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sessions = dir.join("sessions");
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, SettledLevel::new(), true);
            a.set_countdown_s(0.0);
            a.set_session_store(Some(sessions), None);
            a
        });
    step_until(&mut h, |s| !s.devices_loading());
    h.step();
    (h, dir)
}

/// Neither Measure nor Review is ticked, `when`.
fn unfinished(a: &FlatfieldApp, when: &str) {
    for s in [Screen::Measure, Screen::Review, Screen::Export] {
        assert!(!a.step_ticked(s), "{} ticked {when}", s.label());
    }
}

/// Click `button` and check the ticks on every frame of the run it starts.
fn measure_unticked(h: &mut Harness<'_, FlatfieldApp>, button: &str) {
    click(h, button);
    assert!(h.state().is_measuring(), "{button} starts a measurement");
    while h.state().is_measuring() {
        unfinished(h.state(), &format!("while measuring ({button})"));
        std::thread::sleep(std::time::Duration::from_millis(5));
        h.step();
    }
    assert_eq!(h.state().error_message(), None);
}

#[test]
fn cold_home_locks_all_six_steps_with_no_checkmarks_or_spot_subtitle() {
    let (mut h, dir) = new_harness("cold-home");
    assert_eq!(h.state().screen(), Screen::Home);
    assert!(!h.state().has_active_session());
    assert!(h.state().step_unlocked(Screen::Home));
    assert!(!h.state().step_ticked(Screen::Home));

    // Zero green checkmarks, all six steps locked, and no "Spot 1 of 3" subtitle.
    for s in CALIBRATION_STEPS {
        assert!(
            !h.state().step_unlocked(s),
            "{} must be locked on cold Home",
            s.label()
        );
        assert!(
            !h.state().step_ticked(s),
            "{} must not be ticked on cold Home",
            s.label()
        );
    }
    assert!(
        h.query_by_label_contains("Spot 1 of").is_none(),
        "no Spot X of Y subtitle on blank Home"
    );

    // Clicking any locked rail step keeps screen == Screen::Home, and set_screen enforces the lock.
    for s in CALIBRATION_STEPS {
        click_rail(&mut h, s.label());
        assert_eq!(
            h.state().screen(),
            Screen::Home,
            "clicking locked {} must stay on Home",
            s.label()
        );
        h.state_mut().set_screen(s);
        h.step();
        assert_eq!(
            h.state().screen(),
            Screen::Home,
            "set_screen({s:?}) must stay on Home while locked"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn home_from_scenario_does_not_tick_scenario_or_connect_and_stays_resumable() {
    let (mut h, dir) = new_harness("home-from-scenario");
    click(&mut h, "New measurement");
    assert_eq!(h.state().screen(), Screen::Scenario);
    assert!(h.state().has_active_session());
    assert!(h.state().step_unlocked(Screen::Scenario));
    for s in [
        Screen::Connect,
        Screen::Level,
        Screen::Measure,
        Screen::Review,
        Screen::Export,
    ] {
        assert!(!h.state().step_unlocked(s), "{} still locked", s.label());
    }
    for s in Screen::ALL {
        assert!(!h.state().step_ticked(s), "{} not ticked yet", s.label());
    }
    assert!(
        h.query_by_label_contains("Spot 1 of").is_none(),
        "no Spot X of Y before reaching Measure"
    );

    // Clicking Home from "What you're tuning" does NOT tick Scenario or Connect.
    click_rail(&mut h, "Home");
    assert_eq!(h.state().screen(), Screen::Home);
    assert!(
        !h.state().step_ticked(Screen::Scenario),
        "leaving Scenario for Home must not tick Scenario"
    );
    assert!(
        !h.state().step_ticked(Screen::Connect),
        "Connect must never auto-tick in the background"
    );
    assert!(
        !h.state().step_unlocked(Screen::Connect),
        "Connect must remain locked until Next: Connect"
    );
    // Session stays resumable via the unlocked Scenario step.
    click_rail(&mut h, "What you're tuning");
    assert_eq!(h.state().screen(), Screen::Scenario);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn measure_and_review_are_ticked_only_after_measuring_is_finished() {
    let (mut h, dir) = new_harness("forward");

    // Step 1: Scenario.
    click(&mut h, "New measurement");
    assert_eq!(h.state().screen(), Screen::Scenario);
    assert!(!h.state().step_ticked(Screen::Scenario));
    assert!(!h.state().step_unlocked(Screen::Connect));

    // Advance to Step 2: Connect.
    click(&mut h, "Next: Connect");
    assert_eq!(h.state().screen(), Screen::Connect);
    assert!(h.state().step_ticked(Screen::Scenario));
    assert!(h.state().step_unlocked(Screen::Connect));
    assert!(!h.state().step_ticked(Screen::Connect));
    assert!(!h.state().step_unlocked(Screen::Level));
    assert!(h.query_by_label_contains("Spot 1 of").is_none());

    // Revisiting completed Scenario works and does NOT falsely tick Connect.
    click_rail(&mut h, "What you're tuning");
    assert_eq!(h.state().screen(), Screen::Scenario);
    assert!(!h.state().step_ticked(Screen::Connect));
    click_rail(&mut h, "Connect");
    assert_eq!(h.state().screen(), Screen::Connect);

    // Load calibration and advance to Step 3: Level.
    h.state_mut().load_cal_bytes("8199999.txt", CAL.as_bytes());
    h.step();
    click(&mut h, "Next: Level");
    assert_eq!(h.state().screen(), Screen::Level);
    assert!(h.state().step_ticked(Screen::Connect));
    assert!(h.state().step_unlocked(Screen::Level));
    assert!(!h.state().step_ticked(Screen::Level));
    assert!(!h.state().step_unlocked(Screen::Measure));
    assert!(h.query_by_label_contains("Spot 1 of").is_none());

    click(&mut h, "Start test sound");
    step_until(&mut h, |s| {
        s.level_view()
            .and_then(|v| v.assessment.as_ref())
            .is_some_and(|a| a.instruction.is_settled())
    });
    h.step();
    assert!(!h.state().step_ticked(Screen::Level), "still setting level");
    assert!(!h.state().step_unlocked(Screen::Measure));

    // Advance to Step 4: Measure.
    click(&mut h, "Next: Measure");
    step_until(&mut h, |s| {
        s.screen() == Screen::Measure && !s.is_level_running()
    });
    assert!(h.state().step_ticked(Screen::Level), "level is finished");
    assert!(h.state().step_unlocked(Screen::Measure));
    assert!(
        h.query_by_label("Spot 1 of 3").is_some(),
        "Spot X of Y appears once Measure is reached"
    );
    assert!(!h.state().step_unlocked(Screen::Review));
    assert!(!h.state().step_unlocked(Screen::Export));
    unfinished(h.state(), "before the first spot");

    for spot in 1..=3 {
        if spot > 1 {
            click(&mut h, "Next spot");
        }
        measure_unticked(&mut h, &format!("Measure spot {spot}"));
        // Review works its correction out in the background, from the spots so far,
        // but stays locked and unticked until measuring is completely finished.
        step_until(&mut h, |s| s.solved_review().is_some());
        if spot < 3 {
            unfinished(h.state(), &format!("after spot {spot} of 3"));
            assert!(!h.state().step_unlocked(Screen::Review));
            assert!(!h.state().step_unlocked(Screen::Export));
            click_rail(&mut h, "Review");
            assert_eq!(h.state().screen(), Screen::Measure);
        }
    }
    while let Some(label) = h.state().close_mic_next() {
        unfinished(h.state(), "with a close-mic sweep still to do");
        assert!(!h.state().step_unlocked(Screen::Review));
        measure_unticked(
            &mut h,
            &format!("Measure {} speaker up close", label.to_lowercase()),
        );
    }
    step_until(&mut h, |s| s.solved_review().is_some());
    assert!(h.state().step_ticked(Screen::Measure), "measuring is done");
    assert!(h.state().step_unlocked(Screen::Review), "review unlocked");
    assert!(h.state().step_ticked(Screen::Review), "review is ready");
    assert!(h.state().step_unlocked(Screen::Export), "export unlocked");
    assert!(!h.state().step_ticked(Screen::Export), "nothing saved");

    // Completed earlier steps remain clickable to go back.
    click_rail(&mut h, "Connect");
    assert_eq!(h.state().screen(), Screen::Connect);
    click_rail(&mut h, "Measure");
    assert_eq!(h.state().screen(), Screen::Measure);

    // Measuring a spot again: neither is finished until it is.
    measure_unticked(&mut h, "Measure this spot again");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn opening_saved_session_unlocks_through_export_and_lands_on_review() {
    let (mut h, dir) = new_harness("saved-session");
    let path = dir.join("old.flatfield");
    std::fs::copy(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/old_session_2spot.flatfield"),
        &path,
    )
    .unwrap();
    h.state_mut().open_session(&path);
    h.run_steps(2);
    assert_eq!(h.state().screen(), Screen::Review);
    assert!(h.state().has_active_session());
    for s in CALIBRATION_STEPS {
        assert!(
            h.state().step_unlocked(s),
            "saved session unlocks {}",
            s.label()
        );
    }
    for s in [
        Screen::Scenario,
        Screen::Connect,
        Screen::Level,
        Screen::Measure,
    ] {
        assert!(
            h.state().step_ticked(s),
            "saved session ticks {}",
            s.label()
        );
    }
    assert!(!h.state().step_ticked(Screen::Export));
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    assert!(h.state().step_ticked(Screen::Review));
    click_rail(&mut h, "Export");
    assert_eq!(h.state().screen(), Screen::Export);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A saved session has no checked volume: Measure says to set it, and the button it
/// names goes there. (Before, it said "press Measure spot 3" beside a dead button.)
#[test]
fn reopened_session_is_sent_to_level_before_measuring_its_missing_spot() {
    let (mut h, dir) = new_harness("reopened-measure");
    let path = dir.join("old.flatfield");
    std::fs::copy(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/old_session_2spot.flatfield"),
        &path,
    )
    .unwrap();
    h.state_mut().open_session(&path);
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    h.state_mut().select_spot(2);
    click_rail(&mut h, "Measure");
    h.run_steps(2);
    let step = h.state().measure_guide(false).step;
    let page = ["Level", "Connect"]
        .into_iter()
        .find(|p| h.query_by_label(&format!("Go to {p}")).is_some())
        .expect("a button that leads on");
    assert!(step.contains(page), "{step}");
    let label = format!("Go to {page}");
    let button = h.get_by_label(&label);
    assert!(!button.accesskit_node().is_disabled());
    button.click();
    h.run_steps(2);
    assert_eq!(h.state().screen().label(), page);
    let _ = std::fs::remove_dir_all(&dir);
}
