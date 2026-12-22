//! Review's simple-by-default screen: controls hidden behind one "Advanced
//! settings" disclosure, "Reset to defaults", and the channel-mode round trip
//! (pick another mode, come back: the screen must equal a fresh default solve,
//! with no leftover per-channel values from the other mode).

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::{Decisions, FlatfieldApp, Screen};
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, PlayRecordRequest, RecordRequest,
    Result, StreamConfigDesc,
};
use flatfield_dsp::sim::SimSystem;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const CAL: &str = include_str!("../fixtures/umik2_8107550.txt");

/// This laptop's devices with fake audio behind them (as in `every_button.rs`).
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
    fn new() -> Arc<Self> {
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
                sys.run(played, 48_000)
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
            dev("hdmi:CARD=PCH,DEV=0", "HDA Intel PCH", false, true),
            dev(
                "front:CARD=HyUXGAB201Camer,DEV=0",
                "Hy-UXGA(B201)-Camera",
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

fn step_until(h: &mut Harness<'_, FlatfieldApp>, cond: impl Fn(&FlatfieldApp) -> bool) {
    for _ in 0..FRAME_CAP {
        h.step();
        if cond(h.state()) {
            return;
        }
        std::thread::sleep(WAIT_PAUSE);
    }
    panic!("condition never held");
}

fn click(h: &mut Harness<'_, FlatfieldApp>, label: &str, button: bool) {
    h.get_all_by_label(label)
        .find(|n| !button || n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no {label}"))
        .click();
    h.step();
    h.step();
}

/// Click a control that may be scrolled out of view (the content area scrolls).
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

fn app(backend: Arc<Laptop>) -> Harness<'static, FlatfieldApp> {
    let mut h = Harness::builder()
        .with_size(Vec2::new(960.0, 700.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, backend, true);
            a.set_countdown_s(0.2);
            a
        });
    step_until(&mut h, |s| !s.devices_loading());
    h.step();
    h
}

/// Measure all spots through the guided flow and land on a solved Review screen.
fn review_solved(h: &mut Harness<'_, FlatfieldApp>) {
    click(h, "New measurement", true);
    click(h, "Next: Connect", true);
    h.state_mut().load_cal_bytes("8107550.txt", CAL.as_bytes());
    h.step();
    click(h, "Next: Level", true);
    h.state_mut()
        .assume_level_reading(flatfield_app::safe_level::LevelReading {
            bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
            calibrated: true,
        });
    h.step();
    click(h, "Next: Measure", true);
    assert_eq!(h.state().screen(), Screen::Measure);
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
    assert_eq!(h.state().measured_spots(), total);
    click(h, "Next: Review", true);
    assert_eq!(h.state().screen(), Screen::Review);
    step_until(h, |s| !s.is_solving() && s.solved_review().is_some());
    h.step();
}

/// Everything the Review screen shows for a landed solve: the summary line,
/// every speaker's predicted curve and error numbers, and the filter list per
/// speaker (with trims and preamp) — full precision, so equality here means the
/// screen is pixel-for-pixel the same story.
fn visible_state(s: &flatfield_app::SolvedReview) -> String {
    use std::fmt::Write as _;
    let corr = &s.primary.correction;
    let mut out = String::new();
    let _ = writeln!(out, "summary: {}", s.summary_sentence);
    let _ = writeln!(out, "mode: {:?}", corr.mode);
    let _ = writeln!(out, "preamp: {:?}", corr.preamp_db);
    for sp in &s.speaker_plots {
        let _ = writeln!(
            out,
            "plot {} before {:?} after {:?}",
            sp.name, sp.error_before_db, sp.error_after_db
        );
        for p in &sp.predicted_curve {
            let _ = writeln!(out, "  pred {:?} {:?}", p.x, p.y);
        }
    }
    for (ci, ch) in corr.channels.iter().enumerate() {
        let _ = writeln!(out, "ch {} trim {:?}", ch.name, ch.gain_db);
        for f in corr.filters_for(ci) {
            let _ = writeln!(out, "  filter {:?}", f);
        }
    }
    out
}

/// The mode round trip the owner reported as broken: pick another mode, come
/// back to the default — the screen must show exactly a fresh default solve.
#[test]
fn channel_mode_round_trip_shows_a_fresh_default_solve() {
    let mut h = app(Laptop::new());
    review_solved(&mut h);
    let fresh_default = visible_state(h.state().solved_review().unwrap());
    // Sanity: the two speakers really do get different corrections by default
    // (Linked below 500 Hz), so this comparison has teeth.
    assert!(fresh_default.contains("ch Left"), "{fresh_default}");
    assert!(fresh_default.contains("ch Right"), "{fresh_default}");

    // Click through the modes the way a person does: without waiting for each
    // solve, then back to the default.
    click_scrolled(&mut h, "Advanced settings ▶", true);
    click_scrolled(&mut h, "Each speaker separately", false);
    click_scrolled(&mut h, "One correction for both speakers", false);
    click_scrolled(&mut h, "Bass separate, treble shared (default)", false);
    assert_eq!(
        h.state().decisions().channel_mode,
        flatfield_app::ChannelModeChoice::Linked
    );
    // The final solve lands and stops.
    step_until(&mut h, |s| {
        !s.is_solving()
            && s.solved_review().is_some_and(|r| {
                r.decisions.channel_mode == flatfield_app::ChannelModeChoice::Linked
            })
    });
    h.step();
    h.step();
    let after = visible_state(h.state().solved_review().unwrap());
    assert_eq!(
        after, fresh_default,
        "going back to the default mode must show the fresh default solve"
    );

    // The strict variant, which is also the owner's report at the display
    // level: land the other mode, come back to the default — while the
    // default's solve is still working, the screen must not keep showing the
    // other mode's per-speaker values as if they were current.
    click_scrolled(&mut h, "Each speaker separately", false);
    step_until(&mut h, |s| {
        !s.is_solving()
            && s.solved_review().is_some_and(|r| {
                r.decisions.channel_mode == flatfield_app::ChannelModeChoice::PerSpeaker
            })
    });
    h.step();
    assert!(
        h.query_all_by_label_contains("filters, trim").count() >= 2,
        "sanity: the Per speaker list is on screen after its solve landed"
    );
    click_scrolled(&mut h, "Bass separate, treble shared (default)", false);
    assert!(
        h.state().is_solving(),
        "the default's solve must be working after going back to it"
    );
    assert!(
        h.query_all_by_label_contains("filters, trim").count() == 0,
        "the other mode's per-channel values must leave the screen while the default re-solves"
    );
    step_until(&mut h, |s| {
        !s.is_solving()
            && s.solved_review().is_some_and(|r| {
                r.decisions.channel_mode == flatfield_app::ChannelModeChoice::Linked
            })
    });
    h.step();
    assert!(
        h.query_all_by_label_contains("filters, trim").count() >= 2,
        "the default's list is back after its solve landed"
    );
    let after_strict = visible_state(h.state().solved_review().unwrap());
    assert_eq!(
        after_strict, fresh_default,
        "the default solve must not keep anything from the other mode"
    );
}

/// Simple by default: the knobs and the channel-mode row are hidden until the
/// one "Advanced settings" disclosure is opened.
#[test]
fn advanced_controls_hidden_by_default() {
    let mut h = app(Laptop::new());
    review_solved(&mut h);

    // The default view: graphs, the plain result line, no knobs, no mode row.
    assert!(h.query_by_label("Left speaker").is_some());
    assert!(h.query_by_label("Right speaker").is_some());
    assert!(
        h.query_by_label_contains("Across your ").is_some(),
        "the plain result line"
    );
    for hidden in ["Bass", "Treble tilt", "Maximum boost", "Correct up to"] {
        assert!(
            h.query_by_label(hidden).is_none(),
            "{hidden} must be hidden by default"
        );
    }
    assert!(
        h.query_by_label_contains("How should the correction be shared")
            .is_none(),
        "the channel mode row must be hidden by default"
    );

    // One disclosure button opens everything.
    click_scrolled(&mut h, "Advanced settings ▶", true);
    for shown in ["Bass", "Treble tilt", "Maximum boost", "Correct up to"] {
        assert!(
            h.query_by_label(shown).is_some(),
            "{shown} must appear when Advanced is open"
        );
    }
    assert!(
        h.query_by_label_contains("How should the correction be shared")
            .is_some()
    );
}

/// "Reset to defaults" restores `Decisions::default()` and triggers exactly one
/// re-solve; it is disabled while already at defaults.
#[test]
fn reset_to_defaults_restores_decisions_and_resolves_once() {
    let mut h = app(Laptop::new());
    review_solved(&mut h);
    click_scrolled(&mut h, "Advanced settings ▶", true);

    // Mess with the knobs (and the mode, the other sticky control).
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
    click_scrolled(&mut h, "Each speaker separately", false);
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    h.step();
    let d = h.state().decisions().clone();
    assert!((d.bass_db - 2.0).abs() < 1e-9);
    assert_ne!(d.channel_mode, flatfield_app::ChannelModeChoice::Linked);

    // Reset: every knob back to the laptop defaults, one new solve.
    let g_before = h.state().solved_review().unwrap().generation;
    click_scrolled(&mut h, "Reset to defaults", true);
    // Every knob back; how the spots were measured (room-free from the gate's limit) is
    // the measurements', not a setting, so it stays.
    let want = Decisions {
        room_free_from_hz: d.room_free_from_hz,
        ..Decisions::default()
    };
    assert!(want.room_free_from_hz.is_some(), "a laptop reads room-free");
    assert_eq!(h.state().decisions().clone(), want);
    step_until(&mut h, |s| {
        !s.is_solving()
            && s.solved_review()
                .is_some_and(|r| r.decisions == *s.decisions())
    });
    let solved = h.state().solved_review().unwrap();
    assert_eq!(
        solved.generation,
        g_before + 1,
        "reset must trigger exactly one re-solve"
    );
    assert_eq!(solved.decisions, want);
    // At defaults the button is disabled.
    let reset = h
        .get_all_by_label("Reset to defaults")
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .expect("Reset to defaults button");
    assert!(
        reset.accesskit_node().is_disabled(),
        "reset must be disabled at defaults"
    );
}

/// At the 960 px minimum window width, nothing on Review may overflow the
/// window horizontally, in the default view or with Advanced open (the
/// content area scrolls vertically, so only x-bounds are meaningful).
#[test]
fn nothing_overflows_at_the_960px_minimum_width() {
    let mut h = app(Laptop::new());
    review_solved(&mut h);
    let win = 960.0;
    let in_window = |h: &Harness<'_, FlatfieldApp>, needles: &[&str]| {
        for n in needles {
            for node in h.query_all_by_label_contains(n) {
                let r = node.rect();
                assert!(
                    r.left() >= 0.0 && r.right() <= win,
                    "{n} is off the page: rect {r:?} (window {win} px wide)"
                );
            }
        }
    };

    in_window(
        &h,
        &[
            "Left speaker",
            "Right speaker",
            "Across your ",
            "Advanced settings",
        ],
    );

    click_scrolled(&mut h, "Advanced settings ▶", true);
    in_window(
        &h,
        &[
            "Sound adjustments",
            "Bass",
            "Treble tilt",
            "Maximum boost",
            "Correct up to",
            "No added delay",
            "How should the correction be shared",
            "Bass separate, treble shared",
            "Each speaker separately",
            "One correction for both speakers",
            "The usual choice",
            "Every speaker gets its own full correction",
            "Both speakers share the same single correction",
            "Preamp",
            "filters, trim",
            "Reset to defaults",
        ],
    );
}

