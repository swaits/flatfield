//! Target-curve selection up front on "What you're tuning", locking through Measure and
//! Review (with "Change target & re-measure"), single-curve solving & export (zero files
//! for unmeasured curves), and backward compatibility for saved sessions.

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::review::{curves_for, default_curve};
use flatfield_app::{Decisions, FlatfieldApp, RecentSessions, ReviewState, Screen, TargetPreset};
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, PlayRecordRequest, RecordRequest,
    Result, StreamConfigDesc,
};
use flatfield_dsp::curves::HouseCurve;
use flatfield_dsp::sim::SimSystem;
use flatfield_session::model::ScenarioKind;
use flatfield_session::{ChannelSpec, Session};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

const CAL: &str = include_str!("../fixtures/umik2_8199999.txt");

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

const FRAME_CAP: usize = 2_000_000;
const WAIT_PAUSE: std::time::Duration = std::time::Duration::from_millis(40);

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

fn has_button(h: &Harness<'_, FlatfieldApp>, label: &str) -> bool {
    h.query_all_by_label(label)
        .any(|n| n.accesskit_node().role() == egui::Role::Button)
}

fn app_sized(backend: Arc<Laptop>, size: Vec2) -> Harness<'static, FlatfieldApp> {
    let mut h = Harness::builder().with_size(size).build_eframe(move |cc| {
        let mut a = FlatfieldApp::new(cc, backend, true);
        a.set_countdown_s(0.2);
        a
    });
    step_until(&mut h, |s| !s.devices_loading());
    h.step();
    h
}

fn app(backend: Arc<Laptop>) -> Harness<'static, FlatfieldApp> {
    app_sized(backend, Vec2::new(960.0, 700.0))
}

fn button_label(curve: HouseCurve, default: HouseCurve) -> String {
    if curve == default {
        format!("{} (recommended)", curve.name())
    } else {
        curve.name().to_string()
    }
}

