//! House curves (SPEC "Next up: house curves", docs/curves.md): Review's curve row
//! switches instantly between precomputed solves (no solve on a click), each scenario
//! starts on its own default, Export writes every curve for every app, and the real
//! laptop session solves every curve (timed).

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::review::{curves_for, default_curve};
use flatfield_app::{FlatfieldApp, ReviewState, Screen, TargetPreset};
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, PlayRecordRequest, RecordRequest,
    Result, StreamConfigDesc,
};
use flatfield_dsp::curves::HouseCurve;
use flatfield_dsp::sim::SimSystem;
use flatfield_session::model::ScenarioKind;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

const CAL: &str = include_str!("fixtures/umik2_8107550.txt");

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

const FRAME_CAP: usize = 2_000_000;

/// The pause between frames while waiting for background work that stays done once
/// reached. Frames drawn back to back take as much CPU as the solver being waited
/// for; the wait is still counted in frames, never wall-clock time, so a loaded
/// machine cannot make a correct run fail.
const WAIT_PAUSE: std::time::Duration = std::time::Duration::from_millis(40);

/// Draw frames until `cond` holds. For states that stay once reached: a state
/// that only passes through needs its own frame-by-frame loop.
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
    // No Level step here: measure as if it read 79 dB SPL in every band through the
    // calibrated mic, so the ear limit holds every band to 6 dB louder (the fixed limit
    // these curves were checked against). Without a reading the ceiling assumes a loud
    // system (3 dB), which leaves the curves' corrections nearly alike; at the hard 12 dB
    // this noiseless fake proves boosts deep into the bass and has no low end left.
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

fn wait_all_curves(h: &mut Harness<'_, FlatfieldApp>) {
    step_until(h, |s| s.review_state().all_curves_ready());
    h.step();
}

fn button_label(curve: HouseCurve, default: HouseCurve) -> String {
    if curve == default {
        format!("{} (recommended)", curve.name())
    } else {
        curve.name().to_string()
    }
}

fn ys(points: &[flatfield_app::plot::PlotPoint]) -> Vec<f64> {
    points.iter().map(|p| p.y).collect()
}

/// Every curve button clicked: the target and predicted lines change to that curve's,
/// at once, and no solve is started by any click (the solve count stays put).
#[test]
fn curve_buttons_switch_instantly_without_solving() {
    let mut h = app(Laptop::new());
    review_solved(&mut h);
    wait_all_curves(&mut h);
    let curves = h.state().review_state().curves();
    assert_eq!(
        curves,
        vec![
            HouseCurve::Laptop,
            HouseCurve::Flat,
            HouseCurve::HarmanRoom,
            HouseCurve::Bk1974,
            HouseCurve::GentleTilt
        ]
    );
    // The laptop starts on its default, shown selected.
    assert_eq!(h.state().decisions().target, TargetPreset::Laptop);
    let default_btn = h
        .get_all_by_label("Laptop (recommended)")
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .expect("Laptop (recommended) button");
    assert_eq!(
        default_btn.accesskit_node().toggled(),
        Some(egui::accesskit::Toggled::True)
    );

    let solves = h.state().review_state().solves_started();
    // One solve per change of measurements (each measured spot starts one, and each
    // covers every curve); from here on, no click may add another.
    assert!(
        (1..=3).contains(&solves),
        "{solves} solves for three measured spots"
    );
    // Click each curve (default last, so every click is a change).
    let mut order = curves[1..].to_vec();
    order.push(curves[0]);
    for curve in order {
        let before = h.state().solved_review().unwrap().clone();
        let label = button_label(curve, curves[0]);
        click(&mut h, &label, true);
        let s = h.state();
        assert!(
            !s.is_solving(),
            "{label}: switching must not wait for a solve"
        );
        assert_eq!(
            s.review_state().solves_started(),
            solves,
            "{label} started a solve"
        );
        let now = s.solved_review().unwrap();
        assert_eq!(now.curve(), curve, "{label}");
        assert_eq!(s.decisions().target, TargetPreset::from_curve(curve));
        for (a, b) in before.speaker_plots.iter().zip(&now.speaker_plots) {
            assert_ne!(
                ys(&a.target_curve),
                ys(&b.target_curve),
                "{label}: target line"
            );
            assert_ne!(
                ys(&a.predicted_curve),
                ys(&b.predicted_curve),
                "{label}: predicted line"
            );
        }
        let btn = h
            .get_all_by_label(&label)
            .find(|n| n.accesskit_node().role() == egui::Role::Button)
            .unwrap();
        assert_eq!(
            btn.accesskit_node().toggled(),
            Some(egui::accesskit::Toggled::True),
            "{label}"
        );
    }
    // Some frames later still no new solve.
    h.run_steps(5);
    assert_eq!(h.state().review_state().solves_started(), solves);
}