/// Two offscreen wgpu screenshots (never an on-screen window) at the 960 px
/// minimum window width: the default simple view, and the Advanced section
/// open. Written under `target/`. Run with `-- --ignored`.
#[test]
#[ignore = "writes screenshots; run by hand"]
fn render_review_simple_screenshots() {
    let out = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target");
    std::fs::create_dir_all(&out).unwrap();
    let backend = Laptop::new();
    let mut h = Harness::builder()
        .with_size(Vec2::new(960.0, 900.0))
        .with_render_cursor(false)
        .wgpu()
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, backend, true);
            a.set_countdown_s(0.0);
            a
        });
    step_until(&mut h, |s| !s.devices_loading());
    h.step();
    h.state_mut().set_theme_mode(flatfield_app::ThemeMode::Dark);
    review_solved(&mut h);
    h.run_steps(3);
    h.render()
        .expect("render default view")
        .save(out.join("review-simple-default.png"))
        .unwrap();

    // Advanced open: bring the channel-mode rows (the part that was renamed)
    // into view, with the reset button at the end of the section.
    click_scrolled(&mut h, "Advanced settings ▶", true);
    h.get_all_by_label("How should the correction be shared between your speakers?")
        .next()
        .expect("the mode question")
        .scroll_to_me();
    h.run_steps(3);
    h.render()
        .expect("render advanced view")
        .save(out.join("review-simple-advanced.png"))
        .unwrap();
}
