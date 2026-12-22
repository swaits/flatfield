//! Every state of Level and Measure at 1280, 960 and 390 wide: one instruction (the
//! page's largest words besides its title), no engine words, nothing past the window;
//! the time left only ever falls and lands near the real length of a spot; a laptop's
//! own microphone is refused for the Laptop setup. With FLATFIELD_SHOTS set, each state
//! is also saved as an image there.

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::{FlatfieldApp, RecentSessions, Screen, ThemeMode};
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, PlayRecordRequest, RecordRequest,
    Result, StreamConfigDesc,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const CAL: &str = include_str!("../fixtures/umik2_8199999.txt");

/// Words of the engine, never on screen.
const BANNED: &[&str] = &[
    "round",
    "loop",
    "solve",
    "solving",
    "candidate",
    "deconvolution",
    "capture",
    "xrun",
    "node",
    "backend",
    "rms",
];

type H = Harness<'static, FlatfieldApp>;

/// A fake whose microphone can go deaf, vanish or fail, and that logs what it recorded.
struct Rig {
    devs: Mutex<Vec<DeviceInfo>>,
    inner: FakeBackend,
    /// Sweeps: a laptop whose bass is under the room's noise at the ears.
    measure: FakeBackend,
    deaf: AtomicBool,
    fail: Mutex<Option<&'static str>>,
    recorded_s: Mutex<f64>,
}

impl Backend for Rig {
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        Ok(self.devs.lock().unwrap().clone())
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        match *self.fail.lock().unwrap() {
            Some("nomic") => return Err(flatfield_audio::AudioError::DeviceNotFound(i.into())),
            Some(m) => return Err(flatfield_audio::AudioError::Backend(m.into())),
            None => {}
        }
        let mut cap = self.measure.play_record(o, i, req)?;
        *self.recorded_s.lock().unwrap() += cap.samples.len() as f64 / 48_000.0;
        if self.deaf.load(Ordering::SeqCst) {
            cap.samples.fill(0.0);
        }
        Ok(cap)
    }
    fn record(&self, i: &str, req: RecordRequest) -> Result<Capture> {
        self.inner.record(i, req)
    }
    fn play_loop(
        &self,
        o: &str,
        i: &str,
        req: LoopStreamRequest,
        on_chunk: &mut dyn FnMut(&[f64]),
    ) -> Result<()> {
        let deaf = self.deaf.load(Ordering::SeqCst);
        self.inner.play_loop(o, i, req, &mut |c: &[f64]| {
            if deaf {
                on_chunk(&vec![0.0; c.len()]);
            } else {
                on_chunk(c);
            }
        })
    }
}

/// What the mic hears of `played`: a laptop's speakers, their bass gone under 400 Hz, at
/// the ears 12 dB down with low room rumble; up close 28 dB louder, without the room.
fn hear(played: &[f64], near: bool, k: u64) -> Vec<f64> {
    use flatfield_dsp::biquad::{Cascade, FilterSpec};
    use flatfield_dsp::sim::{Rng, SimSystem};
    let fs = 48_000.0;
    let mut sys = SimSystem::laptop(fs);
    sys.speaker = Cascade::from_specs(
        &[
            FilterSpec::Highpass { f0: 400.0, q: 0.7 },
            FilterSpec::Lowpass {
                f0: 18_000.0,
                q: 0.7,
            },
        ],
        fs,
    );
    sys.snr_db = None;
    sys.gain *= 0.25;
    sys.seed = k;
    if near {
        sys.gain *= 25.0;
        sys.room_modes = Cascade::default();
    }
    let mut y = sys.run(played, 48_000);
    let mut rng = Rng::new(k);
    let a = 1.0 - (-std::f64::consts::TAU * 200.0 / fs).exp();
    let (mut l1, mut l2) = (0.0, 0.0);
    for v in &mut y {
        l1 += a * (rng.gaussian() - l1);
        l2 += a * (l1 - l2);
        *v += 0.25 * (0.3 * l2 + 3e-5 * rng.gaussian());
    }
    y
}

pub(crate) fn dev(name: &str, desc: Option<&str>, input: bool) -> DeviceInfo {
    DeviceInfo {
        name: name.into(),
        is_input: input,
        is_output: !input,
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
        card_desc: desc.map(Into::into),
    }
}