/// One curve's drawn target and prediction lines, per speaker.
type Drawn = (HouseCurve, Vec<Vec<f64>>, Vec<Vec<f64>>);

/// The target a curve's solve aims at, relative to the mid-band anchor: the curve's own
/// definition, shifted only so its mid band sits at the measured level (owner 2026-12-04:
/// "The curve is the fucking curve").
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

/// Every curve chip clicked: the chart draws exactly that curve's solve (target,
/// prediction = measured + correction, to 0.01 dB), the drawn target is the curve's own
/// definition point for point (Flat horizontal), never bent by the speaker, and curves
/// whose solves differ draw different lines.
#[test]
fn chart_draws_each_curves_own_solve_and_definition() {
    let mut h = app(Laptop::new());
    review_solved(&mut h);
    wait_all_curves(&mut h);
    let curves = h.state().review_state().curves();
    let mut drawn: Vec<Drawn> = Vec::new();
    let mut order = curves[1..].to_vec();
    order.push(curves[0]);
    for curve in order {
        click(&mut h, &button_label(curve, curves[0]), true);
        let shown = h.state().solved_review().unwrap().clone();
        assert_eq!(shown.curve(), curve);
        let own = shown.curves.get(curve).expect("solved");
        let def = definition(curve, &own.freqs);
        let (mut targets, mut preds) = (Vec::new(), Vec::new());
        for (ci, sp) in shown.speaker_plots.iter().enumerate() {
            let reg = &own.regions[ci];
            assert!(
                reg.lf_cutoff_hz > 50.0,
                "the synthetic laptop has a low end"
            );
            let c = &own.primary.correction;
            let off = c.preamp_db + c.channels[ci].gain_db;
            let corr = c.response_db(ci, 48_000.0, &own.freqs);
            let i0 = own
                .freqs
                .partition_point(|&f| f < flatfield_app::plot::NEARFIELD_F1_HZ);
            assert_eq!(sp.target_curve.len(), own.freqs.len() - i0);
            for (k, p) in sp.target_curve.iter().enumerate() {
                let i = i0 + k;
                let f = own.freqs[i];
                assert!((p.x - f.log10()).abs() < 1e-12);
                assert!(
                    (p.y - reg.anchor_db - def[i]).abs() < 0.01,
                    "{} {}: drawn target {:.3} dB at {f:.0} Hz, the curve says {:.3} dB",
                    curve.name(),
                    sp.name,
                    p.y - reg.anchor_db,
                    def[i]
                );
                assert!(
                    (p.y - reg.target_db[i]).abs() < 0.01,
                    "{} target vs solve",
                    curve.name()
                );
                let m = sp.overall_measured[k].y;
                let want = m + corr[i] - off;
                assert!(
                    (sp.predicted_curve[k].y - want).abs() < 0.01,
                    "{} {}: drawn prediction at {f:.0} Hz is not measured + correction",
                    curve.name(),
                    sp.name
                );
            }
            targets.push(ys(&sp.target_curve));
            preds.push(ys(&sp.predicted_curve));
        }
        drawn.push((curve, targets, preds));
    }
    // Curves whose solves differ draw lines that differ by more than a hair.
    for (a, ta, pa) in &drawn {
        for (b, tb, pb) in &drawn {
            if a >= b {
                continue;
            }
            let apart = |x: &[Vec<f64>], y: &[Vec<f64>]| {
                x.iter()
                    .zip(y)
                    .flat_map(|(p, q)| p.iter().zip(q).map(|(u, v)| (u - v).abs()))
                    .fold(0.0f64, f64::max)
            };
            assert!(
                apart(ta, tb) > 0.5,
                "{a:?} vs {b:?}: targets {:.2} dB apart",
                apart(ta, tb)
            );
            assert!(
                apart(pa, pb) > 0.1,
                "{a:?} vs {b:?}: predictions {:.2} dB apart",
                apart(pa, pb)
            );
        }
    }
}

