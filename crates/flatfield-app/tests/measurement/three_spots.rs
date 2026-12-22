//! The laptop's three listening spots (owner 2026-12-02: "Yes add a center of
//! head spot to make it three please"): a new measurement covers exactly three
//! spots — your left ear, your right ear, the middle of your head — with the
//! ears weighing most in the solve, and autosaves them; a session saved by an
//! older app with eight laptop spots still opens, shows all of its own spots
//! on Review and solves.

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::{FlatfieldApp, Screen, SpotMeasurement};
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, PlayRecordRequest, RecordRequest,
    Result, StreamConfigDesc,
};
use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::sim::SimSystem;
use flatfield_dsp::sweep::{Sweep, SweepParams};
use flatfield_dsp::timing::{RefParams, StimulusPlan};
use flatfield_session::{
    CaptureEntry, ChannelLayout, Manifest, ScenarioKind, Session, SessionCapture, SpotSpec,
    StimulusParams, work_dir_for,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const CAL: &str = include_str!("../fixtures/umik2_8199999.txt");

/// This laptop's devices with fake audio behind them, as in `sessions.rs`.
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
                // As loud at the mic as the Level fake above, like the app's own laptop.
                let y = sys.run(played, 48_000);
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
        "flatfield-three-spots-{name}-{}-{}",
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
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, backend, true);
            a.set_countdown_s(0.0);
            a.set_session_store(Some(sessions_dir), None);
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
    h.step();
}

fn measure_current_spot(h: &mut Harness<'_, FlatfieldApp>) {
    let label = format!("Measure spot {}", h.state().current_spot() + 1);
    click(h, &label, true);
    step_until(h, |s| !s.is_measuring());
    h.step();
    assert_eq!(h.state().error_message(), None);
}

/// The measured spots of the harness's app state, as `build_channel_measurements`
/// takes them.
fn measured(h: &Harness<'_, FlatfieldApp>) -> Vec<Option<SpotMeasurement>> {
    (0..h.state().spot_count())
        .map(|i| h.state().spot_measurement(i).cloned())
        .collect()
}

/// The spots the solve reads for one speaker: its position count and weights.
fn solve_input(h: &Harness<'_, FlatfieldApp>, speaker: &str) -> (usize, Vec<f64>) {
    let ch = flatfield_app::review::build_channel_measurements(
        &measured(h),
        h.state().spot_weights(),
        None,
    )
    .into_iter()
    .find(|c| c.name == speaker)
    .unwrap_or_else(|| panic!("no {speaker} channel in the solve input"));
    (ch.positions.len(), ch.weights)
}

/// The laptop spot list an older app stored: eight spots, four around each
/// ear, every one weighing 1.0 (before ears were made to dominate).
fn old_laptop_spots() -> Vec<SpotSpec> {
    const OLD: [(&str, &str, f32, f32); 8] = [
        ("left", "", 0.0, 0.0),
        ("left", ", 10 cm forward", 0.0, 10.0),
        ("left", ", 10 cm back", 0.0, -10.0),
        ("left", ", 10 cm out to the side", 10.0, 0.0),
        ("right", "", 0.0, 0.0),
        ("right", ", 10 cm forward", 0.0, 10.0),
        ("right", ", 10 cm back", 0.0, -10.0),
        ("right", ", 10 cm out to the side", 10.0, 0.0),
    ];
    OLD.iter()
        .enumerate()
        .map(|(i, &(side, offset, out_cm, forward_cm))| SpotSpec {
            index: i + 1,
            label: format!("mic at your {side} ear{offset}"),
            seat: None,
            weight: 1.0,
            offset_cm: Some([out_cm, forward_cm, 0.0]),
        })
        .collect()
}

