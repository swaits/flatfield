//! The close-mic bass step (owner 2026-12-05): when a laptop's bass is too quiet to
//! measure at the ears, Measure asks, after the three spots, "Hold the mic about 2 cm
//! from the left speaker — a finger's width — pointing at the grille", then the right,
//! beside a drawing of the laptop from above with that speaker marked, one sweep each in the same card; each
//! speaker's curves then take their bass from that sweep, level-matched, so the bass the
//! ears could not hear over the room is measured and drawn. The step is saved with the
//! session and comes back on reopening it.

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::{FlatfieldApp, LOUDER_NOTE, NOT_HEARD, Screen};
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, PlayRecordRequest, RecordRequest,
    Result, StreamConfigDesc,
};
use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::sim::{Rng, SimSystem};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

const CAL: &str = include_str!("fixtures/umik2_8199999.txt");
const FS: f64 = 48_000.0;
/// The ear position's gain on the sim (−12 dB).
const EAR: f64 = 0.25;

/// A laptop whose bass falls away below 400 Hz, in a room with low rumble: at the ears
/// its bass is under the noise. With `close` set the mic is 2 cm from the speaker: the
/// same speaker 25× (28 dB) louder, the same room noise.
struct Laptop {
    level: FakeBackend,
    measure: FakeBackend,
    probe: Arc<Probe>,
}

/// One play-and-record of the fake: the speaker, any speakers playing along, and the
/// lengths of what was played and recorded, samples.
#[derive(Clone, Debug)]
struct Play {
    channel: usize,
    also: Vec<usize>,
    played: usize,
    recorded: usize,
    /// The loudest sample sent to the speaker, dBFS.
    peak_dbfs: f64,
}

/// What the fake played, and a switch that makes it record silence while set (the app
/// "couldn't hear" its chirp).
#[derive(Default)]
struct Probe {
    log: Mutex<Vec<Play>>,
    /// Noise sequence, including the recordings made before resuming a session.
    sequence: AtomicU64,
    deaf: AtomicBool,
    /// This many more recordings are silent, then the mic hears again.
    deaf_plays: AtomicUsize,
    /// Up close the mic gains only 8 dB, not the sim's 28: a speaker the mic cannot get
    /// close to (under the laptop), so the level check must turn the sweep up.
    faint: AtomicBool,
    /// While set, nothing plays: the person is still reading the screen.
    hold: AtomicBool,
    /// Inject a +10 dB peaking mismatch on close-mic sweeps (wrong speaker response).
    wrong_speaker: AtomicBool,
    /// Silence the sweep body while keeping timing chirps intact ("No sound heard").
    zero_sweep_body: AtomicBool,
    /// Make this many upcoming sweeps clip.
    clip_plays: AtomicUsize,
}