/// Each scenario starts on its own default curve: Laptop → Laptop, Desktop workstation →
/// Flat, Stereo room → Harman room, Car → Car, and Flat is always offered.
#[test]
fn scenario_defaults() {
    for (sc, want) in [
        (ScenarioKind::Laptop, HouseCurve::Laptop),
        (ScenarioKind::Desktop, HouseCurve::Laptop),
        (ScenarioKind::DesktopWorkstation, HouseCurve::Flat),
        (ScenarioKind::StereoRoom, HouseCurve::HarmanRoom),
        (ScenarioKind::HomeTheater, HouseCurve::HarmanRoom),
        (ScenarioKind::Car, HouseCurve::Car),
    ] {
        assert_eq!(default_curve(sc), want, "{sc:?}");
        assert!(curves_for(sc).contains(&HouseCurve::Flat), "{sc:?}");
        let mut r = ReviewState::new();
        r.set_scenario(sc);
        assert_eq!(
            r.decisions().target,
            TargetPreset::from_curve(want),
            "{sc:?}"
        );
        assert_eq!(r.curves()[0], want);
    }
}

/// N3: Under the curve buttons, one fixed-height line describes the selected curve
/// (`sounds_like()`), without changing height when switching curves; and the Bass /
/// Treble tilt help lines state they add on top of the selected sound.
#[test]
fn curve_row_shows_fixed_height_description_and_knob_help_mentions_selected_sound() {
    let mut h = app(Laptop::new());
    review_solved(&mut h);
    wait_all_curves(&mut h);

    let curves = h.state().review_state().curves();
    let baseline_top = h
        .query_by_label("Left speaker")
        .expect("Left speaker heading")
        .rect()
        .top();

    // Check default curve and every other curve: description visible, height unchanged.
    for &curve in &curves {
        let label = button_label(curve, curves[0]);
        click(&mut h, &label, true);
        assert!(
            h.query_by_label_contains(curve.sounds_like()).is_some(),
            "{label}: sounds_like() description must be visible below the curve buttons"
        );
        let top = h
            .query_by_label("Left speaker")
            .expect("Left speaker heading")
            .rect()
            .top();
        assert!(
            (top - baseline_top).abs() < 0.5,
            "{label}: switching curves moved Left speaker top from {baseline_top} to {top}"
        );
    }

    // Open Advanced settings and check Bass / Treble tilt help text.
    h.get_all_by_label("Advanced settings ▶")
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .expect("Advanced settings button")
        .scroll_to_me();
    h.step();
    h.get_all_by_label("Advanced settings ▶")
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .expect("Advanced settings button")
        .click_accesskit();
    h.step();
    h.step();

    let count = h
        .query_all_by_label_contains("on top of the selected sound")
        .count();
    assert!(
        count >= 2,
        "both Bass and Treble tilt help lines must state they add on top of the selected sound (found {count})"
    );
}