/// Measure all spots through the guided flow (optionally picking a target curve on
/// "What you're tuning") and land on a solved Review screen.
fn review_solved_with_curve(h: &mut Harness<'_, FlatfieldApp>, pick_curve: Option<HouseCurve>) {
    click(h, "New measurement", true);
    assert_eq!(h.state().screen(), Screen::Scenario);
    if let Some(curve) = pick_curve {
        let default = default_curve(ScenarioKind::Laptop);
        click_scrolled(h, &button_label(curve, default), true);
        assert_eq!(
            h.state().decisions().target,
            TargetPreset::from_curve(curve)
        );
    }
    click(h, "Next: Connect", true);
    h.state_mut().load_cal_bytes("8199999.txt", CAL.as_bytes());
    h.step();
    click(h, "Next: Level", true);
    h.state_mut()
        .assume_level_reading(flatfield_app::safe_level::LevelReading {
            bands: vec![(50.0, 79.0), (1_000.0, 79.0), (16_000.0, 79.0)],
            calibrated: true,
        });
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

/// The target a curve's solve aims at, relative to the mid-band anchor: the curve's own
/// definition, shifted only so its mid band sits at the measured level.
fn definition(curve: HouseCurve, freqs: &[f64]) -> Vec<f64> {
    let (lo, hi) = flatfield_dsp::target::MID_BAND_HZ;
    let mid: Vec<f64> = freqs
        .iter()
        .filter(|f| (lo..=hi).contains(*f))
        .map(|&f| curve.shape_db(f))
        .collect();
    let mid = mid.iter().sum::<f64>() / mid.len() as f64;
    freqs.iter().map(|&f| curve.shape_db(f) - mid).collect()
}

/// Laptop defaults to Laptop, every room setup defaults to Harman room, and Flat is always offered.
#[test]
fn scenario_defaults() {
    for (sc, want) in [
        (ScenarioKind::Laptop, HouseCurve::Laptop),
        (ScenarioKind::Stereo, HouseCurve::HarmanRoom),
        (ScenarioKind::StereoRoom, HouseCurve::HarmanRoom),
        (ScenarioKind::HomeTheater, HouseCurve::HarmanRoom),
    ] {
        assert_eq!(default_curve(sc), want, "{sc:?}");
        assert!(curves_for(sc).contains(&HouseCurve::Flat), "{sc:?}");
        let mut r = ReviewState::new();
        r.set_scenario(sc);
        // Only new Stereo sessions opt into evenly spaced room filters.
        assert_eq!(
            r.decisions().to_rules().bank_density.is_empty(),
            sc == ScenarioKind::Stereo,
            "{sc:?}"
        );
        assert_eq!(
            r.decisions().target,
            TargetPreset::from_curve(want),
            "{sc:?}"
        );
    }
}

/// Selecting a scenario on "What you're tuning" pre-selects its recommended target curve;
/// overriding it before clicking Next carries that curve into Measure and Review, and
/// Review solves ONLY that single curve (drawing its exact definition).
#[test]
fn scenario_preselects_recommended_curve_and_override_carries_into_measure_and_review() {
    let mut h = app(Laptop::new());
    click(&mut h, "New measurement", true);
    assert_eq!(h.state().screen(), Screen::Scenario);

    // Laptop pre-selects Laptop (recommended).
    assert_eq!(h.state().decisions().target, TargetPreset::Laptop);
    let rec_btn = h
        .get_all_by_label("Laptop (recommended)")
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .expect("Laptop (recommended) button");
    assert_eq!(
        rec_btn.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::True)
    );

    // Switching scenarios updates the selected target curve to each scenario's default.
    click(&mut h, "Stereo", false);
    assert_eq!(h.state().decisions().target, TargetPreset::HarmanRoom);
    assert!(has_button(&h, "Harman room (recommended)"));
    assert!(has_button(&h, "Flat"));
    assert!(has_button(&h, "B&K"));
    assert!(has_button(&h, "Gentle tilt"));
    assert!(!has_button(&h, "Car"));

    assert!(!has_button(&h, "Home theater"));

    click(&mut h, "Laptop", false);
    assert_eq!(h.state().decisions().target, TargetPreset::Laptop);
    assert!(has_button(&h, "Laptop (recommended)"));

    // Override to Flat up front on "What you're tuning".
    click_scrolled(&mut h, "Flat", true);
    assert_eq!(h.state().decisions().target, TargetPreset::Flat);

    // Proceed through Connect -> Level -> Measure.
    click(&mut h, "Next: Connect", true);
    h.state_mut().load_cal_bytes("8199999.txt", CAL.as_bytes());
    h.step();
    click(&mut h, "Next: Level", true);
    h.state_mut()
        .assume_level_reading(flatfield_app::safe_level::LevelReading {
            bands: vec![(50.0, 79.0), (1_000.0, 79.0), (16_000.0, 79.0)],
            calibrated: true,
        });
    click(&mut h, "Next: Measure", true);
    assert_eq!(h.state().screen(), Screen::Measure);

    let total = h.state().spot_count();
    for spot in 1..=total {
        if spot > 1 {
            click(&mut h, "Next spot", true);
        }
        click(&mut h, &format!("Measure spot {spot}"), true);
        step_until(&mut h, |s| !s.is_measuring());
        h.step();
    }
    while let Some(label) = h.state().close_mic_next() {
        click(
            &mut h,
            &format!("Measure {} speaker up close", label.to_lowercase()),
            true,
        );
        step_until(&mut h, |s| !s.is_measuring());
        h.step();
    }

    // Measure optimized directly against Flat.
    let view = h.state().loop_view_of(0).expect("spot 1 loop view");
    assert_eq!(
        view.solve.as_ref().map(|s| s.curve()),
        Some(HouseCurve::Flat),
        "Measure loop must optimize against the chosen Flat curve"
    );

    // Review shows Flat locked and verified, and solves ONLY Flat.
    click(&mut h, "Next: Review", true);
    assert_eq!(h.state().screen(), Screen::Review);
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    h.step();

    let shown = h.state().solved_review().expect("solved").clone();
    assert_eq!(shown.curve(), HouseCurve::Flat);
    assert!(
        h.query_by_label("Target: Flat — measured & verified")
            .is_some(),
        "Review must display the locked Flat target banner"
    );

    // Verify the drawn target curve matches Flat's horizontal definition point for point.
    let def = definition(HouseCurve::Flat, &shown.freqs);
    let i0 = shown
        .freqs
        .partition_point(|&f| f < flatfield_app::plot::NEARFIELD_F1_HZ);
    for (ci, sp) in shown.speaker_plots.iter().enumerate() {
        let reg = &shown.regions[ci];
        let c = &shown.primary.correction;
        let off = c.preamp_db + c.channels[ci].gain_db;
        let corr = c.response_db(ci, 48_000.0, &shown.freqs);
        assert_eq!(sp.target_curve.len(), shown.freqs.len() - i0);
        for (k, p) in sp.target_curve.iter().enumerate() {
            let i = i0 + k;
            assert!((p.y - reg.anchor_db - def[i]).abs() < 0.01);
            let want = sp.overall_measured[k].y + corr[i] - off;
            assert!((sp.predicted_curve[k].y - want).abs() < 0.01);
        }
    }
}