impl Probe {
    fn take(&self) -> Vec<Play> {
        std::mem::take(&mut self.log.lock().unwrap())
    }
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

/// How much louder the mic hears the speaker up close than at the ears.
const NEAR: f64 = 25.0;

fn hear(played: &[f64], near: Option<f64>, k: u64) -> Vec<f64> {
    {
        let mut sys = SimSystem::laptop(FS);
        sys.speaker = Cascade::from_specs(
            &[
                FilterSpec::Highpass { f0: 400.0, q: 0.7 },
                FilterSpec::Lowpass {
                    f0: 18_000.0,
                    q: 0.7,
                },
            ],
            FS,
        );
        sys.snr_db = None;
        // At the ears the sweeps peak 12 dB under the sim's own level (the owner's
        // peaked at −20 to −22 dBFS), the noise scaled with them.
        sys.gain *= EAR;
        sys.seed = k;
        if let Some(near) = near {
            sys.gain *= near;
            sys.room_modes = Cascade::default();
        }
        let mut y = sys.run(played, 48_000);
        let mut rng = Rng::new(k);
        let a = 1.0 - (-std::f64::consts::TAU * 200.0 / FS).exp();
        let (mut l1, mut l2) = (0.0, 0.0);
        for v in &mut y {
            l1 += a * (rng.gaussian() - l1);
            l2 += a * (l1 - l2);
            *v += EAR * (0.3 * l2 + 3e-5 * rng.gaussian());
        }
        if near.is_none() {
            // As loud at the ears as the Level fake heard one speaker (−6 dB; it
            // read 6.8 dB over it), noise and all, so the sweeps match the check.
            y.iter_mut().for_each(|v| *v *= 0.5);
        }
        y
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
        while self.probe.hold.load(Ordering::SeqCst) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let mut play = Play {
            channel: req.output_channel,
            also: req.also_output_channels.clone(),
            played: req.stimulus.len(),
            recorded: 0,
            peak_dbfs: 20.0
                * req
                    .stimulus
                    .iter()
                    .fold(1e-12f64, |m, x| m.max(x.abs()))
                    .log10(),
        };
        let mut cap = self.measure.play_record(o, i, req)?;
        play.recorded = cap.samples.len();
        self.probe.log.lock().unwrap().push(play);
        let missed = self
            .probe
            .deaf_plays
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if missed || self.probe.deaf.load(Ordering::SeqCst) {
            cap.samples.fill(0.0);
        } else if self.probe.zero_sweep_body.load(Ordering::SeqCst) {
            let sw =
                flatfield_dsp::sweep::Sweep::new(flatfield_dsp::sweep::SweepParams::laptop(FS));
            let rp = flatfield_dsp::timing::RefParams::default_at(FS);
            let plan = flatfield_dsp::timing::StimulusPlan::new(
                1,
                0,
                0,
                &sw,
                &rp,
                flatfield_audio::DEFAULT_PLAN_TAIL_S,
            );
            let s0 = (cap.playback_start + plan.sweep_pos).min(cap.samples.len());
            let s1 = (cap.playback_start + plan.end_ref_pos.saturating_sub(2_400))
                .min(cap.samples.len());
            cap.samples[s0..s1].fill(0.0);
        } else if self
            .probe
            .clip_plays
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            for v in &mut cap.samples {
                *v *= 200.0;
            }
        }
        Ok(cap)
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

fn step_until(h: &mut Harness<'_, FlatfieldApp>, cond: impl Fn(&FlatfieldApp) -> bool) {
    for _ in 0..2_000_000 {
        h.step();
        if cond(h.state()) {
            return;
        }
        // Only stable states use this wait. As in every_button, leave the CPU to the solver.
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    panic!("condition never held");
}

fn click(h: &mut Harness<'_, FlatfieldApp>, label: &str) {
    h.get_all_by_label(label)
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no {label} button"))
        .click();
    h.step();
}

fn test_dir() -> PathBuf {
    // One folder per call: tests of this program run side by side in one process.
    static N: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "flatfield-close-mic-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Each speaker curve's top of the too-quiet bass (the highest too-quiet point under
/// 500 Hz, 0 if none), over every spot: what the ears could not measure.
fn quiet_bass(a: &FlatfieldApp) -> Vec<f64> {
    (0..a.spot_count())
        .filter_map(|i| a.spot_measurement(i))
        .flat_map(|m| &m.curves)
        .filter(|c| c.label == "Left" || c.label == "Right")
        .map(|c| top(&c.curve))
        .collect()
}

fn top(k: &flatfield_app::plot::MeasuredCurve) -> f64 {
    (0..k.freqs_hz.len())
        .filter(|&i| k.freqs_hz[i] < 500.0 && k.is_quiet(i))
        .map(|i| k.freqs_hz[i])
        .fold(0.0, f64::max)
}

/// The app at `size` (offscreen wgpu when `wgpu`) on the Measure page of the quiet-bass
/// laptop, nothing measured yet; and the flag that moves the mic up close.
fn at_measure(
    size: Vec2,
    wgpu: bool,
    dir: &std::path::Path,
) -> (Harness<'static, FlatfieldApp>, Arc<AtomicBool>) {
    at_measure_probed(size, wgpu, dir, Arc::default())
}

fn at_measure_probed(
    size: Vec2,
    wgpu: bool,
    dir: &std::path::Path,
    probe: Arc<Probe>,
) -> (Harness<'static, FlatfieldApp>, Arc<AtomicBool>) {
    let mut level = FakeBackend::delay_gain(240, 0.092);
    level.ambient = (0..48_000)
        .map(|i| 1e-4 * ((i * 7919 % 1000) as f64 / 500.0 - 1.0))
        .collect();
    let close = Arc::new(AtomicBool::new(false));
    let (flag, seen) = (close.clone(), probe.clone());
    let backend = Arc::new(Laptop {
        level,
        probe,
        measure: FakeBackend::with_closure(move |p| {
            let near = if seen.faint.load(Ordering::SeqCst) {
                NEAR / 10.0
            } else {
                NEAR
            };
            let mut y = hear(
                p,
                flag.load(Ordering::SeqCst).then_some(near),
                seen.sequence.fetch_add(1, Ordering::SeqCst) + 1,
            );
            if flag.load(Ordering::SeqCst) && seen.wrong_speaker.load(Ordering::SeqCst) {
                let mismatch = Cascade::from_specs(
                    &[FilterSpec::Peaking {
                        f0: 300.0,
                        q: 1.0,
                        gain_db: 10.0,
                    }],
                    FS,
                );
                mismatch.process(&mut y);
            }
            y
        }),
    });
    let sessions = dir.join("sessions");
    let b = Harness::builder().with_size(size);
    let b = if wgpu { b.wgpu() } else { b };
    let mut h = b.build_eframe(move |cc| {
        let mut a = FlatfieldApp::new(cc, backend, true);
        a.set_countdown_s(0.0);
        a.set_session_store(Some(sessions), None);
        a
    });
    step_until(&mut h, |s| !s.devices_loading());
    click(&mut h, "New measurement");
    click(&mut h, "Next: Connect");
    h.state_mut().load_cal_bytes("8199999.txt", CAL.as_bytes());
    h.step();
    click(&mut h, "Next: Level");
    click(&mut h, "Start test sound");
    step_until(&mut h, |s| {
        s.level_view()
            .and_then(|v| v.assessment.as_ref())
            .is_some_and(|a| a.instruction.is_settled())
    });
    click(&mut h, "Next: Measure");
    step_until(&mut h, |s| {
        s.screen() == Screen::Measure && !s.is_level_running()
    });
    (h, close)
}

/// [`at_measure`] with all three spots measured: at the close-mic step.
fn at_close_mic(
    size: Vec2,
    wgpu: bool,
    dir: &std::path::Path,
) -> (Harness<'static, FlatfieldApp>, Arc<AtomicBool>) {
    let (mut h, close) = at_measure(size, wgpu, dir);
    measure_ears(&mut h);
    (h, close)
}

fn measure_ears(h: &mut Harness<'_, FlatfieldApp>) {
    for spot in 1..=3 {
        if spot > 1 {
            click(h, "Next spot");
        }
        click(h, &format!("Measure spot {spot}"));
        step_until(h, |s| !s.is_measuring());
        assert_eq!(h.state().error_message(), None);
    }
}

struct EarSession {
    bytes: Vec<u8>,
    level_dbfs: f64,
    ceiling: Vec<flatfield_app::safe_level::Ceiling>,
    plays: Vec<Play>,
}

/// The retry and sweep checks start after the same three spots. Measure those once
/// with the real workflow. Each test gets its own writable copy and live fake mic.
fn ear_session() -> &'static EarSession {
    static SESSION: OnceLock<EarSession> = OnceLock::new();
    SESSION.get_or_init(|| {
        let dir = test_dir();
        let probe = Arc::new(Probe::default());
        let (mut h, _) = at_measure_probed(Vec2::new(1280.0, 800.0), false, &dir, probe.clone());
        measure_ears(&mut h);
        h.state_mut().finish_autosave();
        let bytes = std::fs::read(h.state().active_session_path().expect("autosaved")).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        EarSession {
            bytes,
            level_dbfs: h.state().level_dbfs(),
            ceiling: h.state().loop_view_of(2).expect("third spot").ceiling,
            plays: probe.take(),
        }
    })
}

fn at_close_mic_probed(
    size: Vec2,
    wgpu: bool,
    dir: &std::path::Path,
    probe: Arc<Probe>,
) -> (Harness<'static, FlatfieldApp>, Arc<AtomicBool>) {
    let ears = ear_session();
    let path = dir.join("ears.flatfield");
    std::fs::write(&path, &ears.bytes).unwrap();
    probe
        .sequence
        .store(ears.plays.len() as u64, Ordering::SeqCst);
    let (mut h, close) = at_measure_probed(size, wgpu, dir, probe);
    h.state_mut().open_session(&path);
    assert_eq!(h.state().error_message(), None);
    // Reopening a session clears Level; restore the checked level and ceiling for retries.
    h.state_mut()
        .assume_level_reading(flatfield_app::safe_level::LevelReading {
            bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
            calibrated: true,
        });
    h.state_mut().set_level_dbfs(ears.level_dbfs);
    h.state_mut().set_safe_ceiling(ears.ceiling.clone());
    h.state_mut().select_spot(2);
    h.state_mut().set_screen(Screen::Measure);
    h.run_steps(2);
    assert_eq!(h.state().close_mic_next().as_deref(), Some("Left"));
    (h, close)
}

#[test]
fn quiet_laptop_bass_is_measured_up_close_and_joined() {
    let dir = test_dir();
    let (mut h, close) = at_close_mic(Vec2::new(1280.0, 800.0), false, &dir);

    // The bass is too quiet at the ears: Measure asks for the close-mic sweeps.
    let before = quiet_bass(h.state());
    println!("too-quiet bass at the ears up to (Hz): {before:.0?}");
    assert!(
        before.iter().all(|&t| t > 150.0),
        "the fake's bass should be too quiet at the ears: {before:.0?}"
    );
    assert_eq!(h.state().close_mic_next().as_deref(), Some("Left"));
    h.run_steps(2);
    step_until(&mut h, |s| s.solved_review().is_some());
    for s in [Screen::Measure, Screen::Review] {
        assert!(
            !h.state().step_ticked(s),
            "{} ticked with the close-mic sweeps still to do",
            s.label()
        );
    }
    assert!(
        h.query_by_label_contains(
            "Hold the mic about 2 cm from the left speaker — a finger's width — pointing at \
             the grille"
        )
        .is_some(),
        "the card asks for the left speaker up close"
    );
    assert!(
        h.query_by_label_contains("If the speaker is underneath, hold the mic at the front edge")
            .is_some(),
        "the card says what to do with a speaker underneath"
    );
    // The drawing is the laptop with the left speaker marked, not the ear spots.
    assert!(
        h.query_by_label("Laptop from above: the mic about 2 cm from the left speaker")
            .is_some(),
        "the laptop drawing marks the left speaker"
    );
    assert!(h.query_by_label("Spot 1").is_none(), "no ear-spot drawing");
    close.store(true, Ordering::SeqCst);
    click(&mut h, "Measure left speaker up close");
    step_until(&mut h, |s| !s.is_measuring());
    assert_eq!(h.state().error_message(), None);
    h.run_steps(2);
    assert!(
        h.query_by_label_contains("Hold the mic about 2 cm from the right speaker")
            .is_some(),
        "then the right"
    );
    assert!(
        h.query_by_label("Laptop from above: the mic about 2 cm from the right speaker")
            .is_some(),
        "the drawing moves to the right speaker"
    );
    click(&mut h, "Measure right speaker up close");
    step_until(&mut h, |s| !s.is_measuring());
    assert_eq!(h.state().error_message(), None);
    assert_eq!(h.state().close_mic_curves().len(), 2);
    assert_eq!(h.state().close_mic_next(), None);
    step_until(&mut h, |s| s.solved_review().is_some());
    assert!(h.state().step_ticked(Screen::Measure));
    assert!(h.state().step_ticked(Screen::Review));

    let close_tops: Vec<f64> = h
        .state()
        .close_mic_curves()
        .iter()
        .map(|c| top(&c.curve))
        .collect();
    let after = quiet_bass(h.state());
    println!("close-mic sweeps too quiet up to (Hz): {close_tops:.0?}");
    println!("too-quiet bass after the join up to (Hz): {after:.0?}");
    // Every curve's bass is measured over half an octave lower than the ears could, down
    // to where the close-mic sweep itself meets the noise.
    for (b, a) in before.iter().zip(&after) {
        assert!(
            a * 1.5 <= *b,
            "close-mic bass measured: {before:.0?} -> {after:.0?}"
        );
    }

    // Saved with the session, and joined again on reopening it.
    while h.state().is_saving_session() {
        h.step();
    }
    let path = h
        .state()
        .active_session_path()
        .expect("autosaved")
        .to_path_buf();
    h.state_mut().open_session(&path);
    while h.state().is_opening() {
        std::thread::sleep(std::time::Duration::from_millis(2));
        h.step();
    }
    h.step();
    assert_eq!(h.state().close_mic_curves().len(), 2, "reopened");
    let reopened = quiet_bass(h.state());
    println!("too-quiet bass after reopening up to (Hz): {reopened:.0?}");
    assert_eq!(reopened, after);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Offscreen wgpu renders (never a window) of the close-mic step at 360x800, 420x860
/// and 1280x720, to `FLATFIELD_SHOTS` (else `target/chart-shots`).
#[test]
#[ignore = "writes screenshots"]
fn close_mic_screenshots() {
    let out = std::env::var_os("FLATFIELD_SHOTS").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/chart-shots"),
        PathBuf::from,
    );
    std::fs::create_dir_all(&out).unwrap();
    // `FLATFIELD_SHOT_WIDTH` picks the one width to render.
    let only = std::env::var("FLATFIELD_SHOT_WIDTH").ok();
    for (w, hgt) in [(360.0f32, 800.0f32), (420.0, 860.0), (1280.0, 720.0)] {
        if only.as_ref().is_some_and(|o| o.parse() != Ok(w)) {
            continue;
        }
        let dir = std::env::temp_dir().join(format!(
            "flatfield-close-mic-shot-{w}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (mut h, _) = at_close_mic(Vec2::new(w, hgt), true, &dir);
        h.run_steps(3);
        let file = out.join(format!("measure-close-mic-{w}x{hgt}.png"));
        h.render().expect("render").save(&file).unwrap();
        println!("saved {}", file.display());
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The bottom bar's buttons (label, rect) in this frame: everything clickable in the
/// bar's 72 px strip under the window's bottom edge, beside the rail (whose own
/// "Light mode" button sits at the same height).
fn bar_buttons(h: &Harness<'_, FlatfieldApp>, size: Vec2) -> Vec<(String, egui::Rect)> {
    h.get_all_by_role(egui::Role::Button)
        .filter(|n| {
            n.rect().top() >= size.y - 72.0
                && n.rect().height() > 0.0
                && n.accesskit_node().label().as_deref() != Some("Light mode")
        })
        .map(|n| (n.accesskit_node().label().unwrap_or_default(), n.rect()))
        .collect()
}

/// Every Measure step shows Back and its own primary button whole inside the window,
/// to the right of the step rail, and no two bar buttons touch. `want` is the primary
/// button's words; `again` whether an "again" button for the spot sits beside it.
fn check_bar(h: &Harness<'_, FlatfieldApp>, size: Vec2, step: &str, want: &str, again: bool) {
    let window = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
    let rail = if size.x < 1100.0 { 64.0 } else { 272.0 };
    let buttons = bar_buttons(h, size);
    let names: Vec<&str> = buttons.iter().map(|(l, _)| l.as_str()).collect();
    // Under about 400 px the two long wordings are the short ones, unless there is room
    // (no "again" button beside the primary one).
    let short = size.x < 400.0;
    let room = !again && names.contains(&want);
    // Under a close-mic card the "again" button names its spot.
    let (long_again, short_again) = if want.ends_with(" up close") {
        ("Measure spot 3 again", "Spot 3 again")
    } else {
        ("Measure this spot again", "Measure again")
    };
    let want = match want.strip_prefix("Measure ") {
        Some(r) if short && !room && r.ends_with(" up close") => {
            let (f, rest) = r.split_at(1);
            format!("{}{rest}", f.to_uppercase())
        }
        _ => want.to_string(),
    };
    let mut expect = vec!["Back", want.as_str()];
    if again {
        // The long wording where it fits, else the short one.
        let long = names.contains(&long_again);
        expect.push(if short && !long {
            short_again
        } else {
            long_again
        });
    }
    for e in &expect {
        assert!(
            names.contains(e),
            "{step} at {}px: no {e:?} button in the bar: {names:?}",
            size.x
        );
    }
    assert_eq!(
        buttons.len(),
        expect.len(),
        "{step} at {}px: the bar's buttons: {names:?}",
        size.x
    );
    for (label, r) in &buttons {
        assert!(
            window.contains_rect(*r) && r.left() >= rail - 0.5 && r.width() >= 40.0,
            "{step} at {}px: {label:?} {r:?} is not whole inside the window right of the rail",
            size.x
        );
    }
    for (i, (a, ra)) in buttons.iter().enumerate() {
        for (b, rb) in &buttons[i + 1..] {
            assert!(
                !ra.intersects(*rb),
                "{step} at {}px: {a:?} {ra:?} overlaps {b:?} {rb:?}",
                size.x
            );
        }
    }
}

/// Back and the primary button are fully visible on every Measure step (the three
/// spots, each unmeasured, measuring and measured; the two close-mic sweeps; done) at
/// phone widths and the desktop width.
#[test]
fn every_measure_step_shows_back_and_its_primary_button_whole() {
    for (w, hgt) in [(420.0f32, 860.0f32), (360.0, 800.0), (1280.0, 720.0)] {
        let size = Vec2::new(w, hgt);
        let dir = test_dir();
        let (mut h, close) = at_measure(size, false, &dir);
        let mut measuring_seen = 0;
        for spot in 1..=3 {
            if spot > 1 {
                click(&mut h, "Next spot");
            }
            h.run_steps(2);
            check_bar(
                &h,
                size,
                &format!("spot {spot} unmeasured"),
                &format!("Measure spot {spot}"),
                false,
            );
            click(&mut h, &format!("Measure spot {spot}"));
            while h.state().is_measuring() {
                h.step();
                if h.state().is_measuring() {
                    check_bar(
                        &h,
                        size,
                        &format!("spot {spot} measuring"),
                        "Measuring…",
                        false,
                    );
                    measuring_seen += 1;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert_eq!(h.state().error_message(), None);
            h.run_steps(2);
            let want = if spot < 3 {
                "Next spot"
            } else {
                "Measure left speaker up close"
            };
            check_bar(&h, size, &format!("spot {spot} measured"), want, true);
        }
        assert!(measuring_seen > 0, "a measuring frame was checked");
        close.store(true, Ordering::SeqCst);
        click_close_mic(&mut h, "left", size);
        step_until(&mut h, |s| !s.is_measuring());
        h.run_steps(2);
        check_bar(
            &h,
            size,
            "left up close measured",
            "Measure right speaker up close",
            true,
        );
        click_close_mic(&mut h, "right", size);
        step_until(&mut h, |s| !s.is_measuring());
        h.run_steps(2);
        check_bar(&h, size, "right up close measured", "Next: Review", true);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Click the bar's close-mic button for `side` under its wording at this width.
fn click_close_mic(h: &mut Harness<'_, FlatfieldApp>, side: &str, size: Vec2) {
    if size.x < 400.0 {
        click(
            h,
            &format!("{} speaker up close", side[..1].to_uppercase() + &side[1..]),
        );
    } else {
        click(h, &format!("Measure {side} speaker up close"));
    }
}

/// Owner 2026-12-07: a close-mic sweep the app could not hear, then "Try again", played
/// the whole spot again (left, right, both) before the close-mic step. It must repeat
/// only that speaker's close-mic sweep, then carry on.
#[test]
fn try_again_after_a_missed_close_mic_sweep_repeats_only_that_sweep() {
    for (w, hgt) in [(1280.0f32, 800.0f32), (360.0, 800.0)] {
        let size = Vec2::new(w, hgt);
        let dir = test_dir();
        let probe = Arc::new(Probe::default());
        let (mut h, close) = at_close_mic_probed(size, false, &dir, probe.clone());
        // A spot plays full sweeps; the close-mic check and take are both shorter.
        let spot_stream = ear_session().plays.iter().map(|p| p.played).max().unwrap();
        close.store(true, Ordering::SeqCst);
        for (side, channel) in [("left", 0), ("right", 1)] {
            let who = side[..1].to_uppercase() + &side[1..];
            probe.deaf.store(true, Ordering::SeqCst);
            click_close_mic(&mut h, side, size);
            step_until(&mut h, |s| !s.is_measuring());
            probe.deaf.store(false, Ordering::SeqCst);
            let error = h.state().error_message().expect("the sweep was not heard");
            println!("{w}px {side}: {error}");
            assert_eq!(h.state().close_mic_next(), Some(who.clone()));
            probe.take();
            h.run_steps(2);
            let again = h.get_by_label("Try again").rect();
            assert!(
                egui::Rect::from_min_size(egui::Pos2::ZERO, size).contains_rect(again),
                "Try again {again:?} is whole inside the {w}px window"
            );

            click(&mut h, "Try again");
            step_until(&mut h, |s| !s.is_measuring());
            let played = probe.take();
            println!("{w}px {side}, after Try again: {played:?}");
            assert!(!played.is_empty());
            for p in &played {
                assert!(
                    p.channel == channel && p.also.is_empty() && p.played < spot_stream,
                    "Try again must replay only the {side} close-mic sweep: {played:?}"
                );
            }
            assert_eq!(h.state().error_message(), None);
            assert_eq!(h.state().close_mic_curves().len(), channel + 1);
        }
        assert_eq!(h.state().close_mic_next(), None, "then on to Review");

        // While the failed close-mic sweep shows, the bar offers only that sweep: no
        // "Measure this spot again" beside it to press by mistake.
        let dir2 = test_dir();
        let probe = Arc::new(Probe::default());
        let (mut h, close) = at_close_mic_probed(size, false, &dir2, probe.clone());
        close.store(true, Ordering::SeqCst);
        probe.deaf.store(true, Ordering::SeqCst);
        click_close_mic(&mut h, "left", size);
        step_until(&mut h, |s| !s.is_measuring());
        assert!(h.state().error_message().is_some(), "not heard");
        h.run_steps(2);
        check_bar(
            &h,
            size,
            "left up close not heard",
            "Measure left speaker up close",
            false,
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }
}

/// The close-mic sweep is for the bass joined onto the ear reading only: the main sweep's
/// low start up to just past the highest join octave, with the main sweep's time on every
/// octave (so as much bass over the noise), one sweep per speaker, and it reads what the
/// full sweep reads where they are joined.
#[test]
fn the_close_mic_sweep_is_bass_only_with_the_full_sweeps_time_per_octave() {
    let dir = test_dir();
    let probe = Arc::new(Probe::default());
    let (mut h, close) = at_close_mic_probed(Vec2::new(1280.0, 800.0), false, &dir, probe.clone());
    probe.take();
    close.store(true, Ordering::SeqCst);
    for side in ["left", "right"] {
        click(&mut h, &format!("Measure {side} speaker up close"));
        step_until(&mut h, |s| !s.is_measuring());
        assert_eq!(h.state().error_message(), None);
    }
    while h.state().is_saving_session() {
        h.step();
    }
    let path = h.state().active_session_path().expect("autosaved");
    let session = flatfield_session::Session::open(path).unwrap().session;
    let sweeps = |close_mic: bool| -> Vec<_> {
        session
            .captures
            .iter()
            .filter(|c| c.entry.close_mic == close_mic)
            .filter_map(|c| Some((c.entry.target_label.clone(), c.entry.stimulus?.sweep)))
            .collect()
    };
    let main = sweeps(false)[0].1;
    let near = sweeps(true);
    let mut who: Vec<&str> = near.iter().map(|(l, _)| l.as_str()).collect();
    who.sort_unstable();
    assert_eq!(who, ["Left", "Right"], "one sweep per speaker");
    for (label, s) in &near {
        let secs = |s: &flatfield_session::SweepSpec| s.len_samples as f64 / s.sample_rate_hz;
        println!(
            "{label} up close: {}-{} Hz, {:.2} s; main sweep {}-{} Hz, {:.2} s",
            s.f1_hz,
            s.f2_hz,
            secs(s),
            main.f1_hz,
            main.f2_hz,
            secs(&main)
        );
        assert_eq!(s.f1_hz, main.f1_hz, "the main sweep's low start");
        // The join is at most CLOSE_MIC_MAX_HZ and uses the octave above it.
        let join_top = 2.0 * flatfield_app::CLOSE_MIC_MAX_HZ;
        assert!(
            s.f2_hz >= join_top * 1.2 && s.f2_hz <= join_top * 1.5,
            "just past the join: {} Hz",
            s.f2_hz
        );
        // A log sweep's signal over the noise at a frequency is its time per octave:
        // never less than the main sweep's, and no longer than that takes.
        let octaves = |s: &flatfield_session::SweepSpec| (s.f2_hz / s.f1_hz).log2();
        let per_octave = main.len_samples as f64 / octaves(&main);
        let need = per_octave * octaves(s);
        println!(
            "time per octave: main {:.0} samples over {:.2} octaves; up close {:.0} over {:.2} \
             ({} samples, {need:.0} needed)",
            per_octave,
            octaves(&main),
            s.len_samples as f64 / octaves(s),
            octaves(s),
            s.len_samples
        );
        assert!(
            s.len_samples as f64 >= need && s.len_samples as f64 <= need + 1024.0,
            "{} samples for {need:.0}",
            s.len_samples
        );
        // The second harmonic lands further ahead of the sound than the 0.1 s the bass
        // window opens early, so distortion is not read as bass.
        let h2 = secs(s) * 2f64.ln() / (s.f2_hz / s.f1_hz).ln();
        assert!(h2 > 0.12, "second harmonic only {h2:.3} s ahead");
    }

    // The same speaker through the full sweep: the same curve up to the join's top.
    let n = AtomicU64::new(100);
    let full = flatfield_audio::measure(
        &FakeBackend::with_closure(move |p| hear(p, Some(NEAR), n.fetch_add(1, Ordering::SeqCst))),
        flatfield_audio::MeasureRequest::new("Fake Output", "Fake UMIK-2"),
    )
    .unwrap();
    let full = flatfield_app::plot::MeasuredCurve::from_ir_band(&full.ir, None, main.f1_hz);
    let short = &h.state().close_mic_curves()[0].curve;
    let diffs: Vec<f64> = (0..full.freqs_hz.len())
        .filter(|&i| (300.0..=2.0 * flatfield_app::CLOSE_MIC_MAX_HZ).contains(&full.freqs_hz[i]))
        .map(|i| short.uncalibrated_db[i] - full.uncalibrated_db[i])
        .collect();
    let mean = diffs.iter().sum::<f64>() / diffs.len() as f64;
    let worst = diffs.iter().fold(0.0f64, |m, d| m.max((d - mean).abs()));
    println!("short vs full sweep, 300-2000 Hz: shape differs by at most {worst:.2} dB");
    assert!(worst < 1.0, "{worst}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Owner 2026-12-07: one sweep per speaker. The level comes from a short check of what
/// the mic hears up close, so the first sweep is kept, whether the mic hears the speaker
/// far louder than at the ears (textbook) or only a little (a speaker the mic cannot get
/// close to, where a sweep at a guessed level would be too quiet and played again). Never
/// louder than the spots' level, never into clipping. And the card says how long it takes.
#[test]
fn each_speaker_up_close_is_one_check_and_one_sweep_that_is_kept() {
    for faint in [false, true] {
        let dir = test_dir();
        let probe = Arc::new(Probe::default());
        let (mut h, close) =
            at_close_mic_probed(Vec2::new(1280.0, 800.0), false, &dir, probe.clone());
        h.run_steps(2);
        assert!(
            h.query_by_label_contains(
                "A quick level check, then one sweep: about 15 seconds with the countdown"
            )
            .is_some(),
            "the card says how long it takes"
        );
        probe.take();
        probe.faint.store(faint, Ordering::SeqCst);
        close.store(true, Ordering::SeqCst);
        let mut total = 0.0;
        for side in ["left", "right"] {
            click(&mut h, &format!("Measure {side} speaker up close"));
            step_until(&mut h, |s| !s.is_measuring());
            assert_eq!(h.state().error_message(), None);
            let plays = probe.take();
            assert_eq!(plays.len(), 2, "a level check and one sweep: {plays:?}");
            assert!(plays[0].played < 48_000, "the check is short: {plays:?}");
            assert!(
                plays[1].played > flatfield_audio::SweepPreset::CloseMic.params(FS, 1.0).len,
                "then the sweep: {plays:?}"
            );
            let heard: f64 = plays.iter().map(|p| p.recorded as f64 / FS).sum();
            let secs = heard + flatfield_app::DEFAULT_COUNTDOWN_S;
            println!(
                "{side} up close (faint={faint}): check {:.2} s + sweep {:.2} s + countdown = \
                 {secs:.1} s",
                plays[0].recorded as f64 / FS,
                plays[1].recorded as f64 / FS
            );
            assert!((11.0..=15.0).contains(&secs), "about 15 seconds: {secs}");
            total += secs;
        }
        println!("both speakers (faint={faint}): {total:.1} s with countdowns");
        while h.state().is_saving_session() {
            h.step();
        }
        let path = h.state().active_session_path().expect("autosaved");
        let session = flatfield_session::Session::open(path).unwrap().session;
        for c in session.captures.iter().filter(|c| c.entry.close_mic) {
            let level = c.entry.stimulus.unwrap().effective_level_dbfs;
            let spots = session
                .captures
                .iter()
                .find(|c| !c.entry.close_mic && c.entry.stimulus.is_some())
                .and_then(|c| c.entry.stimulus)
                .unwrap()
                .effective_level_dbfs;
            let peak = c.samples.iter().fold(0.0f32, |m, v| m.max(v.abs()));
            let peak = 20.0 * f64::from(peak).log10();
            println!(
                "{} (faint={faint}): sweep at {level:.1} dBFS (spots {spots:.1}), mic peak \
                 {peak:.1} dBFS",
                c.entry.target_label
            );
            assert!(level <= spots + 1e-9, "never louder than the spots played");
            assert!(peak < -3.0, "no clipping: {peak}");
            // Loud enough: on target, or as loud as the speaker was already played.
            assert!(
                (peak - -6.0).abs() < 3.0 || (level - spots).abs() < 1e-9,
                "as loud as it may be: {peak} dBFS at {level}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// The session's recordings as saved now.
fn saved(h: &mut Harness<'_, FlatfieldApp>) -> Vec<flatfield_session::SessionCapture> {
    while h.state().is_saving_session() {
        h.step();
    }
    let path = h.state().active_session_path().expect("autosaved");
    flatfield_session::Session::open(path)
        .unwrap()
        .session
        .captures
}

/// How strongly the mic heard a recording: its peak over the level it was played at, dB.
fn heard_db(c: &flatfield_session::SessionCapture) -> f64 {
    let peak = c.samples.iter().fold(1e-12f32, |m, x| m.max(x.abs()));
    20.0 * f64::from(peak).log10() - c.entry.stimulus.unwrap().effective_level_dbfs
}

fn card_says_speaker(h: &Harness<'_, FlatfieldApp>) -> bool {
    h.query_by_label_contains("Hold the mic about 2 cm")
        .is_some()
}

/// Press `button`, then do what the screen says before the first sound: put the mic at the
/// speaker if the card asks for that, else leave it at the spot. The card must not
/// change while it records.
fn press_and_follow_the_card(
    h: &mut Harness<'_, FlatfieldApp>,
    probe: &Probe,
    close: &AtomicBool,
    button: &str,
) {
    probe.hold.store(true, Ordering::SeqCst);
    click(h, button);
    h.run_steps(2);
    assert!(h.state().is_measuring(), "{button} measures");
    let at_speaker = card_says_speaker(h);
    close.store(at_speaker, Ordering::SeqCst);
    probe.hold.store(false, Ordering::SeqCst);
    while h.state().is_measuring() {
        assert_eq!(
            card_says_speaker(h),
            at_speaker,
            "{button}: the card changed where the mic goes while recording"
        );
        h.step();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    h.run_steps(2);
}

/// Owner 2026-12-07: a close-mic sweep the app could not hear, then "Try again", recorded a
/// whole spot while the card still said to hold the mic 2 cm from the left speaker, and
/// that replaced the spot's takes. Here the person does exactly what the card says before
/// every sound: no spot is ever recorded at a speaker, a close-mic sweep never touches a
/// spot's takes, and measuring a spot never touches the close-mic takes.
#[test]
fn no_spot_is_recorded_while_the_card_sends_the_mic_to_a_speaker() {
    for (w, hgt) in [(1280.0f32, 800.0f32), (360.0, 800.0)] {
        let size = Vec2::new(w, hgt);
        let dir = test_dir();
        let probe = Arc::new(Probe::default());
        let (mut h, close) = at_close_mic_probed(size, false, &dir, probe.clone());
        let at_ears = saved(&mut h);
        let ear_db = at_ears
            .iter()
            .filter(|c| c.entry.spot_index.is_some())
            .map(heard_db)
            .fold(f64::NEG_INFINITY, f64::max);
        let spot_again = if w < 400.0 {
            "Spot 3 again"
        } else {
            "Measure spot 3 again"
        };
        let left = if w < 400.0 {
            "Left speaker up close"
        } else {
            "Measure left speaker up close"
        };
        let right = if w < 400.0 {
            "Right speaker up close"
        } else {
            "Measure right speaker up close"
        };
        let kinds =
            |c: &[flatfield_session::SessionCapture], close_mic: bool| -> Vec<(String, Vec<f32>)> {
                let mut v: Vec<_> = c
                    .iter()
                    .filter(|c| c.entry.close_mic == close_mic && c.entry.stimulus.is_some())
                    .map(|c| (c.entry.file.clone(), c.samples.clone()))
                    .collect();
                v.sort_by(|a, b| a.0.cmp(&b.0));
                v
            };
        let check = |c: &[flatfield_session::SessionCapture], step: &str| {
            for c in c.iter().filter(|c| c.entry.stimulus.is_some()) {
                let db = heard_db(c) - ear_db;
                if c.entry.close_mic {
                    assert_eq!(c.entry.spot_index, None, "{step}: {}", c.entry.file);
                    assert!(
                        db > 15.0,
                        "{step}: {} at the ears ({db:.0} dB)",
                        c.entry.file
                    );
                } else {
                    assert!(c.entry.spot_index.is_some(), "{step}: {}", c.entry.file);
                    assert!(
                        db < 10.0,
                        "{w}px {step}: spot take {} was recorded at a speaker ({db:.0} dB over the ears)",
                        c.entry.file
                    );
                }
            }
        };
        check(&at_ears, "the three spots");

        // The owner's sequence: the left speaker up close is not heard, then Try again.
        probe.deaf.store(true, Ordering::SeqCst);
        press_and_follow_the_card(&mut h, &probe, &close, left);
        assert_eq!(h.state().error_message(), Some(NOT_HEARD));
        probe.deaf.store(false, Ordering::SeqCst);
        press_and_follow_the_card(&mut h, &probe, &close, "Try again");
        assert_eq!(h.state().error_message(), None);
        let now = saved(&mut h);
        check(&now, "Try again after the left sweep");
        assert_eq!(
            kinds(&now, false),
            kinds(&at_ears, false),
            "spot takes untouched"
        );
        let near = kinds(&now, true);
        assert_eq!(near.len(), 1);

        // The spot measured again from the close-mic step: the card is that spot's.
        press_and_follow_the_card(&mut h, &probe, &close, spot_again);
        assert_eq!(h.state().error_message(), None);
        let now = saved(&mut h);
        check(&now, "spot 3 again");
        assert_eq!(kinds(&now, true), near, "close-mic takes untouched");

        // The same, not heard, then Try again: still the spot's card.
        probe.deaf.store(true, Ordering::SeqCst);
        press_and_follow_the_card(&mut h, &probe, &close, spot_again);
        assert!(h.state().error_message().is_some());
        assert!(
            !card_says_speaker(&h),
            "Try again records the spot, so the card must not send the mic to a speaker"
        );
        probe.deaf.store(false, Ordering::SeqCst);
        press_and_follow_the_card(&mut h, &probe, &close, "Try again");
        assert_eq!(h.state().error_message(), None);
        let spots = saved(&mut h);
        check(&spots, "spot 3, Try again");
        assert_eq!(kinds(&spots, true), near, "close-mic takes untouched");

        press_and_follow_the_card(&mut h, &probe, &close, right);
        assert_eq!(h.state().error_message(), None);
        let now = saved(&mut h);
        check(&now, "right up close");
        assert_eq!(
            kinds(&now, false),
            kinds(&spots, false),
            "spot takes untouched"
        );
        assert_eq!(kinds(&now, true).len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Owner 2026-12-07: a sweep that is not heard is played again louder without asking
/// anything; the person is asked only after the loudest safe try is not heard either, and
/// no try is ever louder than that.
#[test]
fn a_sweep_not_heard_is_tried_louder_by_itself_and_never_past_the_safe_level() {
    let size = Vec2::new(1280.0, 800.0);
    let dir = test_dir();
    let probe = Arc::new(Probe::default());
    let (mut h, close) = at_measure_probed(size, false, &dir, probe.clone());
    // As if the Level step had settled well under the app's hard ceiling.
    h.state_mut().set_level_dbfs(-28.0);
    let level = h.state().level_dbfs();
    let ceiling = flatfield_audio::DEFAULT_CEILING_DBFS;
    assert!(level < ceiling - 8.0, "room to turn up: {level}");
    let loudest = |p: &[Play]| p.iter().fold(f64::NEG_INFINITY, |m, p| m.max(p.peak_dbfs));

    // Never heard: asked once, after the loudest safe try.
    probe.take();
    probe.deaf.store(true, Ordering::SeqCst);
    click(&mut h, "Measure spot 1");
    let mut noted = false;
    while h.state().is_measuring() {
        assert_eq!(
            h.state().error_message(),
            None,
            "not asked while still trying"
        );
        h.step();
        noted |= h.query_by_label(LOUDER_NOTE).is_some();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    probe.deaf.store(false, Ordering::SeqCst);
    let plays = probe.take();
    assert_eq!(h.state().error_message(), Some(NOT_HEARD));
    assert!(noted, "the status says it is trying louder");
    println!(
        "spot never heard: from {level:.1} dBFS, loudest {:.1} dBFS, {} plays",
        loudest(&plays),
        plays.len()
    );
    assert!(loudest(&plays) > level + 6.0 - 0.1, "it was turned up");
    assert!(loudest(&plays) <= ceiling + 0.01, "{}", loudest(&plays));
    assert_eq!(
        h.state().level_dbfs(),
        level,
        "nothing heard, nothing changed"
    );

    // Heard only louder: measured with no prompt and no extra step. A spot not heard is
    // tried three times at each level, so these three silent recordings are the first.
    probe.deaf_plays.store(3, Ordering::SeqCst);
    click(&mut h, "Try again");
    step_until(&mut h, |s| !s.is_measuring());
    let plays = probe.take();
    assert_eq!(h.state().error_message(), None);
    assert!(h.state().spot_measurement(0).is_some());
    let heard_at = h.state().level_dbfs();
    println!("spot heard on the louder try: {level:.1} -> {heard_at:.1} dBFS");
    assert!(heard_at > level + 5.9 && heard_at <= ceiling + 0.01);
    assert!(loudest(&plays) <= ceiling + 0.01);

    // Later spots: never louder than the level the first one proved.
    click(&mut h, "Next spot");
    probe.deaf.store(true, Ordering::SeqCst);
    click(&mut h, "Measure spot 2");
    step_until(&mut h, |s| !s.is_measuring());
    probe.deaf.store(false, Ordering::SeqCst);
    let plays = probe.take();
    assert_eq!(h.state().error_message(), Some(NOT_HEARD));
    assert!(loudest(&plays) <= heard_at + 0.01, "{}", loudest(&plays));
    for spot in 2..=3 {
        if spot == 3 {
            click(&mut h, "Next spot");
        }
        click(
            &mut h,
            if spot == 2 {
                "Try again"
            } else {
                "Measure spot 3"
            },
        );
        step_until(&mut h, |s| !s.is_measuring());
        assert_eq!(h.state().error_message(), None);
    }
    probe.take();
    close.store(true, Ordering::SeqCst);

    // Up close, never heard: asked once, and never louder than the spots played.
    probe.deaf.store(true, Ordering::SeqCst);
    click(&mut h, "Measure left speaker up close");
    step_until(&mut h, |s| !s.is_measuring());
    probe.deaf.store(false, Ordering::SeqCst);
    let plays = probe.take();
    println!(
        "close mic never heard: {:?}",
        plays
            .iter()
            .map(|p| p.peak_dbfs.round())
            .collect::<Vec<_>>()
    );
    assert_eq!(h.state().error_message(), Some(NOT_HEARD));
    assert!(
        (loudest(&plays) - heard_at).abs() < 0.1,
        "tried the loudest safe level"
    );

    // The first check and sweep not heard: measured anyway, with nothing to press.
    probe.deaf_plays.store(2, Ordering::SeqCst);
    click(&mut h, "Try again");
    step_until(&mut h, |s| !s.is_measuring());
    let plays = probe.take();
    assert_eq!(h.state().error_message(), None);
    assert_eq!(h.state().close_mic_curves().len(), 1);
    assert!(plays.len() >= 4, "{plays:?}");
    assert!(loudest(&plays) <= heard_at + 0.01);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Heard only 12 dB louder: measured all the same, with nothing to press.
#[test]
fn a_sweep_heard_only_12_db_louder_needs_no_step() {
    let dir = test_dir();
    let probe = Arc::new(Probe::default());
    let (mut h, _) = at_measure_probed(Vec2::new(1280.0, 800.0), false, &dir, probe.clone());
    h.state_mut().set_level_dbfs(-28.0);
    probe.take();
    // Three tries at the first level and three 6 dB louder are not heard.
    probe.deaf_plays.store(6, Ordering::SeqCst);
    click(&mut h, "Measure spot 1");
    while h.state().is_measuring() {
        assert_eq!(h.state().error_message(), None, "never asked");
        h.step();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert_eq!(h.state().error_message(), None);
    assert!(h.state().spot_measurement(0).is_some());
    assert!(
        (h.state().level_dbfs() + 16.0).abs() < 1e-9,
        "{}",
        h.state().level_dbfs()
    );
    let loudest = probe
        .take()
        .iter()
        .fold(f64::NEG_INFINITY, |m, p| m.max(p.peak_dbfs));
    assert!(
        loudest <= flatfield_audio::DEFAULT_CEILING_DBFS + 0.01,
        "{loudest}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wrong_speaker_close_mic_is_refused_and_valid_shapes_kept() {
    let dir = test_dir();
    let probe = Arc::new(Probe::default());
    let (mut h, close) = at_close_mic_probed(Vec2::new(1280.0, 800.0), false, &dir, probe.clone());
    close.store(true, Ordering::SeqCst);
    probe.wrong_speaker.store(true, Ordering::SeqCst);

    click(&mut h, "Measure left speaker up close");
    step_until(&mut h, |s| !s.is_measuring());
    let msg = h
        .state()
        .error_message()
        .expect("wrong speaker should refuse")
        .to_string();
    assert!(
        msg.contains("Left"),
        "expected message naming Left speaker, got: {msg}"
    );
    assert!(h.state().close_mic_curves().is_empty(), "not kept");
    assert_eq!(h.state().close_mic_next().as_deref(), Some("Left"));

    // Clean control (plus scalar gain difference) succeeds.
    probe.wrong_speaker.store(false, Ordering::SeqCst);
    click(&mut h, "Try again");
    step_until(&mut h, |s| !s.is_measuring());
    assert_eq!(h.state().error_message(), None);
    assert_eq!(h.state().close_mic_curves().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn close_mic_can_be_skipped_after_failure_and_restores_on_reopen() {
    let dir = test_dir();
    let probe = Arc::new(Probe::default());
    let (mut h, close) = at_close_mic_probed(Vec2::new(1280.0, 800.0), false, &dir, probe.clone());
    close.store(true, Ordering::SeqCst);
    probe.wrong_speaker.store(true, Ordering::SeqCst);

    click(&mut h, "Measure left speaker up close");
    step_until(&mut h, |s| !s.is_measuring());
    click(&mut h, "Try again");
    step_until(&mut h, |s| !s.is_measuring());
    click(&mut h, "Try again");
    step_until(&mut h, |s| !s.is_measuring());

    assert!(h.state().error_message().is_some());
    assert!(
        h.query_by_label("Continue without it").is_some(),
        "expected Continue without it button after close-mic failure"
    );
    assert!(
        h.query_by_label_contains("If you continue, the deepest bass is left as it is.")
            .is_some(),
        "expected plain-language loss line"
    );

    click(&mut h, "Continue without it");
    step_until(&mut h, |s| s.solved_review().is_some());
    assert_eq!(h.state().close_mic_next(), None);
    assert!(h.state().step_ticked(Screen::Review));
    let before = h.state().solved_review().expect("solved").clone();

    h.state_mut().finish_autosave();
    let path = h.state().active_session_path().expect("autosaved");

    // Reopen into a fresh instance and verify identical skipped state & correction.
    let probe2 = Arc::new(Probe::default());
    let (mut h2, _) = at_measure_probed(Vec2::new(1280.0, 800.0), false, &dir, probe2);
    h2.state_mut().open_session(path);
    step_until(&mut h2, |s| s.solved_review().is_some());
    assert_eq!(h2.state().close_mic_next(), None);
    assert!(h2.state().step_ticked(Screen::Review));
    let after = h2.state().solved_review().expect("reopened solve");
    assert_eq!(before.primary.correction, after.primary.correction);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Offscreen wgpu renders at 1280 and 390 wide for every new bad-takes message.
#[test]
#[ignore = "writes screenshots"]
fn badtakes_screenshots() {
    let out = std::env::var_os("FLATFIELD_SHOTS")
        .map_or_else(|| PathBuf::from("/tmp/badtakes-shots"), PathBuf::from);
    std::fs::create_dir_all(&out).unwrap();

    for (w, hgt) in [(1280.0f32, 800.0f32), (390.0f32, 844.0f32)] {
        let wi = w as usize;
        // 1. Wrong-speaker close-mic error + "Continue without it" + loss line.
        {
            let dir = test_dir();
            let probe = Arc::new(Probe::default());
            let (mut h, close) = at_close_mic_probed(Vec2::new(w, hgt), true, &dir, probe.clone());
            close.store(true, Ordering::SeqCst);
            probe.wrong_speaker.store(true, Ordering::SeqCst);
            h.get_all_by_role(egui::Role::Button)
                .find(|n| {
                    n.accesskit_node()
                        .label()
                        .is_some_and(|l| l.contains("up close"))
                })
                .expect("close-mic button")
                .click();
            step_until(&mut h, |s| !s.is_measuring());
            assert!(
                h.state()
                    .error_message()
                    .is_some_and(|m| m.contains("doesn't match")),
                "expected wrong speaker error, got {:?}",
                h.state().error_message()
            );
            h.run_steps(3);
            let f = out.join(format!("wrong-speaker-{wi}.png"));
            h.render().expect("render").save(&f).unwrap();
            println!("saved {}", f.display());
            drop(h);
            let _ = std::fs::remove_dir_all(&dir);
        }

        // 2. "No sound heard" error banner (chirps intact, sweep silenced).
        {
            let dir = test_dir();
            let probe = Arc::new(Probe::default());
            let (mut h, _) = at_measure_probed(Vec2::new(w, hgt), true, &dir, probe.clone());
            probe.zero_sweep_body.store(true, Ordering::SeqCst);
            h.get_all_by_role(egui::Role::Button)
                .find(|n| {
                    n.accesskit_node()
                        .label()
                        .is_some_and(|l| l.to_lowercase().contains("spot 1"))
                })
                .expect("spot 1 button")
                .click();
            step_until(&mut h, |s| !s.is_measuring());
            assert!(
                h.state()
                    .error_message()
                    .is_some_and(|m| m.contains("No sound heard")),
                "expected No sound heard, got {:?}",
                h.state().error_message()
            );
            h.run_steps(3);
            let f = out.join(format!("no-sound-{wi}.png"));
            h.render().expect("render").save(&f).unwrap();
            println!("saved {}", f.display());
            drop(h);
            let _ = std::fs::remove_dir_all(&dir);
        }

        // 3. Clipped-sweep quieter retake note visible during measurement.
        {
            let dir = test_dir();
            let probe = Arc::new(Probe::default());
            let (mut h, _) = at_measure_probed(Vec2::new(w, hgt), true, &dir, probe.clone());
            probe.clip_plays.store(1, Ordering::SeqCst);
            h.get_all_by_role(egui::Role::Button)
                .find(|n| {
                    n.accesskit_node()
                        .label()
                        .is_some_and(|l| l.to_lowercase().contains("spot 1"))
                })
                .expect("spot 1 button")
                .click();
            step_until(&mut h, |s| {
                s.loop_view_of(0).is_some_and(|v| !v.notes.is_empty()) || !s.is_measuring()
            });
            probe.hold.store(true, Ordering::SeqCst);
            h.run_steps(3);
            let f = out.join(format!("clipped-note-{wi}.png"));
            h.render().expect("render").save(&f).unwrap();
            println!("saved {}", f.display());
            probe.hold.store(false, Ordering::SeqCst);
            step_until(&mut h, |s| !s.is_measuring());
            drop(h);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
