//! A step in the side nav is ticked only after it is finished (owner 2026-12-07: "Review"
//! turned green while he was still measuring).

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::{FlatfieldApp, Screen, synthetic_laptop_backend};

const CAL: &str = include_str!("fixtures/umik2_8107550.txt");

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
fn measure_and_review_are_ticked_only_after_measuring_is_finished() {
    let dir = std::env::temp_dir().join(format!("flatfield-nav-ticks-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sessions = dir.join("sessions");
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, synthetic_laptop_backend(), true);
            a.set_countdown_s(0.0);
            a.set_session_store(Some(sessions), None);
            a
        });
    step_until(&mut h, |s| !s.devices_loading());
    click(&mut h, "New measurement");
    click(&mut h, "Next: Connect");
    h.state_mut().load_cal_bytes("8107550.txt", CAL.as_bytes());
    h.step();
    click(&mut h, "Next: Level");
    click(&mut h, "Start test sound");
    step_until(&mut h, |s| {
        s.level_view().is_some_and(|v| v.assessment.is_some())
    });
    assert!(!h.state().step_ticked(Screen::Level), "still setting level");
    click(&mut h, "Next: Measure");
    step_until(&mut h, |s| {
        s.screen() == Screen::Measure && !s.is_level_running()
    });
    assert!(h.state().step_ticked(Screen::Level), "level is finished");
    unfinished(h.state(), "before the first spot");

    for spot in 1..=3 {
        if spot > 1 {
            click(&mut h, "Next spot");
        }
        measure_unticked(&mut h, &format!("Measure spot {spot}"));
        // Review works its correction out in the background, from the spots so far.
        step_until(&mut h, |s| s.solved_review().is_some());
        if spot < 3 {
            unfinished(h.state(), &format!("after spot {spot} of 3"));
        }
    }
    while let Some(label) = h.state().close_mic_next() {
        unfinished(h.state(), "with a close-mic sweep still to do");
        measure_unticked(
            &mut h,
            &format!("Measure {} speaker up close", label.to_lowercase()),
        );
    }
    step_until(&mut h, |s| s.solved_review().is_some());
    assert!(h.state().step_ticked(Screen::Measure), "measuring is done");
    assert!(h.state().step_ticked(Screen::Review), "review is ready");
    assert!(!h.state().step_ticked(Screen::Export), "nothing saved");

    // Measuring a spot again: neither is finished until it is.
    measure_unticked(&mut h, "Measure this spot again");
    let _ = std::fs::remove_dir_all(&dir);
}
