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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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

fn hear(played: &[f64], close: bool, k: u64) -> Vec<f64> {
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
        if close {
            sys.gain *= 25.0;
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
    let dir = std::env::temp_dir().join(format!("flatfield-close-mic-{}", std::process::id()));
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

/// The app at `size` (offscreen wgpu when `wgpu`) with all three spots measured on the
/// quiet-bass laptop, at the close-mic step; and the flag that moves the mic up close.
fn at_close_mic(
    size: Vec2,
    wgpu: bool,
    dir: &std::path::Path,
) -> (Harness<'static, FlatfieldApp>, Arc<AtomicBool>) {
    let mut level = FakeBackend::delay_gain(240, 0.092);
    level.ambient = (0..48_000)
        .map(|i| 1e-4 * ((i * 7919 % 1000) as f64 / 500.0 - 1.0))
        .collect();
    let close = Arc::new(AtomicBool::new(false));
    let (flag, n) = (close.clone(), AtomicU64::new(0));
    let backend = Arc::new(Laptop {
        level,
        measure: FakeBackend::with_closure(move |p| {
            hear(
                p,
                flag.load(Ordering::SeqCst),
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
    for (w, hgt) in [(420.0f32, 860.0f32), (1280.0, 720.0)] {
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