/// On "What you're tuning", the target curve selector lays out cleanly at both desktop
/// (1280px) and phone width (360px), shows each curve's description, and keeps a stable
/// page height when switching between curves.
#[test]
fn target_curve_selector_clean_and_height_stable_at_desktop_and_phone_widths() {
    for (w, hgt) in [(1280.0, 800.0), (360.0, 800.0)] {
        let mut h = app_sized(Laptop::new(), Vec2::new(w, hgt));
        click(&mut h, "New measurement", true);
        assert_eq!(h.state().screen(), Screen::Scenario);
        h.run_steps(2);

        let curves = curves_for(ScenarioKind::Laptop);
        let default = curves[0];
        let baseline = h
            .state()
            .page_content_rect()
            .expect("scenario page content rect");
        assert!(
            baseline.right() <= w + 0.5,
            "{w}x{hgt}: page overflows horizontally: {baseline:?}"
        );

        for &curve in &curves {
            let lbl = button_label(curve, default);
            click_scrolled(&mut h, &lbl, true);
            h.run_steps(2);
            assert!(
                h.query_by_label_contains(curve.sounds_like()).is_some(),
                "{w}x{hgt} {lbl}: sounds_like description must be visible"
            );
            let now = h
                .state()
                .page_content_rect()
                .expect("scenario page content rect");
            assert!(
                (now.height() - baseline.height()).abs() < 0.5,
                "{w}x{hgt} {lbl}: height changed from {:.1} to {:.1}",
                baseline.height(),
                now.height()
            );
            assert!(
                now.right() <= w + 0.5,
                "{w}x{hgt} {lbl}: page overflows horizontally: {now:?}"
            );
        }
    }
}

/// On Review, no other target curves can be switched in place, the measured target curve
/// is clearly shown as locked/verified, Advanced settings keep working (and Reset to
/// defaults preserves the measured curve), and clicking "Change target & re-measure"
/// returns to "What you're tuning" for a fresh measurement.
#[test]
fn review_locks_target_curve_and_change_target_returns_to_scenario() {
    let mut h = app(Laptop::new());
    review_solved_with_curve(&mut h, Some(HouseCurve::Flat));

    // Locked banner shown, no multi-curve switch buttons on Review.
    assert!(
        h.query_by_label("Target: Flat — measured & verified")
            .is_some()
    );
    assert!(
        h.query_by_label_contains(HouseCurve::Flat.sounds_like())
            .is_some()
    );
    for forbidden in [
        "Laptop (recommended)",
        "Laptop",
        "Flat",
        "Harman room",
        "B&K",
        "Gentle tilt",
    ] {
        assert!(
            !has_button(&h, forbidden),
            "Review must not show curve switching button {forbidden:?}"
        );
    }

    // Advanced settings help text still mentions selected sound, and Reset to defaults
    // keeps the locked Flat curve rather than reverting to Laptop.
    click_scrolled(&mut h, "Advanced settings ▶", true);
    let count = h
        .query_all_by_label_contains("on top of the selected sound")
        .count();
    assert!(
        count >= 2,
        "both Bass and Treble tilt help lines must mention the selected sound (found {count})"
    );
    h.get_all_by_label("Bass")
        .find(|n| n.accesskit_node().role() == egui::Role::Slider)
        .expect("Bass slider")
        .set_value_accesskit(2.0);
    h.step();
    h.step();
    click_scrolled(&mut h, "Reset to defaults", true);
    assert_eq!(
        h.state().decisions().target,
        TargetPreset::Flat,
        "Reset to defaults must keep the locked measured target curve"
    );

    // Click "Change target & re-measure": returns to "What you're tuning" with spots
    // cleared so a fresh measurement is required for any new curve.
    click_scrolled(&mut h, "Change target & re-measure", true);
    assert_eq!(h.state().screen(), Screen::Scenario);
    assert_eq!(
        h.state().measured_spots(),
        0,
        "Change target & re-measure must clear previous spots for a fresh measurement"
    );
    assert!(
        !h.state().step_unlocked(Screen::Review),
        "Review must be locked until the new target is measured"
    );
    // Curve buttons are unlocked again so the user can pick another curve.
    click_scrolled(&mut h, "Harman room", true);
    assert_eq!(h.state().decisions().target, TargetPreset::HarmanRoom);
}