/// Build and save a synthetic laptop session with the given manifest spots and
/// real analyzable sweep recordings at every one of them.
fn session_with_spots(path: &Path, spots: Vec<SpotSpec>) {
    let fs = 48_000.0;
    let sr = 48_000u32;
    let mut sweep_params = SweepParams::laptop(fs);
    sweep_params.amplitude = 0.28;
    let sweep = Sweep::new(sweep_params);
    let mut ref_params = RefParams::default_at(fs);
    ref_params.amplitude = 0.28;
    let reference = ref_params.signal();
    let plan = StimulusPlan::new(1, 0, 0, &sweep, &ref_params, 1.5);
    let stimulus_vec = plan.render(&sweep, &reference).into_iter().next().unwrap();
    let pre_roll = (sr / 4) as usize;
    let post_tail = sr as usize;
    let mut played = vec![0.0; pre_roll + stimulus_vec.len() + post_tail];
    played[pre_roll..pre_roll + stimulus_vec.len()].copy_from_slice(&stimulus_vec);
    let stim = StimulusParams::standard(sweep_params, ref_params, 1.5, -11.0, -10.0);

    let n_spots = spots.len();
    let mut manifest = Manifest::new(ScenarioKind::Laptop, ChannelLayout::stereo());
    manifest.spots = spots;
    let mut session = Session::new(manifest);

    // A few distinct simulated takes, varied per spot so every spot's curves
    // differ, reused across takes like the session-file checks do.
    let base_takes: Vec<Vec<f32>> = (0..6u64)
        .map(|seed| {
            let mut sys = SimSystem::laptop(fs);
            sys.seed = 700 + seed;
            sys.run(&played, 0).into_iter().map(|v| v as f32).collect()
        })
        .collect();
    for spot in 1..=n_spots {
        for (t_idx, (label, chans)) in [("Left", vec![0]), ("Right", vec![1])]
            .into_iter()
            .enumerate()
        {
            for take in 1..=3usize {
                let template = &base_takes[(spot + t_idx + take) % base_takes.len()];
                let mut entry = CaptureEntry::sweep(spot, label, chans.clone(), take, sr, stim);
                entry.playback_start_sample = pre_roll;
                session.push_capture(SessionCapture::new(entry, template.clone()));
            }
        }
    }
    session.save(path).expect("save the session");
}

/// A session as an older app saved it: eight laptop spots in the manifest with
/// their own labels and weights, and a real analyzable sweep recording at every
/// one of them (two channels, three takes each).
fn eight_spot_laptop_session(path: &Path) {
    session_with_spots(path, old_laptop_spots());
}