fn laptop(mic: DeviceInfo) -> Vec<DeviceInfo> {
    vec![
        dev("front:CARD=PCH,DEV=0", Some("HDA Intel PCH"), false),
        mic,
    ]
}

fn umik(model: &str) -> DeviceInfo {
    dev(&format!("front:CARD={model},DEV=0"), Some(model), true)
}

fn rig(devs: Vec<DeviceInfo>, gain: f64, size: Vec2) -> (H, Arc<Rig>) {
    let mut inner = FakeBackend::delay_gain(240, gain);
    inner.ambient = (0..48_000)
        .map(|i| 1e-4 * ((i * 7919 % 1000) as f64 / 500.0 - 1.0))
        .collect();
    let near = Arc::new(AtomicBool::new(false));
    let (n, k) = (near.clone(), std::sync::atomic::AtomicU64::new(0));
    let back = Arc::new(Rig {
        devs: Mutex::new(devs),
        inner,
        measure: FakeBackend::with_closure(move |p| {
            hear(
                p,
                n.load(Ordering::SeqCst),
                k.fetch_add(1, Ordering::SeqCst) + 1,
            )
        }),
        deaf: AtomicBool::new(false),
        fail: Mutex::new(None),
        recorded_s: Mutex::new(0.0),
    });
    let b = back.clone();
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "flatfield-measure-screens-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let mut h = Harness::builder()
        .with_size(size)
        .with_render_cursor(false)
        .wgpu()
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, b, false);
            a.set_cal_store(None);
            a.set_countdown_s(0.0);
            a.set_session_store(
                Some(dir.join("sessions")),
                Some(RecentSessions::at(dir.join("recent.json"))),
            );
            a.set_theme_mode(ThemeMode::Dark);
            a
        });
    until(&mut h, 60, |s| !s.devices_loading());
    (h, back)
}

fn until(h: &mut H, secs: u64, cond: impl Fn(&FlatfieldApp) -> bool) -> bool {
    let t = std::time::Instant::now();
    while !cond(h.state()) {
        h.step();
        std::thread::sleep(std::time::Duration::from_millis(5));
        if t.elapsed().as_secs() > secs {
            return false;
        }
    }
    h.run_steps(2);
    true
}

fn press(h: &mut H, label: &str) {
    h.query_all_by_label(label)
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no {label} button"))
        .click();
    h.run_steps(3);
}

fn enabled(h: &H, label: &str) -> bool {
    h.query_all_by_label(label).any(|n| {
        n.accesskit_node().role() == egui::Role::Button && !n.accesskit_node().is_disabled()
    })
}