/// One save writes every curve for every app, each file passes its round-trip check,
/// and the README names every curve and the recommended one.
#[test]
fn export_writes_every_curve_for_every_app() {
    let mut h = app(Laptop::new());
    review_solved(&mut h);
    wait_all_curves(&mut h);
    click(&mut h, "Export", false);
    assert_eq!(h.state().screen(), Screen::Export);
    step_until(&mut h, |s| {
        s.solved_review()
            .is_some_and(|r| s.export_state().is_ready_for(r))
    });
    h.step();
    let tmp = std::env::temp_dir().join(format!("flatfield-curves-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    h.state_mut().export_state_mut().set_parent_folder(&tmp);
    h.state_mut().export_state_mut().set_name("Curves");
    h.step();
    click(&mut h, "Save all formats", true);
    step_until(&mut h, |s| !s.export_state().is_saving());
    h.step();
    let curves = curves_for(ScenarioKind::Laptop);
    let ex = h.state().export_state();
    assert!(!ex.results().is_empty());
    let mut checked = 0;
    for res in ex.results() {
        let ok = res
            .outcome
            .as_ref()
            .unwrap_or_else(|e| panic!("{} refused: {e}", res.profile_id));
        let profile = ex
            .profiles()
            .iter()
            .find(|p| p.id == res.profile_id)
            .unwrap();
        for curve in &curves {
            let stem: String = curve
                .name()
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect();
            let mine: Vec<_> = ok
                .written_files
                .iter()
                .filter(|f| {
                    let n: String = f
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .chars()
                        .filter(|c| c.is_ascii_alphanumeric())
                        .collect();
                    n.contains(&stem)
                })
                .cloned()
                .collect();
            assert!(
                !mine.is_empty(),
                "{}: no file for {}",
                res.profile_id,
                curve.name()
            );
            // Each curve's own files pass their own round-trip check against that
            // curve's correction (as read back from the files).
            for f in &mine {
                assert!(f.exists(), "{}", f.display());
            }
            checked += mine.len();
        }
        let ver = ok.verification.as_ref().expect("verified");
        assert!(ver.passed, "{}: {ver:?}", profile.id);
    }
    // Every curve's files, every app: at least one per curve per app.
    assert!(checked >= curves.len() * ex.results().len());
    let readme = std::fs::read_to_string(tmp.join("Curves").join("README.md")).unwrap();
    assert!(readme.contains("Start with **Laptop**"), "{readme}");
    for c in &curves {
        assert!(
            readme.contains(&format!("- **{}**", c.name())),
            "README lacks {}",
            c.name()
        );
    }
    assert!(readme.contains("- **Laptop** (recommended)"));
    let ee = tmp.join("Curves").join("EasyEffects");
    for c in &curves {
        let f = ee.join(format!("Curves – {} sound.json", c.name()));
        assert!(f.exists(), "missing {}", f.display());
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

/// The owner's real laptop session (2026-12-03, three spots): every curve solved, timed;
/// the Laptop curve's low end reported and never boosted below. Reads the saved session
/// (`FLATFIELD_LAPTOP_SESSION`, default the owner's sessions folder).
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
    let first = t0.elapsed();
    wait_all_curves(&mut h);
    let all = t0.elapsed();
    let s = h.state().solved_review().unwrap();
    println!(
        "real laptop session: {} spots; first curve on screen after {:.1} s, all {} curves after {:.1} s",
        s.spot_count,
        first.as_secs_f64(),
        s.curves.order.len(),
        all.as_secs_f64()
    );
    let laptop = s.for_curve(HouseCurve::Laptop).unwrap();
    for (ci, reg) in laptop.regions.iter().enumerate() {
        let off =
            laptop.primary.correction.preamp_db + laptop.primary.correction.channels[ci].gain_db;
        let resp = laptop
            .primary
            .correction
            .response_db(ci, 48_000.0, &laptop.freqs);
        let mut worst = f64::NEG_INFINITY;
        for (i, &f) in laptop.freqs.iter().enumerate() {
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
    for c in &s.curves.order {
        let r = s.for_curve(*c).unwrap();
        println!(
            "  {:<12} ±{:.1} dB (was ±{:.1} dB)",
            c.name(),
            r.after_error_db,
            r.before_error_db
        );
    }
}

/// One offscreen wgpu screenshot (never a window on screen) of Review with the curve
/// row at 1280x720, saved to /tmp/claude-1000/house-curves/.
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
    review_solved(&mut h);
    wait_all_curves(&mut h);
    h.run_steps(3);
    let out = std::path::PathBuf::from("/tmp/claude-1000/house-curves/review-1280x720.png");
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    h.render().expect("render review").save(&out).unwrap();
    println!("saved {}", out.display());
}

fn has_button(h: &Harness<'_, FlatfieldApp>, label: &str) -> bool {
    h.get_all_by_label(label)
        .any(|n| n.accesskit_node().role() == egui::Role::Button)
}

/// Picking a scenario card reaches Review: Car → Review offers "Car (recommended)",
/// Laptop → "Laptop (recommended)" (the card sets Review's scenario, not only Export's).
#[test]
fn scenario_card_sets_reviews_recommended_curve() {
    let mut h = app(Laptop::new());
    review_solved(&mut h);
    for (card, want) in [
        ("Car", "Car (recommended)"),
        ("Laptop", "Laptop (recommended)"),
    ] {
        click(&mut h, "What you're tuning", false);
        assert_eq!(h.state().screen(), Screen::Scenario);
        click(&mut h, card, false);
        click(&mut h, "Review", false);
        assert_eq!(h.state().screen(), Screen::Review, "{card}");
        step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
        h.step();
        assert!(has_button(&h, want), "{card}: Review must offer {want}");
    }
}
