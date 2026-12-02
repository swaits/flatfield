//! The whole visible path on a fake backend that reports this laptop's real
//! device names: Home → What you're tuning → Connect → Level → Measure (2 spots, one
//! sweep spoiled by a noise and measured again) → Review. Clicks every rail
//! item and every primary button and checks what each one does (project
//! rule); Back works from every step; Export and Verify are listed, say "Not
//! built yet" and cannot be entered.

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::{Dot, FlatfieldApp, NOT_BUILT, Scenario, Screen};
use flatfield_audio::{
    AudioError, Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, PlayRecordRequest,
    RecordRequest, Result, StreamConfigDesc,
};
use flatfield_dsp::sim::{Rng, SimSystem};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const CAL: &str = include_str!("fixtures/umik2_8107550.txt");

/// This laptop's devices (after collapsing aliases), with fake audio behind
/// them. The first `fail_first` mic opens fail as "not found"; sweep number
/// `bark_on` (1-based, counted over the whole run) gets a loud noise.
struct Laptop {
    level: FakeBackend,
    measure: FakeBackend,
    fail_first: AtomicUsize,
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
    fn new(fail_first: usize, bark_on: Option<usize>) -> Arc<Self> {
        let mut level = FakeBackend::delay_gain(240, 0.092); // ~70 dB per band with the UMIK-2 cal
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
                let mut y = sys.run(played, 48_000);
                if bark_on == Some(k) {
                    let mut rng = Rng::new(99);
                    for v in &mut y[2 * 48_000..2 * 48_000 + 9_600] {
                        *v += 0.3 * rng.gaussian();
                    }
                }
                y
            }),
            fail_first: AtomicUsize::new(fail_first),
        })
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
}

const FRAME_CAP: usize = 2_000_000;

fn step_until(h: &mut Harness<'_, FlatfieldApp>, cond: impl Fn(&FlatfieldApp) -> bool) {
    for _ in 0..FRAME_CAP {
        h.step();
        if cond(h.state()) {
            return;
        }
        std::thread::yield_now();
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
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, backend, true);
            a.set_countdown_s(0.2);
            a
        });
    step_until(&mut h, |s| !s.devices_loading());
    h.step();
    h
}