/// A new measurement covers exactly three spots — left ear, right ear, the
/// middle of the head — says so on screen, weighs the ears first in the solve,
/// and autosaves all three with their labels and weights.
#[test]
fn new_session_measures_three_spots_and_autosaves_three() {
    let dir = test_dir("three");
    let mut h = app(Laptop::new(), &dir);
    to_measure(&mut h);
    assert_eq!(h.state().spot_count(), 3, "the laptop measures three spots");
    assert!(
        h.query_by_label("Spot 1 of 3 — Mic at your left ear")
            .is_some()
    );

    measure_current_spot(&mut h);
    click(&mut h, "Next spot", true);
    assert!(
        h.query_by_label("Spot 2 of 3 — Mic at your right ear")
            .is_some()
    );
    measure_current_spot(&mut h);
    click(&mut h, "Next spot", true);
    assert!(
        h.query_by_label("Spot 3 of 3 — Mic where the middle of your head is, facing the screen")
            .is_some()
    );
    measure_current_spot(&mut h);
    assert_eq!(h.state().measured_spots(), 3, "three, no more");

    // Ears first: each ear weighs twice the centre spot in the solve input.
    let (n, weights) = solve_input(&h, "Left");
    assert_eq!(n, 3);
    assert_eq!(weights, vec![1.0, 1.0, 0.5], "ears 1.0, centre 0.5");

    // The autosave carries the three spots with their own words and weights.
    let path = h
        .state()
        .active_session_path()
        .expect("autosave path")
        .to_path_buf();
    assert!(work_dir_for(&path).is_dir(), "autosave work dir");
    let opened = Session::open(&path).expect("autosave opens");
    let m = &opened.session.manifest;
    assert_eq!(m.spots.len(), 3, "three spots in the manifest");
    assert_eq!(m.spots[0].label, "mic at your left ear");
    assert_eq!(m.spots[1].label, "mic at your right ear");
    assert_eq!(
        m.spots[2].label,
        "mic where the middle of your head is, facing the screen"
    );
    let weights: Vec<f64> = m.spots.iter().map(|s| s.weight).collect();
    assert_eq!(weights, vec![1.0, 1.0, 0.5]);
    let filed: Vec<usize> = {
        let mut v: Vec<usize> = opened
            .session
            .captures
            .iter()
            .filter_map(|c| c.entry.spot_index)
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    };
    assert_eq!(filed, vec![1, 2, 3], "captures under spots 1 to 3");

    // Review solves over the three spots.
    click(&mut h, "Review", false);
    assert_eq!(h.state().screen(), Screen::Review);
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    let solved = h.state().solved_review().expect("solved");
    assert_eq!(solved.spot_count, 3);
    assert!(
        solved.summary_sentence.contains("3 spots"),
        "summary says three spots: {}",
        solved.summary_sentence
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A session saved by an older app, with the old eight laptop spots, opens with
/// all of its own spots, shows them on Review, and solves.
#[test]
fn old_eight_spot_session_opens_shows_its_spots_and_solves() {
    let dir = test_dir("old");
    let path = dir.join("2026-12-02 20-52 Laptop.flatfield");
    eight_spot_laptop_session(&path);

    let mut h = app(Laptop::new(), &dir);
    h.state_mut().open_session(&path);
    settle_files(&mut h);
    assert_eq!(h.state().screen(), Screen::Review);
    assert_eq!(h.state().error_message(), None);
    assert_eq!(h.state().spot_count(), 8, "its own eight spots");
    assert_eq!(h.state().measured_spots(), 8, "every one measured");

    // The session still carries its own stored spots and weights.
    let opened = Session::open(&path).expect("reopen");
    let m = &opened.session.manifest;
    assert_eq!(m.spots.len(), 8);
    assert_eq!(m.spots[0].label, "mic at your left ear");
    assert_eq!(m.spots[4].label, "mic at your right ear");
    assert_eq!(
        m.spots[7].label,
        "mic at your right ear, 10 cm out to the side"
    );
    assert!(
        m.spots.iter().all(|s| s.weight == 1.0),
        "the weights it was saved with"
    );

    // Review shows and solves all eight with the legacy 8-spot weights.
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    let solved = h.state().solved_review().expect("solved");
    assert_eq!(solved.spot_count, 8);
    assert!(
        solved.summary_sentence.contains("8 spots"),
        "summary says eight spots: {}",
        solved.summary_sentence
    );
    let want_weights = vec![1.0, 0.25, 0.25, 0.25, 1.0, 0.25, 0.25, 0.25];
    let (n, weights) = solve_input(&h, "Left");
    assert_eq!(n, 8, "every stored spot is in the solve input");
    assert_eq!(
        weights, want_weights,
        "legacy 8-spot session solves with its own weights (ears 1.0, six nearby 0.25)"
    );
    let weight_sum: f64 = want_weights.iter().sum();
    let want_norm: Vec<f64> = want_weights.iter().map(|w| w / weight_sum).collect();
    for (got, want) in solved.regions[0].position_weights.iter().zip(&want_norm) {
        assert!(
            (got - want).abs() < 1e-12,
            "solved region position_weights {:?}, want {:?}",
            solved.regions[0].position_weights,
            want_norm
        );
    }

    // Measure shows the legacy 8-spot wording and diagram (including nearby spots).
    click(&mut h, "Measure", false);
    assert_eq!(h.state().screen(), Screen::Measure);
    assert!(
        h.query_by_label("Spot 1 of 8 — Mic at your left ear")
            .is_some(),
        "spot 1 shows its legacy label"
    );
    click(&mut h, "Spot 2", true);
    h.step();
    assert!(
        h.query_by_label("Spot 2 of 8 — Mic at your left ear, 10 cm forward")
            .is_some(),
        "spot 2 shows its legacy nearby label"
    );
    click(&mut h, "Spot 8", true);
    h.step();
    assert!(
        h.query_by_label("Spot 8 of 8 — Mic at your right ear, 10 cm out to the side")
            .is_some(),
        "spot 8 shows its legacy nearby label"
    );

    // Starting a new measurement afterwards restores the current 3-spot table.
    h.state_mut().start_new_measurement();
    h.step();
    assert_eq!(h.state().spot_count(), 3);
    assert_eq!(h.state().spot_weights(), &[1.0, 1.0, 0.5]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A saved session whose manifest spot labels match neither the current 3-spot
/// table nor the legacy 8-spot table gets weight 1.0 for every spot and shows
/// its stored labels.
#[test]
fn unmatched_session_uses_unit_weights_and_stored_labels() {
    let dir = test_dir("unmatched");
    let path = dir.join("2026-12-02 21-00 Custom.flatfield");
    let custom_spots = vec![
        SpotSpec {
            index: 1,
            label: "mic at the desk left".to_string(),
            seat: None,
            weight: 0.7,
            offset_cm: None,
        },
        SpotSpec {
            index: 2,
            label: "mic at the desk right".to_string(),
            seat: None,
            weight: 0.3,
            offset_cm: None,
        },
    ];
    session_with_spots(&path, custom_spots);

    let mut h = app(Laptop::new(), &dir);
    h.state_mut().open_session(&path);
    settle_files(&mut h);
    assert_eq!(h.state().screen(), Screen::Review);
    assert_eq!(h.state().spot_count(), 2);
    assert_eq!(h.state().spot_weights(), &[1.0, 1.0]);

    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    let solved = h.state().solved_review().expect("solved");
    assert_eq!(solved.spot_count, 2);
    let (n, weights) = solve_input(&h, "Left");
    assert_eq!(n, 2);
    assert_eq!(weights, vec![1.0, 1.0]);
    for &w in &solved.regions[0].position_weights {
        assert!((w - 0.5).abs() < 1e-12, "equal unit weights, got {w}");
    }

    click(&mut h, "Measure", false);
    assert_eq!(h.state().screen(), Screen::Measure);
    assert!(
        h.query_by_label("Spot 1 of 2 — Mic at the desk left")
            .is_some(),
        "Measure shows the session's stored spot label"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Owner report 2026-12-03: Export showed "Not saved: EasyEffects Output Preset
/// (Linux) supports at most 30 filters per channel, but channel \"Right\" has
/// 32". A saved three-spot laptop session, opened and solved as the app does it,
/// with the Right speaker quieter than the Left, saves under every shipped
/// profile, also when a fit uses every filter the profile allows.
#[test]
fn saved_laptop_session_with_a_level_trim_saves_under_every_shipped_profile() {
    let dir = test_dir("export-all");
    let path = dir.join("2026-12-03 16-10 Laptop.flatfield");
    let spots = [
        ("mic at your left ear", 1.0),
        ("mic at your right ear", 1.0),
        (
            "mic where the middle of your head is, facing the screen",
            0.5,
        ),
    ]
    .iter()
    .enumerate()
    .map(|(i, &(label, weight))| SpotSpec {
        index: i + 1,
        label: label.to_string(),
        seat: None,
        weight,
        offset_cm: None,
    })
    .collect();
    session_with_spots(&path, spots);

    let mut h = app(Laptop::new(), &dir);
    h.state_mut().open_session(&path);
    settle_files(&mut h);
    assert_eq!(h.state().error_message(), None);
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    let solved = h.state().solved_review().expect("solved");
    assert_eq!(solved.primary.correction.channels.len(), 2, "stereo");

    click(&mut h, "Export", false);
    assert_eq!(h.state().screen(), Screen::Export);
    step_until(&mut h, |s| {
        s.solved_review()
            .is_some_and(|v| s.export_state().is_ready_for(v))
    });
    // Right quieter than Left, as in the owner's session.
    h.state_mut()
        .export_state_mut()
        .set_level_difference_db(-6.0);
    h.state_mut().export_state_mut().set_parent_folder(&dir);
    h.state_mut().export_state_mut().set_name("All formats");
    h.step();
    click(&mut h, "Save all formats", true);
    step_until(&mut h, |s| !s.export_state().is_saving());
    h.step();

    let results = h.state().export_state().results();
    let refused: Vec<String> = results
        .iter()
        .filter_map(|r| {
            let why = r.outcome.as_ref().err()?;
            Some(format!("{}: {why}", r.profile_id))
        })
        .collect();
    assert!(refused.is_empty(), "not saved: {refused:#?}");
    for profile in flatfield_export::builtin_profiles() {
        let saved = results
            .iter()
            .find(|r| r.profile_id == profile.id)
            .unwrap_or_else(|| panic!("{} was not exported", profile.id));
        let ok = saved.outcome.as_ref().expect("saved");
        assert!(!ok.written_files.is_empty(), "{}", profile.id);
        for file in &ok.written_files {
            assert!(file.is_file(), "missing {}", file.display());
        }
        let check = ok.verification.as_ref().expect("checked");
        assert!(check.passed, "{}: {check:?}", profile.id);
    }

    // The optimizer may use every filter a profile allows on a speaker (the
    // owner's Right speaker had them all, after Refine; this synthetic one needs
    // fewer). So each app's own fit, filled to its limit and with the same level
    // difference, must save too.
    for profile in flatfield_export::builtin_profiles() {
        let mut corr = h
            .state()
            .export_state()
            .realization(&profile.id)
            .unwrap_or_else(|| panic!("{} was not fitted", profile.id))
            .correction
            .clone();
        let max = profile.constraints.max_filters;
        let filler = |used: usize| {
            (used..max).map(|i| FilterSpec::Peaking {
                f0: 200.0 + 100.0 * i as f64,
                q: 2.0,
                gain_db: -0.1,
            })
        };
        if profile.constraints.per_channel {
            for ci in 0..corr.channels.len() {
                let used = corr.filters_for(ci).len();
                corr.channels[ci].filters.extend(filler(used));
            }
        } else {
            let used = corr.shared.len();
            corr.shared.extend(filler(used));
        }
        if profile.takes_one_eq_only() {
            // Saved as one EQ, so it carries no level difference.
            corr = flatfield_app::review::one_eq_for_save(&corr, None);
        } else {
            corr.channels[1].gain_db -= 6.0;
        }
        flatfield_export::export(&corr, &profile, &dir.join(&profile.id))
            .unwrap_or_else(|e| panic!("{} with a full filter bank: {e}", profile.id));
    }
    let _ = std::fs::remove_dir_all(&dir);
}