/// Export writes files ONLY for the single empirically measured target curve across every
/// format (zero files for unmeasured curves), and re-saving over an existing folder
/// cleanly removes old Flatfield-written files while keeping user files intact.
#[test]
fn export_writes_only_single_measured_curve_and_cleans_up_on_resave() {
    let mut h = app(Laptop::new());
    review_solved_with_curve(&mut h, Some(HouseCurve::Flat));

    click(&mut h, "Next: Export", true);
    assert_eq!(h.state().screen(), Screen::Export);
    step_until(&mut h, |s| {
        s.solved_review()
            .is_some_and(|r| s.export_state().is_ready_for(r))
    });
    h.step();

    let tmp = std::env::temp_dir().join(format!("flatfield-single-curve-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    h.state_mut().export_state_mut().set_parent_folder(&tmp);
    h.state_mut().export_state_mut().set_name("Studio");
    h.step();

    click(&mut h, "Save all formats", true);
    step_until(&mut h, |s| !s.export_state().is_saving());
    h.step();

    let ex = h.state().export_state();
    assert!(ex.all_saved_cleanly());
    assert!(!ex.results().is_empty());

    let unmeasured_names = ["Laptop", "Harman room", "B&K", "Gentle tilt"];
    for res in ex.results() {
        let ok = res
            .outcome
            .as_ref()
            .unwrap_or_else(|e| panic!("{} refused: {e}", res.profile_id));
        assert!(!ok.written_files.is_empty(), "{}", res.profile_id);
        for f in &ok.written_files {
            assert!(f.exists(), "{}", f.display());
            let name = f.file_name().unwrap().to_string_lossy();
            assert!(
                name.contains("Flat sound"),
                "{}: expected only Flat sound files, got {name}",
                res.profile_id
            );
            for bad in unmeasured_names {
                assert!(
                    !name.contains(&format!("{bad} sound")),
                    "{}: unmeasured curve {bad} must never be exported ({name})",
                    res.profile_id
                );
            }
        }
        let ver = ok.verification.as_ref().expect("verified");
        assert!(ver.passed, "{}: {ver:?}", res.profile_id);
    }

    // EasyEffects folder has exactly the single measured curve preset (+ index.html).
    let root = tmp.join("Studio");
    let ee_dir = root.join("EasyEffects");
    let mut ee_files: Vec<String> = std::fs::read_dir(&ee_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    ee_files.sort();
    assert_eq!(ee_files, vec!["Studio – Flat sound.json", "index.html"]);

    // README describes ONLY the single measured curve.
    let readme = std::fs::read_to_string(root.join("README.md")).unwrap();
    assert!(readme.contains("## Target curve"), "{readme}");
    assert!(readme.contains("- **Flat**:"), "{readme}");
    assert!(
        !readme.contains("Switching later is just loading another"),
        "{readme}"
    );
    for bad in unmeasured_names {
        assert!(
            !readme.contains(&format!("- **{bad}**")),
            "README must not list unmeasured curve {bad}:\n{readme}"
        );
    }

    // Re-save cleanup check: plant a stale Flatfield-tracked file from a previous curve
    // (with matching SHA-256 of "{}") plus an unrelated user file; saving over the folder
    // removes the stale Flatfield file and preserves the user's file.
    let stale_rel = "EasyEffects/Studio – Laptop sound.json";
    std::fs::write(root.join(stale_rel), "{}").unwrap();
    let user_note = root.join("EasyEffects").join("my-notes.txt");
    std::fs::write(&user_note, "keep me").unwrap();
    let mut list = std::fs::read_to_string(root.join(".flatfield-files")).unwrap();
    list.push_str(&format!(
        "{}\t{stale_rel}\n",
        flatfield_app::export_step::content_hash(b"{}")
    ));
    std::fs::write(root.join(".flatfield-files"), list).unwrap();

    click(&mut h, "Save all formats", true);
    assert!(h.state().export_state().is_asking_to_overwrite());
    click_scrolled(&mut h, "Save over them", true);
    step_until(&mut h, |s| !s.export_state().is_saving());
    h.step();

    assert!(
        !root.join(stale_rel).exists(),
        "stale Flatfield file from previous export must be removed on re-save"
    );
    assert!(
        user_note.exists(),
        "user-added files in the export folder must be preserved on re-save"
    );
    assert!(ee_dir.join("Studio – Flat sound.json").exists());

    let _ = std::fs::remove_dir_all(&tmp);
}

/// Backward compatibility: opening existing saved sessions from disk loads them on Review
/// with their saved target curve locked (and legacy sessions with `{}` decisions default
/// cleanly to their scenario's recommended curve).
#[test]
fn opening_saved_session_loads_saved_target_curve_locked_on_review() {
    let dir = std::env::temp_dir().join(format!("flatfield-reopen-target-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 1. Legacy session fixture (`decisions.json` is `{}`): opens with Laptop locked.
    let legacy_path = dir.join("legacy.flatfield");
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/old_session_2spot.flatfield");
    std::fs::copy(&fixture, &legacy_path).unwrap();

    // 2. Session saved with an explicit non-default target curve (`HarmanRoom`):
    let mut custom_session = Session::open(&fixture).unwrap().session;
    let mut d = Decisions::for_scenario(ScenarioKind::Laptop);
    d.target = TargetPreset::HarmanRoom;
    custom_session.decisions = serde_json::to_value(&d).unwrap();
    let custom_path = dir.join("harman.flatfield");
    custom_session.save(&custom_path).unwrap();

    let sessions = dir.join("sessions");
    let recents = RecentSessions::at(dir.join("recent.json"));
    let mut h = Harness::builder()
        .with_size(Vec2::new(960.0, 700.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, Laptop::new(), true);
            a.set_session_store(Some(sessions), Some(recents));
            a
        });
    step_until(&mut h, |s| !s.devices_loading());

    // Open the custom-target session first.
    h.state_mut().open_session(&custom_path);
    assert_eq!(h.state().screen(), Screen::Review);
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    h.step();
    assert_eq!(h.state().decisions().target, TargetPreset::HarmanRoom);
    assert_eq!(
        h.state().solved_review().unwrap().curve(),
        HouseCurve::HarmanRoom
    );
    assert!(
        h.query_by_label("Target: Harman room — measured & verified")
            .is_some()
    );
    assert!(!has_button(&h, "Flat"));
    assert!(!has_button(&h, "Laptop (recommended)"));

    // Visiting "What you're tuning" on an opened session keeps the target locked.
    click(&mut h, "What you're tuning", false);
    assert_eq!(h.state().screen(), Screen::Scenario);
    let flat_btn = h
        .get_all_by_label("Flat")
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .expect("Flat button on Scenario");
    assert!(
        flat_btn.accesskit_node().is_disabled(),
        "target curve buttons must be locked for an already-measured session"
    );

    // Now open the legacy `{}` session: resets cleanly to Laptop default, locked on Review.
    h.state_mut().open_session(&legacy_path);
    assert_eq!(h.state().screen(), Screen::Review);
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    h.step();
    assert_eq!(h.state().decisions().target, TargetPreset::Laptop);
    assert_eq!(
        h.state().solved_review().unwrap().curve(),
        HouseCurve::Laptop
    );
    assert!(
        h.query_by_label("Target: Laptop — measured & verified")
            .is_some()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// An existing multichannel measurement can still be opened, solved and exported.
#[test]
fn saved_home_theater_opens_and_exports_all_channels() {
    let dir = std::env::temp_dir().join(format!("flatfield-reopen-kind-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("ht.flatfield");
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/old_session_2spot.flatfield");
    let mut session = Session::open(fixture).unwrap().session;
    session.manifest.scenario = ScenarioKind::HomeTheater;
    session.manifest.channel_layout.channels.push(ChannelSpec {
        index: 2,
        id: "center".into(),
        label: "Center".into(),
    });
    session.decisions = serde_json::json!({});
    // Reuse the recorded Left takes as a third channel with the same response.
    let center: Vec<_> = session
        .captures
        .iter()
        .filter(|capture| capture.entry.target_label == "Left")
        .cloned()
        .map(|mut capture| {
            capture.entry.target_label = "Center".into();
            capture.entry.file = capture.entry.file.replace("-left-", "-center-");
            capture.entry.channels_played = vec![2];
            capture
        })
        .collect();
    assert!(!center.is_empty());
    for capture in center {
        session.push_capture(capture);
    }
    session.save(&path).unwrap();

    let mut h = app(Laptop::new());
    h.state_mut().open_session(&path);
    assert_eq!(h.state().error_message(), None);
    assert_eq!(h.state().decisions().target, TargetPreset::HarmanRoom);
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    let names: Vec<_> = h
        .state()
        .solved_review()
        .unwrap()
        .primary
        .correction
        .channels
        .iter()
        .map(|channel| channel.name.clone())
        .collect();
    assert_eq!(names.len(), 3);
    assert!(names.iter().any(|name| name == "Center"));

    click(&mut h, "Next: Export", true);
    h.state_mut().export_state_mut().set_parent_folder(&dir);
    step_until(&mut h, |s| {
        s.solved_review()
            .is_some_and(|r| s.export_state().is_ready_for(r))
    });
    click(&mut h, "Save all formats", true);
    step_until(&mut h, |s| !s.export_state().is_saving());
    let exports = h.state().export_state();
    let pipewire = exports
        .results()
        .iter()
        .find(|result| result.profile_id == "pipewire")
        .unwrap();
    let saved = pipewire.outcome.as_ref().unwrap();
    assert!(saved.verification.as_ref().unwrap().passed);
    let profile = exports
        .profiles()
        .iter()
        .find(|profile| profile.id == "pipewire")
        .unwrap();
    let primary = std::slice::from_ref(saved.written_files.first().unwrap());
    let decoded =
        flatfield_export::read_back_response_db(profile, primary, &names, &[1_000.0]).unwrap();
    assert_eq!(decoded.len(), 3);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The owner's real laptop session (2026-12-03, three spots): solved for its target curve,
/// timed; low end reported and never boosted below. Reads `FLATFIELD_LAPTOP_SESSION`.
#[test]
#[ignore = "needs the owner's saved laptop session"]
fn real_laptop_session_every_curve() {
    let path = std::env::var("FLATFIELD_LAPTOP_SESSION").unwrap_or_else(|_| {
        format!(
            "{}/.local/share/flatfield/sessions/2026-12-03 16-10 Laptop.flatfield",
            std::env::var("HOME").unwrap()
        )
    });
    let mut h = app(Laptop::new());
    h.state_mut().open_session(&path);
    step_until(&mut h, |s| s.measured_spots() > 0 && !s.is_saving_session());
    click(&mut h, "Review", false);
    let t0 = Instant::now();
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    let took = t0.elapsed();
    let s = h.state().solved_review().unwrap();
    println!(
        "real laptop session: {} spots; {} on screen after {:.1} s",
        s.spot_count,
        s.curve().name(),
        took.as_secs_f64()
    );
    for (ci, reg) in s.regions.iter().enumerate() {
        let off = s.primary.correction.preamp_db + s.primary.correction.channels[ci].gain_db;
        let resp = s.primary.correction.response_db(ci, 48_000.0, &s.freqs);
        let mut worst = f64::NEG_INFINITY;
        for (i, &f) in s.freqs.iter().enumerate() {
            if f < reg.lf_cutoff_hz {
                worst = worst.max(resp[i] - off);
            }
        }
        println!(
            "{}: low end {:.0} Hz; largest correction below it {:+.2} dB",
            reg.name, reg.lf_cutoff_hz, worst
        );
        assert!(
            worst <= 0.1,
            "{}: boost {worst} dB below the low end",
            reg.name
        );
    }
}

/// One offscreen wgpu screenshot (never a window on screen) of Review at 1280x720.
#[test]
#[ignore = "writes a screenshot"]
fn review_curve_row_screenshot() {
    let backend = Laptop::new();
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 720.0))
        .with_render_cursor(false)
        .wgpu()
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, backend, true);
            a.set_countdown_s(0.2);
            a
        });
    step_until(&mut h, |s| !s.devices_loading());
    review_solved_with_curve(&mut h, None);
    h.run_steps(3);
    let out = std::path::PathBuf::from("/tmp/claude-1000/house-curves/review-1280x720.png");
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    h.render().expect("render review").save(&out).unwrap();
    println!("saved {}", out.display());
}