#[test]
fn connect_page_reads_in_plain_words() {
    let mut h = app(Laptop::new(0, None));
    click(&mut h, "Connect", false);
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
    let mut h = app(Laptop::new(0, Some(11))); // spot 2, Left, sweep 2
    let st = |h: &Harness<'_, FlatfieldApp>| h.state().screen();

    // Home: the app opens here, with no Back; "New measurement" starts.
    assert_eq!(st(&h), Screen::Home);
    assert!(h.query_by_label("Back").is_none(), "no Back on Home");
    click(&mut h, "New measurement", true);

    // What you're tuning: Laptop picked; the others say what's not built.
    assert_eq!(st(&h), Screen::Scenario);
    assert!(h.query_by_label("What are you tuning?").is_some());
    click(&mut h, "Desktop speakers", false);
    assert_eq!(h.state().scenario(), Scenario::Desktop);
    assert!(
        h.query_by_label_contains("aren't fully built yet")
            .is_some()
    );
    click(&mut h, "Home theater", false);
    assert!(
        h.query_by_label_contains("Home theater isn't built yet")
            .is_some()
    );
    click(&mut h, "Car", false);
    assert!(h.query_by_label_contains("Car isn't built yet").is_some());
    click(&mut h, "Laptop", false);
    assert_eq!(h.state().scenario(), Scenario::Laptop);
    assert!(h.query_by_label_contains("isn't built yet").is_none());

    // Export and Verify: listed, plainly not built, not enterable.
    assert_eq!(
        h.query_all_by_label("Not built yet").count(),
        NOT_BUILT.len()
    );
    for label in NOT_BUILT {
        click(&mut h, label, false);
        assert_eq!(st(&h), Screen::Scenario, "{label} must not open");
    }

    // Next: Connect.
    click(&mut h, "Next: Connect", true);
    assert_eq!(st(&h), Screen::Connect);
    click(&mut h, "Refresh", true);
    step_until(&mut h, |s| !s.devices_loading());
    h.step();
    assert!(h.query_by_value("UMIK-2 measurement microphone").is_some());
    h.state_mut().load_cal_bytes("8107550.txt", CAL.as_bytes());
    h.step();
    assert!(
        h.query_by_label("Using calibration file 8107550.txt")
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
    click(&mut h, "Next: Measure", true);
    step_until(&mut h, |s| {
        s.screen() == Screen::Measure && !s.is_level_running()
    });
    assert!(h.state().level_setting().is_some(), "setting noted");

    // Measure spot 1.
    h.step();
    assert!(
        h.query_by_label("Spot 1 of 8 — Mic at your left ear")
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
    assert!(h.query_by_label("Spot 1 measured").is_some());
    assert!(h.query_by_label("Measure this spot again").is_some());

    // Next spot, then measure spot 2: its second Left sweep is spoiled.
    click(&mut h, "Next spot", true);
    assert_eq!(h.state().current_spot(), 1);
    assert!(
        h.query_by_label("Spot 2 of 8 — Mic at your left ear, 10 cm forward")
            .is_some()
    );
    click(&mut h, "Measure spot 2", true);
    let mut saw_retake_note = false;
    for _ in 0..FRAME_CAP {
        h.step();
        if let Some(n) = h.state().spot_status().and_then(|s| s.note.clone())
            && n == "A noise spoiled sweep 2 — measuring again"
            && h.query_by_label(&n).is_some()
        {
            saw_retake_note = true;
        }
        if !h.state().is_measuring() {
            break;
        }
        std::thread::yield_now();
    }
    h.step();
    assert!(saw_retake_note, "re-take shown while measuring");
    let m = h.state().spot_measurement(1).expect("spot 2 kept");
    let left = &m.targets[0];
    assert_eq!(left.dots, [Dot::Kept, Dot::Retaken, Dot::Kept, Dot::Kept]);
    assert!(
        h.query_by_label("Left speaker sweep 2: spoiled, measured again")
            .is_some()
    );
    assert!(
        h.query_by_label("Left speaker: a noise spoiled sweep 2, so it was left out")
            .is_some()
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

    // Review: overall and per spot.
    click(&mut h, "Review", false);
    assert_eq!(st(&h), Screen::Review);
    assert!(
        h.query_by_label_contains("2 of 8 spots measured:")
            .is_some()
    );
    click(&mut h, "Spot 2", false);
    assert!(
        h.query_by_label_contains("Spot 2: left and right")
            .is_some()
    );
    click(&mut h, "All spots", false);
    assert!(
        h.query_by_label_contains("2 of 8 spots measured:")
            .is_some()
    );
    assert!(
        h.query_by_label("Export and Verify aren't built yet.")
            .is_some()
    );

    // Back from every step.
    for (from, to) in [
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
    assert_eq!(h.state().measured_spots(), 2);
}

/// A busy or missing mic says what happened and what to do, and "Try
/// again" runs the step again.
#[test]
fn device_error_says_what_to_do_and_try_again_works() {
    let mut h = app(Laptop::new(1, None));
    h.state_mut().load_cal_bytes("8107550.txt", CAL.as_bytes());
    click(&mut h, "Level", false);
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

/// A laptop whose speakers sound different once `alter` is set (as a speaker that
/// reacts to being corrected would): a −3 dB dip around 1.5 kHz on every sweep.
struct Reacting {
    laptop: Arc<Laptop>,
    alter: Arc<std::sync::atomic::AtomicBool>,
    altered: FakeBackend,
}

impl Reacting {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            laptop: Laptop::new(0, None),
            alter: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            altered: FakeBackend::with_closure(|played| {
                let mut sys = SimSystem::laptop(48_000.0);
                let extra = flatfield_dsp::biquad::Cascade::from_specs(
                    &[flatfield_dsp::biquad::FilterSpec::Peaking {
                        f0: 1_500.0,
                        q: 2.0,
                        gain_db: -3.0,
                    }],
                    48_000.0,
                );
                sys.speaker.sections.extend(extra.sections);
                sys.run(played, 48_000)
            }),
        })
    }
}

impl Backend for Reacting {
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        self.laptop.devices()
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        if self.alter.load(Ordering::SeqCst) {
            self.altered.play_record(o, i, req)
        } else {
            self.laptop.play_record(o, i, req)
        }
    }
    fn record(&self, i: &str, req: RecordRequest) -> Result<Capture> {
        self.laptop.record(i, req)
    }
    fn play_loop(
        &self,
        o: &str,
        i: &str,
        req: LoopStreamRequest,
        on_chunk: &mut dyn FnMut(&[f64]),
    ) -> Result<()> {
        self.laptop.play_loop(o, i, req, on_chunk)
    }
}

fn measure_two_spots(h: &mut Harness<'_, FlatfieldApp>) {
    click(h, "Measure", false);
    for spot in 1..=2 {
        click(h, &format!("Measure spot {spot}"), true);
        step_until(h, |s| !s.is_measuring());
        h.step();
        if spot == 1 {
            click(h, "Next spot", true);
        }
    }
    assert_eq!(h.state().measured_spots(), 2);
}

/// Wait until Refine has its correction and is ready to play.
fn refine_ready(h: &mut Harness<'_, FlatfieldApp>) {
    step_until(h, |s| {
        s.refine().spots_planned() > 0 && !s.refine().is_busy()
    });
    h.step();
}

/// Refine: Review's "Next: Refine", the one-sentence explanation, every spot played
/// through the correction with the live status, the result line and the overlay,
/// "Run another pass", Stop, "Next: Export" (not built: disabled), Back, and the rail.
#[test]
fn refine_step_every_button() {
    let backend = Reacting::new();
    let alter = Arc::clone(&backend.alter);
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, backend, true);
            a.set_countdown_s(0.2);
            a
        });
    step_until(&mut h, |s| !s.devices_loading());
    h.step();
    h.state_mut().load_cal_bytes("8107550.txt", CAL.as_bytes());
    measure_two_spots(&mut h);
    click(&mut h, "Review", false);
    click(&mut h, "Next: Refine", true);
    assert_eq!(h.state().screen(), Screen::Refine);
    assert!(
        h.query_by_label_contains("plays the sweeps again with the correction applied")
            .is_some()
    );
    refine_ready(&mut h);
    assert_eq!(h.state().refine().spots_planned(), 2, "the measured spots");
    assert!(h.query_by_label("Spot 1 — Mic at your left ear").is_some());

    // From here on the speakers react to the correction.
    alter.store(true, Ordering::SeqCst);

    // Stop during a refine sweep: nothing kept, the spot can be played again.
    click(&mut h, "Measure spot 1", true);
    assert!(h.state().is_measuring());
    assert!(h.query_by_label("Stop sound").is_some());
    click(&mut h, "Stop sound", true);
    step_until(&mut h, |s| !s.is_measuring());
    assert_eq!(h.state().refine().spots_done(), 0);

    // Both spots, with the live status of Measure.
    click(&mut h, "Measure spot 1", true);
    let mut saw_status = false;
    for _ in 0..FRAME_CAP {
        h.step();
        if h.query_by_label_contains("speaker · sweep").is_some() {
            saw_status = true;
        }
        if !h.state().is_measuring() {
            break;
        }
        std::thread::yield_now();
    }
    assert!(saw_status, "live status while refining");
    h.step();
    assert!(h.query_by_label("Spot 1 checked").is_some());
    click(&mut h, "Next spot", true);
    assert!(
        h.query_by_label("Spot 2 — Mic at your left ear, 10 cm forward")
            .is_some()
    );
    click(&mut h, "Measure spot 2", true);
    step_until(&mut h, |s| s.refine().last_pass().is_some());
    h.step();

    // The result, in plain words, and the overlay per speaker.
    let r = h.state().refine().last_pass().unwrap().clone();
    for ch in &r.channels {
        eprintln!(
            "{}: predicted ±{:.2}, measured ±{:.2}, mismatch {:.2} dB at {:.0} Hz",
            ch.name, ch.predicted_error_db, ch.measured_error_db, ch.mismatch_db, ch.worst_hz
        );
    }
    assert!(
        h.query_by_label_contains("Left speaker: predicted ±")
            .is_some()
    );
    assert!(
        h.query_by_label_contains("Right speaker: predicted ±")
            .is_some()
    );
    assert!(
        h.query_all_by_label_contains("react differently when corrected around")
            .count()
            >= 1,
        "the altered speaker does not match the prediction"
    );
    assert_eq!(h.query_all_by_label("Measured with correction").count(), 2);
    assert!(r.changed, "the correction was fine-tuned");
    assert!(h.state().refine().refined_correction().is_some());
    assert!(
        h.query_by_label("Fine-tuned correction ready for Export.")
            .is_some()
    );
    // Export is not built yet: its button is shown but does nothing.
    click(&mut h, "Next: Export", true);
    assert_eq!(h.state().screen(), Screen::Refine);

    // Run another pass: every spot again, with the fine-tuned correction.
    click(&mut h, "Run another pass", true);
    assert!(h.state().refine().last_pass().is_none());
    assert_eq!(h.state().refine().spots_done(), 0);
    assert_eq!(
        h.state().refine().checked_correction(),
        Some(&r.correction),
        "pass 2 plays the fine-tuned correction"
    );
    assert!(h.query_by_label_contains("Pass 2 of up to 3").is_some());

    // Back, and the rail.
    click(&mut h, "Back", true);
    assert_eq!(h.state().screen(), Screen::Review);
    click(&mut h, "Refine", false);
    assert_eq!(h.state().screen(), Screen::Refine);
}

/// Skip says plainly that the correction was not checked with real sound.
#[test]
fn refine_skip_says_unchecked() {
    let mut h = app(Laptop::new(0, None));
    h.state_mut().load_cal_bytes("8107550.txt", CAL.as_bytes());
    measure_two_spots(&mut h);
    click(&mut h, "Refine", false);
    assert!(
        h.query_by_label("If you skip, the correction will not have been checked with real sound.")
            .is_some()
    );
    refine_ready(&mut h);
    click(&mut h, "Skip", true);
    assert!(h.state().refine().skipped());
    assert!(
        h.query_all_by_label("Skipped: the correction has not been checked with real sound.")
            .count()
            >= 1
    );
    assert!(h.state().refine().refined_correction().is_none());
    assert!(
        h.state().refine().correction_for_export().is_some(),
        "Export still gets the unrefined correction"
    );
    click(&mut h, "Next: Export", true);
    assert_eq!(h.state().screen(), Screen::Refine);
    // Changing one's mind brings the check back.
    click(&mut h, "Check it after all", true);
    assert!(!h.state().refine().skipped());
    assert!(h.query_by_label("Measure spot 1").is_some());
}