/// Every text shape drawn: its words, size and where.
fn texts(h: &H) -> Vec<(String, f32, egui::Rect)> {
    fn walk(s: &egui::Shape, out: &mut Vec<(String, f32, egui::Rect)>) {
        match s {
            egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
            egui::Shape::Text(t) => {
                let size = t
                    .galley
                    .job
                    .sections
                    .first()
                    .map_or(0.0, |s| s.format.font_id.size);
                let r = t.galley.mesh_bounds.translate(t.pos.to_vec2());
                out.push((t.galley.text().to_string(), size, r));
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for c in &h.output().shapes {
        walk(&c.shape, &mut out);
    }
    out.retain(|t| !t.0.trim().is_empty());
    out
}

pub(super) fn assert_primary(h: &H, label: &str) {
    let button = h.get_by_label(label).rect();
    let amber = flatfield_app::theme::Tokens::dark().accent;
    let fills: Vec<_> = h
        .output()
        .shapes
        .iter()
        .filter_map(|c| match &c.shape {
            egui::Shape::Rect(r)
                if r.fill == amber
                    && r.rect.height() >= flatfield_app::theme::MIN_HIT_TARGET
                    && r.rect.width() >= 60.0 =>
            {
                Some(r.rect)
            }
            _ => None,
        })
        .collect();
    assert!(
        enabled(h, label) && fills.len() == 1 && fills[0].contains(button.center()),
        "{label} {button:?}, amber {fills:?}"
    );
}

/// At each width: check the page and save its image.
fn shot(h: &mut H, name: &str) {
    let out = std::env::var_os("FLATFIELD_SHOTS").map(PathBuf::from);
    for (w, hh) in [(1280.0, 800.0), (960.0, 600.0), (390.0, 844.0)] {
        h.set_size(Vec2::new(w, hh));
        h.run_steps(4);
        let all = texts(h);
        for (t, _, r) in &all {
            let lower = t.to_lowercase();
            for word in lower.split(|c: char| !c.is_alphanumeric()) {
                let bad = BANNED.iter().any(|b| word == *b || word == format!("{b}s"));
                assert!(!bad, "{name} at {w}: engine word {word:?} in {t:?}");
            }
            assert!(
                r.right() <= w + 0.5 && r.left() >= -0.5,
                "{name} at {w}: {t:?} runs off the window ({r:?})"
            );
        }
        // The page title and the one instruction are the largest words.
        let top = all.iter().map(|t| t.1).fold(0.0, f32::max);
        let big: Vec<&String> = all.iter().filter(|t| t.1 >= top).map(|t| &t.0).collect();
        let page = name.starts_with("level") || name.starts_with("measure");
        assert!(
            !page || big.len() == 2,
            "{name} at {w}: largest words {big:?}"
        );
        if name.starts_with("level") && name != "level-idle" && !h.state().is_level_running() {
            assert!(!all.iter().any(|(s, _, _)| s.contains("up to 2 minutes")));
        }
        if page {
            for line in big {
                if let Some((_, button)) = line.to_lowercase().split_once("press ") {
                    let button = button
                        .split([',', '.'])
                        .next()
                        .unwrap()
                        .trim_end_matches(" when you're ready");
                    let label = all
                        .iter()
                        .find(|(s, _, _)| s.eq_ignore_ascii_case(button))
                        .unwrap_or_else(|| panic!("{line} at {w} has no matching button"));
                    assert_primary(h, &label.0);
                    println!("primary {name}-{w}: {}", label.0);
                }
            }
        }
        if name == "connect-calibration" {
            let hint = "Or drop your miniDSP .txt file here";
            assert!(h.output().shapes.iter().any(|c|matches!(&c.shape,egui::Shape::Text(t) if t.galley.text()==hint && t.galley.rows.len()==1)), "{hint} must fit on one line at {w}");
        }
        if let Some(dir) = &out {
            std::fs::create_dir_all(dir).unwrap();
            let p = dir.join(format!("{name}-{w}.png"));
            h.render().expect("render").save(&p).unwrap();
        }
    }
    h.set_size(Vec2::new(1280.0, 800.0));
    h.run_steps(3);
}

fn to_level(h: &mut H) {
    press(h, "New measurement");
    press(h, "Next: Connect");
    h.state_mut().load_cal_bytes("8199999.txt", CAL.as_bytes());
    h.run_steps(2);
    press(h, "Next: Level");
}

#[test]
fn level_states() {
    for (name, gain, deaf) in [
        ("level-good", 0.04, false),
        ("level-time-limit", 0.092, false),
        ("level-too-loud", 0.9, false),
        ("level-not-heard", 0.092, true),
    ] {
        let (mut h, back) = rig(laptop(umik("UMIK2")), gain, Vec2::new(1280.0, 800.0));
        back.deaf.store(deaf, Ordering::SeqCst);
        to_level(&mut h);
        if name == "level-good" {
            shot(&mut h, "level-idle");
        }
        press(&mut h, "Start test sound");
        until(&mut h, 120, |s| {
            !s.is_level_running()
                || s.level_view()
                    .and_then(|v| v.assessment.as_ref())
                    .is_some_and(|a| a.instruction.is_settled())
        });
        shot(&mut h, name);
        if h.state().is_level_running() {
            press(&mut h, "Stop sound");
            until(&mut h, 30, |s| !s.is_level_running());
            shot(&mut h, &format!("{name}-stopped"));
        }
    }
}

/// The volume as if Level had read 70 dB at the listening spot.
fn assume_level(h: &mut H) {
    h.state_mut()
        .assume_level_reading(flatfield_app::safe_level::LevelReading {
            bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
            calibrated: true,
        });
    h.run_steps(2);
}

#[test]
fn measure_states() {
    let (mut h, back) = rig(laptop(umik("UMIK2")), 0.092, Vec2::new(1280.0, 800.0));
    to_level(&mut h);
    assume_level(&mut h);
    press(&mut h, "Next: Measure");
    assert_eq!(h.state().screen(), Screen::Measure);
    shot(&mut h, "measure-waiting");
    h.state_mut().set_countdown_s(3.0);
    press(&mut h, "Measure spot 1");
    let seen = until(&mut h, 30, |s| {
        s.spot_status().is_some_and(|x| x.countdown_s.is_some())
    });
    assert!(
        seen,
        "no countdown: measuring {} error {:?}",
        h.state().is_measuring(),
        h.state().error_message()
    );
    shot(&mut h, "measure-countdown");
    // The time left falls and never rises; after the first pass it is within 15% of
    // what is still to play (sweeps at their real length, plus the working out after
    // each pass the estimate allows for).
    let mut last = f64::INFINITY;
    let mut after_first: Option<(f64, f64)> = None;
    let mut shots = (false, false);
    while h.state().is_measuring() {
        h.step();
        std::thread::sleep(std::time::Duration::from_millis(5));
        if let Some(left) = h.state().measure_left_s() {
            assert!(
                left <= last + 1e-9,
                "the time left rose from {last} to {left}"
            );
            assert!(left > 0.0);
            last = left;
        }
        let view = h.state().loop_view_of(0).unwrap_or_default();
        if std::env::var_os("ETA_DEBUG").is_some() {
            static R: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(99);
            if R.swap(view.rounds, Ordering::SeqCst) != view.rounds {
                println!(
                    "pass {} done: steady {}/{} pushing {} left {last:.0} audio {:.0}",
                    view.rounds,
                    view.steady.iter().filter(|s| **s).count(),
                    view.steady.len(),
                    view.pushing,
                    *back.recorded_s.lock().unwrap()
                );
            }
        }
        if view.rounds == 1 && after_first.is_none() {
            after_first = Some((last, *back.recorded_s.lock().unwrap()));
        }
        let working = matches!(view.work, flatfield_app::measure_loop::Work::Solving { .. });
        let sweeping = h.state().spot_status().is_some_and(|x| x.freq_hz.is_some());
        if sweeping && !shots.0 {
            shots.0 = true;
            shot(&mut h, "measure-sweeping");
        } else if working && !shots.1 {
            shots.1 = true;
            shot(&mut h, "measure-working-out");
        }
    }
    let passes = h.state().loop_view_of(0).unwrap().rounds;
    let (estimate, at) = after_first.expect("a first pass");
    let real = *back.recorded_s.lock().unwrap() - at
        + flatfield_app::views::measure::guide::WORK_S * (passes - 1) as f64;
    println!("after the first pass: estimate {estimate:.0} s, real {real:.0} s, {passes} passes");
    assert!(
        (estimate - real).abs() <= 0.15 * real,
        "estimate {estimate:.0} s vs {real:.0} s"
    );
    h.state_mut().set_countdown_s(0.0);
    shot(&mut h, "measure-spot-done");
    press(&mut h, "Next spot");
    shot(&mut h, "measure-between-spots");
    // Stop during the sweeps.
    press(&mut h, "Measure spot 2");
    until(&mut h, 30, |s| {
        s.spot_status().is_some_and(|x| x.freq_hz.is_some())
    });
    press(&mut h, "Stop sound");
    until(&mut h, 60, |s| !s.is_measuring());
    assert!(h.state().error_message().is_none(), "a stop is no error");
    shot(&mut h, "measure-stopped");
    // Errors: not heard, mic gone, a fault of the sound system; each says what to do.
    back.deaf.store(true, Ordering::SeqCst);
    press(&mut h, "Measure spot 2");
    until(&mut h, 300, |s| !s.is_measuring());
    shot(&mut h, "measure-error-not-heard");
    back.deaf.store(false, Ordering::SeqCst);
    *back.fail.lock().unwrap() = Some("nomic");
    press(&mut h, "Try again");
    until(&mut h, 60, |s| !s.is_measuring());
    shot(&mut h, "measure-error-mic-gone");
    *back.fail.lock().unwrap() =
        Some("ALSA function 'snd_pcm_readi' failed with error 'EPIPE: Broken pipe'");
    press(&mut h, "Try again");
    until(&mut h, 60, |s| !s.is_measuring());
    shot(&mut h, "measure-error-sound-system");
    // Leaving the page takes its message along.
    h.state_mut().set_screen(Screen::Home);
    h.run_steps(2);
    assert!(
        h.state().error_message().is_none(),
        "the message followed to Home"
    );
    *back.fail.lock().unwrap() = None;
    h.state_mut().set_screen(Screen::Measure);
    h.run_steps(2);
    assert_eq!(
        h.state().screen(),
        Screen::Measure,
        "{:?}",
        h.state().error_message()
    );
    for s in [2, 3] {
        h.state_mut().select_spot(s - 1);
        h.run_steps(2);
        press(&mut h, &format!("Measure spot {s}"));
        until(&mut h, 900, |s| !s.is_measuring());
    }
    // The bass was under the room's noise: the close-mic step, failing, then skipped.
    assert!(h.state().close_mic_next().is_some(), "no close-mic step");
    shot(&mut h, "measure-close-mic");
    back.deaf.store(true, Ordering::SeqCst);
    press(&mut h, "Measure left speaker up close");
    until(&mut h, 300, |s| !s.is_measuring());
    shot(&mut h, "measure-close-mic-error");
    back.deaf.store(false, Ordering::SeqCst);
    press(&mut h, "Continue without it");
    shot(&mut h, "measure-close-mic-skipped");
}

#[test]
fn unplug_during_sweep() {
    let (mut h, back) = rig(laptop(umik("UMIK2")), 0.092, Vec2::new(1280.0, 800.0));
    to_level(&mut h);
    assume_level(&mut h);
    press(&mut h, "Next: Measure");
    press(&mut h, "Measure spot 1");
    assert!(until(&mut h, 30, |s| s.is_measuring()
        && s.spot_status().is_some_and(|v| v.freq_hz.is_some())));
    back.devs.lock().unwrap().pop();
    h.state_mut().refresh_devices();
    until(&mut h, 60, |s| !s.is_measuring());
    // A vanished microphone sends the person to Connect, with what happened.
    assert_eq!(h.state().screen(), Screen::Connect);
    assert!(h.state().error_message().is_some() && h.state().measured_spots() == 0);
    assert_eq!(
        h.query_all_by_label(h.state().error_message().unwrap())
            .count(),
        1
    );
    shot(&mut h, "connect-device-dropped");
}

#[test]
fn laptop_mic_must_reach_the_ears() {
    let cases = [
        (
            "built in",
            dev("front:CARD=PCH,DEV=0", Some("HDA Intel PCH"), true),
            false,
            true,
        ),
        ("external", umik("UMIK2"), true, false),
        ("unknown", dev("default", None, true), true, true),
    ];
    for (what, mic, next, says) in cases {
        let (mut h, _) = rig(laptop(mic), 0.092, Vec2::new(1280.0, 800.0));
        press(&mut h, "New measurement");
        press(&mut h, "Next: Connect");
        assert_eq!(enabled(&h, "Next: Level"), next, "{what} mic");
        assert_eq!(h.state().mic_problem().is_some(), says, "{what} mic");
        if what == "built in" {
            shot(&mut h, "connect-built-in-mic");
        }
    }
}

/// With the calibration file of another microphone, its notice still leaves "Start test
/// sound" in sight above the bottom bar (Stereo with a subwoofer, 720 and 800 high).
#[test]
fn start_stays_in_sight_with_a_notice() {
    for height in [720.0, 800.0] {
        let (mut h, _) = rig(laptop(umik("UMIK1")), 0.092, Vec2::new(1280.0, height));
        press(&mut h, "New measurement");
        h.get_all_by_label("Stereo")
            .find(|n| n.accesskit_node().role() == egui::Role::RadioButton)
            .unwrap()
            .click();
        h.run_steps(3);
        press(&mut h, "Add subwoofer");
        press(&mut h, "Next: Connect");
        h.state_mut().load_cal_bytes("8199999.txt", CAL.as_bytes());
        h.run_steps(2);
        press(&mut h, "Next: Level");
        let bar = height - flatfield_app::theme::BOTTOM_BAR_HEIGHT;
        let start = h.get_by_label("Start test sound").rect();
        assert!(
            start.bottom() <= bar,
            "at {height}: Start ends at {} under the bar at {bar}",
            start.bottom()
        );
    }
}

#[test]
fn calibration_hint_stays_together() {
    let (mut h, _) = rig(laptop(umik("UMIK2")), 0.092, Vec2::new(1280.0, 800.0));
    press(&mut h, "New measurement");
    press(&mut h, "Next: Connect");
    shot(&mut h, "connect-calibration");
}
