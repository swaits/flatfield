//! The close-mic bass step (owner 2026-12-05): when a laptop's bass is too quiet to
//! measure at the ears, Measure asks, after the three spots, "Hold the mic about 2 cm
//! from the left speaker — a finger's width — pointing at the grille", then the right,
//! beside a drawing of the laptop from above with that speaker marked, one sweep each in the same card; each
//! speaker's curves then take their bass from that sweep, level-matched, so the bass the
//! ears could not hear over the room is measured and drawn. The step is saved with the
//! session and comes back on reopening it.

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::{FlatfieldApp, Screen};
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, PlayRecordRequest, RecordRequest,
    Result, StreamConfigDesc,
};
use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::sim::{Rng, SimSystem};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const CAL: &str = include_str!("fixtures/umik2_8107550.txt");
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
}

/// What the fake played, and a switch that makes it record silence while set (the app
/// "couldn't hear" its chirp).
#[derive(Default)]
struct Probe {
    log: Mutex<Vec<Play>>,
    deaf: AtomicBool,
    /// Up close the mic hears only ~11 dB more than the sim's textbook 28 dB less
    /// 20 dB: what the owner's laptop did on 2026-12-07.
    faint: AtomicBool,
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
        y
    }
}

impl Backend for Laptop {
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
        let mut play = Play {
            channel: req.output_channel,
            also: req.also_output_channels.clone(),
            played: req.stimulus.len(),
            recorded: 0,
        };
        let mut cap = self.measure.play_record(o, i, req)?;
        play.recorded = cap.samples.len();
        self.probe.log.lock().unwrap().push(play);
        if self.probe.deaf.load(Ordering::SeqCst) {
            cap.samples.fill(0.0);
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
        std::thread::yield_now();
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
    let (flag, n, seen) = (close.clone(), AtomicU64::new(0), probe.clone());
    let backend = Arc::new(Laptop {
        level,
        probe,
        measure: FakeBackend::with_closure(move |p| {
            let near = if seen.faint.load(Ordering::SeqCst) {
                NEAR / 10.0
            } else {
                NEAR
            };
            hear(
                p,
                flag.load(Ordering::SeqCst).then_some(near),
                n.fetch_add(1, Ordering::SeqCst) + 1,
            )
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
    h.state_mut().load_cal_bytes("8107550.txt", CAL.as_bytes());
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
    at_close_mic_probed(size, wgpu, dir, Arc::default())
}

fn at_close_mic_probed(
    size: Vec2,
    wgpu: bool,
    dir: &std::path::Path,
    probe: Arc<Probe>,
) -> (Harness<'static, FlatfieldApp>, Arc<AtomicBool>) {
    let (mut h, close) = at_measure_probed(size, wgpu, dir, probe);
    for spot in 1..=3 {
        if spot > 1 {
            click(&mut h, "Next spot");
        }
        click(&mut h, &format!("Measure spot {spot}"));
        step_until(&mut h, |s| !s.is_measuring());
        assert_eq!(h.state().error_message(), None);
    }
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

/// Offscreen wgpu renders (never a window) of the close-mic step at 420x860 and
/// 1280x720, to `FLATFIELD_SHOTS` (else `target/chart-shots`).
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
    for (w, hgt) in [(420.0f32, 860.0f32), (1280.0, 720.0)] {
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
/// button's words; `again` whether "Measure this spot again" sits beside it.
fn check_bar(h: &Harness<'_, FlatfieldApp>, size: Vec2, step: &str, want: &str, again: bool) {
    let window = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
    let rail = if size.x < 1100.0 { 64.0 } else { 272.0 };
    let buttons = bar_buttons(h, size);
    let names: Vec<&str> = buttons.iter().map(|(l, _)| l.as_str()).collect();
    // Under about 400 px the two long wordings are the short ones, unless there is room
    // (no "Measure again" beside the primary button).
    let short = size.x < 400.0;
    let room = !again && names.contains(&want);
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
        let long = names.contains(&"Measure this spot again");
        expect.push(if short && !long {
            "Measure again"
        } else {
            "Measure this spot again"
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
        let spot_stream = probe.take().iter().map(|p| p.played).max().unwrap();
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
        flatfield_audio::MeasureRequest::new("Fake Output", "Fake UMIK-1"),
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
/// far louder than at the ears (textbook) or only a little (the owner's laptop, where the
/// sweep was played, found too quiet and played again). Never louder than the spots'
/// level, never into clipping. And the card says how long it takes.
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
