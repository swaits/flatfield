//! Wiring between Review, Refine and Export (SPEC §4 steps 6, 6b, 7):
//! Review hands its solved correction to Refine, changing Review clears
//! Refine's result, and Export saves the refined correction.

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::review::realize_profiles;
use flatfield_app::{FlatfieldApp, Screen};
use flatfield_audio::{
    AudioError, Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, PlayRecordRequest,
    RecordRequest, Result, StreamConfigDesc,
};
use flatfield_dsp::correction::Correction;
use flatfield_dsp::sim::{Rng, SimSystem};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const CAL: &str = include_str!("fixtures/umik2_8107550.txt");
const FRAME_CAP: usize = 2_000_000;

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

struct Laptop {
    level: FakeBackend,
    measure: FakeBackend,
    fail_first: AtomicUsize,
}

impl Laptop {
    fn new(fail_first: usize, bark_on: Option<usize>) -> Arc<Self> {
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

/// Speakers that sound different once `alter` is set: a −3 dB dip at 1.5 kHz.
struct Reacting {
    laptop: Arc<Laptop>,
    alter: Arc<AtomicBool>,
    altered: FakeBackend,
}

impl Reacting {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            laptop: Laptop::new(0, None),
            alter: Arc::new(AtomicBool::new(false)),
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

fn app(backend: Arc<dyn Backend>) -> Harness<'static, FlatfieldApp> {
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

fn refine_ready(h: &mut Harness<'_, FlatfieldApp>) {
    step_until(h, |s| {
        s.refine().spots_planned() > 0 && !s.refine().is_busy()
    });
    h.step();
}

/// Measure two spots, solve on Review, and run one Refine pass that changes
/// the correction (the speakers react to being corrected).
fn refined_harness() -> Harness<'static, FlatfieldApp> {
    refined_harness_in(None)
}

/// Measure two spots, wait for Review's solve and press "Next: Refine".
fn solve_and_open_refine(h: &mut Harness<'_, FlatfieldApp>) {
    h.state_mut().load_cal_bytes("8107550.txt", CAL.as_bytes());
    measure_two_spots(h);
    click(h, "Review", false);
    step_until(h, |s| !s.is_solving() && s.solved_review().is_some());
    h.step();
    click(h, "Next: Refine", true);
    assert_eq!(h.state().screen(), Screen::Refine);
    refine_ready(h);
}

fn refined_harness_in(sessions: Option<&std::path::Path>) -> Harness<'static, FlatfieldApp> {
    let backend = Reacting::new();
    let alter = Arc::clone(&backend.alter);
    let mut h = app(backend);
    h.state_mut()
        .set_session_store(sessions.map(std::path::Path::to_path_buf), None);
    solve_and_open_refine(&mut h);
    alter.store(true, Ordering::SeqCst);
    click(&mut h, "Measure spot 1", true);
    step_until(&mut h, |s| !s.is_measuring());
    h.step();
    click(&mut h, "Next spot", true);
    click(&mut h, "Measure spot 2", true);
    step_until(&mut h, |s| s.refine().last_pass().is_some());
    h.step();
    let r = h.state().refine().last_pass().expect("refine pass").clone();
    assert!(r.changed, "the correction was fine-tuned");
    assert!(h.state().refine().refined_correction().is_some());
    h
}

#[test]
fn review_solve_hands_correction_to_refine() {
    let mut h = app(Laptop::new(0, None));
    h.state_mut().load_cal_bytes("8107550.txt", CAL.as_bytes());
    measure_two_spots(&mut h);
    click(&mut h, "Review", false);
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    h.step();
    let solved = h.state().solved_review().expect("solved").clone();
    assert_eq!(
        h.state().refine().checked_correction(),
        Some(&solved.primary.correction),
        "Refine's source must be Review's solved correction"
    );
    assert_eq!(
        h.state().refine().correction_for_export(),
        Some(&solved.primary.correction)
    );
    click(&mut h, "Next: Refine", true);
    assert_eq!(h.state().screen(), Screen::Refine);
    refine_ready(&mut h);
    assert_eq!(
        h.state().refine().checked_correction(),
        Some(&solved.primary.correction)
    );
}

#[test]
fn refine_pass_then_export_saves_refined_correction() {
    let mut h = refined_harness();
    let review_corr = h
        .state()
        .solved_review()
        .expect("solved")
        .primary
        .correction
        .clone();
    let expected = h
        .state()
        .refine()
        .correction_for_export()
        .expect("correction for export")
        .clone();
    assert_ne!(
        expected, review_corr,
        "the Refine pass must change the correction for this test to tell them apart"
    );
    click(&mut h, "Next: Export", true);
    assert_eq!(h.state().screen(), Screen::Export);
    step_until(&mut h, |s| {
        s.export_state().realization("pipewire").is_some() && !s.export_state().is_preparing()
    });
    h.step();
    let tmp = std::env::temp_dir().join(format!("flatfield-wiring-export-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    h.state_mut().export_state_mut().set_parent_folder(&tmp);
    h.state_mut().export_state_mut().set_name("Wiring refined");
    h.step();
    click(&mut h, "Save all formats", true);
    step_until(&mut h, |s| !s.export_state().is_saving());
    h.step();
    assert!(h.state().export_state().has_saved());
    let root = tmp.join("Wiring refined");
    let pipe = h
        .state()
        .export_state()
        .results()
        .iter()
        .find(|r| r.profile_id == "pipewire")
        .expect("pipewire result")
        .clone();
    let ok = pipe.outcome.as_ref().expect("pipewire saved");
    assert_eq!(ok.written_files.len(), 1);
    let saved = std::fs::read(&ok.written_files[0]).expect("saved pipewire file");
    let profile = h
        .state()
        .export_state()
        .profiles()
        .iter()
        .find(|p| p.id == "pipewire")
        .expect("pipewire profile")
        .clone();
    let want_dir = tmp.join("expected-refined");
    let want = flatfield_export::export_without_instructions(&expected, &profile, &want_dir)
        .expect("export expected");
    assert_eq!(saved, std::fs::read(&want[0]).unwrap());
    let plain_dir = tmp.join("expected-plain");
    let plain = flatfield_export::export_without_instructions(&review_corr, &profile, &plain_dir)
        .expect("export plain");
    assert_ne!(
        saved,
        std::fs::read(&plain[0]).unwrap(),
        "Export saved Review's unrefined correction"
    );
    let readme = std::fs::read_to_string(root.join("README.md")).expect("README");
    assert!(readme.contains("PipeWire"), "{readme}");
    assert!(readme.contains("fine-tuned in Refine"), "{readme}");
    assert_eq!(readme, h.state().export_state().readme());
    every_other_app_gets_the_change(h.state(), &review_corr, &expected);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// Every other app's own fit carries what Refine changed, not just PipeWire's.
fn every_other_app_gets_the_change(app: &FlatfieldApp, review: &Correction, refined: &Correction) {
    let solved = app.solved_review().expect("solved");
    let profiles = app.export_state().profiles();
    let plain = realize_profiles(solved, profiles);
    let filters_db = |c: &Correction, ch: usize| -> Vec<f64> {
        let offset = c.preamp_db + c.channels[ch].gain_db;
        c.response_db(ch, 48_000.0, &solved.freqs)
            .into_iter()
            .map(|x| x - offset)
            .collect()
    };
    let mut others = 0;
    for p in profiles
        .iter()
        .filter(|p| p.id != solved.primary_profile_id)
    {
        let got = &app
            .export_state()
            .realization(&p.id)
            .expect("realization")
            .correction;
        let was = &plain[&p.id].correction;
        let (mut along, mut size) = (0.0, 0.0);
        for ch in 0..refined.channels.len().min(got.channels.len()) {
            let new = filters_db(refined, ch);
            let old = filters_db(review, ch);
            let g = filters_db(got, ch);
            let w = filters_db(was, ch);
            for i in 0..new.len() {
                let change = new[i] - old[i];
                along += change * (g[i] - w[i]);
                size += change * change;
            }
        }
        let share = along / size;
        eprintln!("{}: carries {share:.2} of Refine's change", p.id);
        assert!(
            share > 0.4,
            "{}: carries only {share:.2} of the change",
            p.id
        );
        others += 1;
    }
    assert!(others > 0, "no other app to check");
}

#[test]
fn export_waits_while_refine_is_working() {
    let backend = Reacting::new();
    let alter = Arc::clone(&backend.alter);
    let mut h = app(backend);
    solve_and_open_refine(&mut h);
    alter.store(true, Ordering::SeqCst);
    click(&mut h, "Measure spot 1", true);
    step_until(&mut h, |s| !s.is_measuring());
    h.step();
    click(&mut h, "Next spot", true);
    click(&mut h, "Measure spot 2", true);
    step_until(&mut h, |s| !s.is_measuring());
    assert!(
        h.state().refine().is_busy(),
        "the pass is still being analysed"
    );
    h.state_mut().set_screen(Screen::Export);
    h.step();
    h.step();
    assert!(h.state().refine().is_busy(), "still analysing");
    assert!(
        h.query_by_label("Working out your correction…").is_some(),
        "Export says it is still working"
    );
    assert!(
        !h.state().export_state().is_preparing()
            && h.state().export_state().realization("pipewire").is_none(),
        "Export must not fit a correction Refine may still change"
    );
}

#[test]
fn refine_waits_for_review_to_finish() {
    let mut h = app(Laptop::new(0, None));
    h.state_mut().load_cal_bytes("8107550.txt", CAL.as_bytes());
    h.state_mut().review_state_mut().set_solve_delay_ms(1_500);
    measure_two_spots(&mut h);
    click(&mut h, "Refine", false);
    assert!(h.state().is_solving(), "Review is still solving");
    assert!(
        h.query_by_label("Refine starts as soon as it is ready.")
            .is_some()
    );
    assert!(
        h.state().refine().checked_correction().is_none() && !h.state().refine().is_busy(),
        "Refine must not solve or hold a correction of its own"
    );
    assert!(
        h.get_by_label("Measure spot")
            .accesskit_node()
            .is_disabled()
    );
    refine_ready(&mut h);
    let solved = h.state().solved_review().expect("solved").clone();
    assert_eq!(
        h.state().refine().checked_correction(),
        Some(&solved.primary.correction)
    );
}

#[test]
fn new_measurement_and_reopened_session_start_refine_fresh() {
    let dir = std::env::temp_dir().join(format!("flatfield-wiring-session-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut h = refined_harness_in(Some(&dir));
    h.state_mut().set_screen(Screen::Review);
    h.step();
    h.state_mut().set_screen(Screen::Refine);
    h.step();
    assert!(h.state().refine().refined_correction().is_some());
    let session = h
        .state()
        .active_session_path()
        .expect("autosaved session")
        .to_path_buf();

    h.state_mut().start_new_measurement();
    assert!(h.state().refine().correction_for_export().is_none());
    assert_eq!(h.state().refine().passes(), 0);

    h.state_mut().open_session(&session);
    assert!(h.state().refine().correction_for_export().is_none());
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    h.step();
    assert!(h.state().refine().refined_correction().is_none());
    assert_eq!(h.state().refine().passes(), 0, "Refine is not done");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn measuring_a_later_spot_again_clears_refine_result() {
    let mut h = refined_harness();
    click(&mut h, "Measure", false);
    // Spot 2: Review's own solve does not notice this one changing.
    assert_eq!(h.state().current_spot(), 1);
    click(&mut h, "Measure this spot again", true);
    step_until(&mut h, |s| !s.is_measuring());
    h.step();
    step_until(&mut h, |s| !s.is_solving());
    h.step();
    assert!(h.state().refine().refined_correction().is_none());
    assert!(h.state().refine().last_pass().is_none());
    let solved = h.state().solved_review().expect("solved").clone();
    assert_eq!(
        h.state().refine().checked_correction(),
        Some(&solved.primary.correction)
    );
}

#[test]
fn changing_review_after_refine_clears_refine_result() {
    let mut h = refined_harness();
    assert!(h.state().refine().refined_correction().is_some());
    let old_generation = h.state().solved_review().expect("solved").generation;
    click(&mut h, "Review", false);
    assert_eq!(h.state().screen(), Screen::Review);
    let mut dec = h.state().decisions().clone();
    dec.max_boost_db = 3.0;
    h.state_mut().set_decisions(dec);
    h.step();
    step_until(&mut h, |s| {
        !s.is_solving()
            && s.solved_review()
                .is_some_and(|r| r.generation > old_generation && r.decisions.max_boost_db == 3.0)
    });
    h.step();
    assert!(
        h.state().refine().refined_correction().is_none(),
        "changing Review must clear Refine's result"
    );
    assert!(h.state().refine().last_pass().is_none());
    let solved = h.state().solved_review().expect("solved").clone();
    assert_eq!(
        h.state().refine().checked_correction(),
        Some(&solved.primary.correction),
        "Refine must be handed the new Review correction"
    );
    assert_eq!(
        h.state().refine().correction_for_export(),
        Some(&solved.primary.correction)
    );
}
