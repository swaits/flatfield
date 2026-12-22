//! Steady-state frame cost per page, and per-action latency: a rail click or
//! Next/Back shows the new screen on the very next frame. The frame includes
//! UI, layout and tessellation plus kittest's accesskit overhead, so it is an
//! upper bound on `update()`. Run in release:
//! `cargo test --release -p flatfield-app --test frame_cost -- --nocapture`.

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::{FlatfieldApp, Screen};
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, PlayRecordRequest, RecordRequest, Result,
};
use flatfield_dsp::sim::SimSystem;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

/// Counts `devices()` calls so the test can prove update() never enumerates.
struct CountingBackend {
    inner: FakeBackend,
    enumerations: Arc<AtomicUsize>,
}

impl Backend for CountingBackend {
    fn checks_mic_volume(&self, i: &str) -> bool {
        self.inner.checks_mic_volume(i)
    }

    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        self.enumerations.fetch_add(1, Ordering::SeqCst);
        self.inner.devices()
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        self.inner.play_record(o, i, req)
    }
    fn record(&self, i: &str, req: RecordRequest) -> Result<Capture> {
        self.inner.record(i, req)
    }
}

fn harness() -> (Harness<'static, FlatfieldApp>, Arc<AtomicUsize>) {
    let enumerations = Arc::new(AtomicUsize::new(0));
    let backend = Arc::new(CountingBackend {
        // As loud at the mic as its Level reading, like the app's own synthetic laptop.
        inner: FakeBackend::with_closure(|played| {
            let y = SimSystem::laptop(48_000.0).run(played, 48_000);
            y.iter().map(|v| v * flatfield_app::SYNTH_GAIN).collect()
        }),
        enumerations: Arc::clone(&enumerations),
    });
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, backend, true);
            a.set_countdown_s(0.0);
            a
        });
    // Let the startup enumeration finish.
    for _ in 0..200 {
        h.step();
        if !h.state().devices_loading() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    (h, enumerations)
}

fn click_button(h: &mut Harness<'_, FlatfieldApp>, label: &str) {
    h.get_all_by_label(label)
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("{label}"))
        .click();
}

fn go_to_measure(h: &mut Harness<'_, FlatfieldApp>) {
    for label in ["New measurement", "Next: Connect", "Next: Level"] {
        click_button(h, label);
        h.step();
    }
    h.state_mut()
        .assume_level_reading(flatfield_app::safe_level::LevelReading {
            bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
            calibrated: false,
        });
    h.step();
    click_button(h, "Next: Measure");
    h.step();
    assert_eq!(h.state().screen(), Screen::Measure);
}

fn finish_measure(h: &mut Harness<'_, FlatfieldApp>) {
    let total = h.state().spot_count();
    for spot in 1..=total {
        if spot > 1 {
            click_button(h, "Next spot");
            h.step();
        }
        click_button(h, &format!("Measure spot {spot}"));
        h.step();
        while h.state().is_measuring() {
            h.step();
        }
        h.step();
    }
    while let Some(label) = h.state().close_mic_next() {
        click_button(
            h,
            &format!("Measure {} speaker up close", label.to_lowercase()),
        );
        h.step();
        while h.state().is_measuring() {
            h.step();
        }
        h.step();
    }
}

#[test]
fn frame_cost_per_page_and_no_enumeration_in_update() {
    let (mut harness, enumerations) = harness();
    // Measured session so Measure, Review and Export are unlocked and draw real content.
    go_to_measure(&mut harness);
    finish_measure(&mut harness);
    assert_eq!(
        harness.state().measured_spots(),
        harness.state().spot_count()
    );
    for _ in 0..5000 {
        harness.step();
        if !harness.state().is_solving() && harness.state().solved_review().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let before = enumerations.load(Ordering::SeqCst);
    let mut worst = 0.0f64;
    for (name, screen) in SCREENS {
        harness.state_mut().set_screen(*screen);
        harness.run_steps(10);
        let mut t = Vec::new();
        for _ in 0..100 {
            let t0 = Instant::now();
            harness.step();
            t.push(t0.elapsed().as_secs_f64() * 1e3);
        }
        t.sort_by(f64::total_cmp);
        println!(
            "FRAME_COST {name}: median={:.3} ms p95={:.3} ms",
            t[50], t[95]
        );
        worst = worst.max(t[50]);
    }
    assert_eq!(
        enumerations.load(Ordering::SeqCst),
        before,
        "devices() must not be called while drawing frames or switching pages"
    );
    // The 4 ms budget is for release builds on the owner's machine; a debug
    // build only has to be sane.
    let budget = if cfg!(debug_assertions) { 60.0 } else { 4.0 };
    assert!(worst < budget, "median frame {worst:.3} ms >= {budget} ms");
}

const SCREENS: &[(&str, Screen)] = &[
    ("home", Screen::Home),
    ("scenario", Screen::Scenario),
    ("connect", Screen::Connect),
    ("level", Screen::Level),
    ("measure", Screen::Measure),
    ("review", Screen::Review),
    ("export", Screen::Export),
];

/// Review stays responsive while solving: frames keep pumping and no frame costs
/// 8 ms or more of UI-thread CPU while a solve is running.
#[test]
fn review_stays_responsive_while_solving() {
    let (mut harness, _) = harness();
    go_to_measure(&mut harness);
    finish_measure(&mut harness);
    assert_eq!(
        harness.state().measured_spots(),
        harness.state().spot_count()
    );

    // Let initial solve complete so Review has existing curves to display while updating.
    harness.state_mut().set_screen(Screen::Review);
    for _ in 0..5000 {
        harness.step();
        if !harness.state().is_solving() && harness.state().solved_review().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    assert!(harness.state().solved_review().is_some());

    // Add a 250 ms worker delay and change a knob to trigger a background solve.
    harness
        .state_mut()
        .review_state_mut()
        .set_solve_delay_ms(250);
    let mut dec = harness.state().decisions().clone();
    dec.max_boost_db = 3.0;
    harness.state_mut().set_decisions(dec);
    harness.step();
    assert!(harness.state().is_solving(), "solve must be running");
    assert!(
        harness
            .query_by_label("Working out your correction…")
            .is_some(),
        "the working state must be visible while solving"
    );

    // The solve runs on a background thread and takes every core it can get, so on a
    // busy machine (other builds, other apps) the UI thread is also waiting for its
    // turn on a core. That wait is not app work, so the budget is judged on the
    // CPU time this thread spends per frame (what a frame costs on an idle core).
    // Wall-clock numbers are printed next to it.
    // A frame that goes over budget is taken once more (another core may have stolen
    // its cache or its clock for a moment); it counts only if the retake is over too.
    let mut cpu_ms: Vec<f64> = Vec::new();
    let mut wall_ms: Vec<f64> = Vec::new();
    let mut retaken = 0;
    while harness.state().is_solving() {
        let t0 = Instant::now();
        let mut takes = 0;
        let cpu = retake_if_over(FRAME_BUDGET_MS, || {
            takes += 1;
            let c0 = thread_cpu_ms();
            harness.step();
            thread_cpu_ms() - c0
        });
        retaken += takes - 1;
        cpu_ms.push(cpu);
        wall_ms.push(t0.elapsed().as_secs_f64() * 1e3);
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    harness.step();
    assert!(
        harness
            .query_by_label("Working out your correction…")
            .is_none(),
        "the working state must go away once solved"
    );
    cpu_ms.sort_by(f64::total_cmp);
    wall_ms.sort_by(f64::total_cmp);
    let frames = cpu_ms.len();
    let worst_cpu = *cpu_ms.last().unwrap_or(&0.0);
    let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    println!(
        "SOLVING_FRAME_COST frames={frames} retaken={retaken} cpu: median={:.3} ms worst={worst_cpu:.3} ms | wall: median={:.3} ms p95={:.3} ms worst={:.3} ms | load={}",
        cpu_ms[frames / 2],
        wall_ms[frames / 2],
        wall_ms[(frames * 95 / 100).min(frames - 1)],
        wall_ms.last().unwrap_or(&0.0),
        load.trim(),
    );
    // A solve running on the UI thread would show up as one frame lasting seconds
    // and almost no frames pumped.
    assert!(
        frames >= 20,
        "UI must keep pumping frames while a solve is in flight, got {frames}"
    );
    assert!(
        worst_cpu < FRAME_BUDGET_MS,
        "worst frame while solving cost {worst_cpu:.3} ms of UI-thread CPU (still over \
         after a retake), budget is {FRAME_BUDGET_MS} ms"
    );
}

/// The most UI-thread CPU any one frame may cost while a solve runs.
const FRAME_BUDGET_MS: f64 = 8.0;

/// A frame's cost, taken again when the first take was over `budget_ms`: the retake is
/// the frame's cost, so a blip from a busy machine passes and a frame that is slow
/// every time does not.
fn retake_if_over(budget_ms: f64, mut take: impl FnMut() -> f64) -> f64 {
    let first = take();
    if first < budget_ms { first } else { take() }
}

/// Burn UI-thread CPU for about `ms` and return the CPU time spent.
fn burn_cpu_ms(ms: f64) -> f64 {
    let c0 = thread_cpu_ms();
    while thread_cpu_ms() - c0 < ms {
        std::hint::black_box(0u64);
    }
    thread_cpu_ms() - c0
}

#[test]
fn a_blip_is_retaken_but_a_slow_frame_still_fails() {
    // One slow take, then a normal one: the retake counts and passes.
    let mut takes = [burn_cpu_ms(FRAME_BUDGET_MS + 2.0), 1.0].into_iter();
    let blip = retake_if_over(FRAME_BUDGET_MS, || takes.next().unwrap());
    assert!(blip < FRAME_BUDGET_MS, "a one-off blip passes: {blip}");
    // A frame under budget is taken once.
    let mut n = 0;
    retake_if_over(FRAME_BUDGET_MS, || {
        n += 1;
        1.0
    });
    assert_eq!(n, 1, "an in-budget frame is not retaken");
    // A frame that burns too much CPU every time stays over after the one retake.
    let mut n = 0;
    let slow = retake_if_over(FRAME_BUDGET_MS, || {
        n += 1;
        burn_cpu_ms(FRAME_BUDGET_MS + 2.0)
    });
    assert_eq!(n, 2, "retaken once, not more");
    assert!(
        slow >= FRAME_BUDGET_MS,
        "a genuinely slow frame is still over budget: {slow}"
    );
}

/// CPU time used so far by the calling thread, in milliseconds.
#[cfg(unix)]
fn thread_cpu_ms() -> f64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec for the duration of the call.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut ts) };
    assert_eq!(rc, 0, "clock_gettime(CLOCK_THREAD_CPUTIME_ID)");
    ts.tv_sec as f64 * 1e3 + ts.tv_nsec as f64 / 1e6
}

#[cfg(windows)]
fn thread_cpu_ms() -> f64 {
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::Threading::{GetCurrentThread, GetThreadTimes},
    };
    let [mut start, mut end, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: the current thread is live and the four outputs are distinct writable FILETIMEs.
    let ok = unsafe {
        GetThreadTimes(
            GetCurrentThread(),
            &mut start,
            &mut end,
            &mut kernel,
            &mut user,
        )
    };
    assert_ne!(ok, 0, "GetThreadTimes");
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    (ticks(kernel) + ticks(user)) as f64 / 10_000.0
}

/// A rail click, Next and Back each show the new screen after exactly one
/// frame (the frame that handles the click).
#[test]
fn rail_next_and_back_show_the_new_screen_on_the_next_frame() {
    let (mut h, _) = harness();
    let mut worst = 0.0f64;
    let mut one = |h: &mut Harness<'_, FlatfieldApp>, label: &str, button: bool, title: &str| {
        h.get_all_by_label(label)
            .find(|n| !button || n.accesskit_node().role() == egui::Role::Button)
            .unwrap_or_else(|| panic!("{label}"))
            .click();
        let (t0, c0) = (Instant::now(), thread_cpu_ms());
        h.step();
        let ms = thread_cpu_ms() - c0;
        let wall = t0.elapsed().as_secs_f64() * 1e3;
        println!("ACTION_FRAME {label}: {ms:.3} ms of CPU, {wall:.3} ms on the clock");
        worst = worst.max(ms);
        // Waiting for a core is not the app's cost, but waiting on a disk or a lock is.
        assert!(wall < 1_000.0, "{label}: the frame took {wall:.0} ms");
        assert!(
            h.query_by_label(title).is_some(),
            "{label}: {title} not shown after one frame"
        );
    };
    one(&mut h, "New measurement", true, "What are you tuning?");
    one(&mut h, "Next: Connect", true, "Speakers and microphone");
    one(&mut h, "Next: Level", true, "Set the volume");
    one(&mut h, "Back", true, "Speakers and microphone");
    one(&mut h, "Next: Level", true, "Set the volume");
    h.state_mut()
        .assume_level_reading(flatfield_app::safe_level::LevelReading {
            bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
            calibrated: false,
        });
    h.step();
    one(&mut h, "Next: Measure", true, "Spot 1 of 3 · your left ear");
    one(&mut h, "Back", true, "Set the volume");
    one(&mut h, "What you're tuning", false, "What are you tuning?");
    one(&mut h, "Home", false, "Measure your speakers");
    println!("ACTION_FRAME worst={worst:.3} ms");
    // Every screen is laid out once, unseen, at start-up, so even the first
    // visit is cheap (it was up to 12 ms cold).
    let budget = if cfg!(debug_assertions) { 60.0 } else { 8.0 };
    assert!(
        worst < budget,
        "first frame after a click {worst:.3} ms >= {budget} ms"
    );
}

fn frame_ms(h: &mut Harness<'_, FlatfieldApp>) -> f64 {
    let c0 = thread_cpu_ms();
    h.step();
    let step = thread_cpu_ms() - c0;
    let shapes = h.output().shapes.clone();
    let ppp = h.output().pixels_per_point;
    let c1 = thread_cpu_ms();
    let prims = h.ctx.tessellate(shapes, ppp);
    let tess = thread_cpu_ms() - c1;
    drop(prims);
    step + tess
}

fn background_busy(h: &Harness<'_, FlatfieldApp>) -> bool {
    let a = h.state();
    a.is_solving()
        || a.export_state().is_preparing()
        || a.export_state().is_saving()
        || a.is_opening()
        || a.is_saving_session()
}

#[derive(Debug)]
struct ClickCost {
    screen: Screen,
    action: String,
    /// The frame that handles the click.
    click: f64,
    /// Worst and median of every later frame, until background work is done
    /// and ten frames past it.
    next_worst: f64,
    next_median: f64,
    frames: usize,
}

/// Click the node labelled `label` (a button when there are several) the way a
/// pointer does (move, press, release; one frame each), then keep drawing until
/// the app is idle again, plus ten frames.
fn click_cost(h: &mut Harness<'_, FlatfieldApp>, label: &str) -> ClickCost {
    let screen = h.state().screen();
    let (center, visible) = {
        let nodes: Vec<_> = h.get_all_by_label(label).collect();
        let node = nodes
            .iter()
            .find(|n| n.accesskit_node().role() == egui::Role::Button)
            .or_else(|| nodes.first())
            .unwrap_or_else(|| panic!("{label} on {screen:?}"));
        let center = node.rect().center();
        let visible = h.ctx.content_rect().contains(center);
        if !visible {
            // Below the fold: click through accesskit (one frame).
            node.click_accesskit();
        }
        (center, visible)
    };
    let mut later = Vec::new();
    let click = if visible {
        h.event(egui::Event::PointerMoved(center));
        later.push(frame_ms(h));
        let button = |pressed| egui::Event::PointerButton {
            pos: center,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        };
        h.event(button(true));
        later.push(frame_ms(h));
        h.event(button(false));
        frame_ms(h)
    } else {
        frame_ms(h)
    };
    let start = Instant::now();
    while background_busy(h) {
        assert!(start.elapsed().as_secs() < 600, "{label}: still busy");
        std::thread::sleep(std::time::Duration::from_millis(2));
        later.push(frame_ms(h));
    }
    for _ in 0..10 {
        later.push(frame_ms(h));
    }
    let frames = later.len() + 1;
    later.sort_by(f64::total_cmp);
    ClickCost {
        screen,
        action: label.to_string(),
        click,
        next_worst: *later.last().unwrap_or(&0.0),
        next_median: later[later.len() / 2],
        frames,
    }
}

fn idle_cost(h: &mut Harness<'_, FlatfieldApp>, what: &str) -> ClickCost {
    let screen = h.state().screen();
    let mut t: Vec<f64> = (0..30).map(|_| frame_ms(h)).collect();
    t.sort_by(f64::total_cmp);
    ClickCost {
        screen,
        action: format!("(idle) {what}"),
        click: t[15],
        next_worst: t[29],
        next_median: t[15],
        frames: 30,
    }
}

/// Open the newest session from Home, then walk every screen: every rail click
/// and primary button.
fn tour(h: &mut Harness<'_, FlatfieldApp>) -> Vec<ClickCost> {
    let mut rows = Vec::new();
    h.run_steps(3);
    rows.push(idle_cost(h, "Home"));
    rows.push(click_cost(h, "Open"));
    assert_eq!(h.state().screen(), Screen::Review);
    assert_eq!(h.state().measured_spots(), 8);
    assert!(h.state().solved_review().is_some(), "review solved");
    rows.push(idle_cost(h, "Review"));
    rows.push(click_cost(h, "Advanced settings ▶"));
    rows.push(idle_cost(h, "Review, Advanced open"));
    rows.push(click_cost(h, "Each speaker separately"));
    rows.push(click_cost(h, "Reset to defaults"));
    rows.push(click_cost(h, "Advanced settings ▼"));
    rows.push(click_cost(h, "Next: Export"));
    rows.push(idle_cost(h, "Export"));
    rows.push(click_cost(h, "Save all formats"));
    rows.push(idle_cost(h, "Export saved"));
    for _ in 0..6 {
        rows.push(click_cost(h, "Back"));
    }
    assert_eq!(h.state().screen(), Screen::Home);
    for label in [
        "Measure",
        "Review",
        "Home",
        "What you're tuning",
        "Connect",
        "Level",
        "Export",
    ] {
        rows.push(click_cost(h, label));
        rows.push(idle_cost(h, label));
    }
    rows.push(click_cost(h, "Light mode"));
    rows.push(click_cost(h, "What you're tuning"));
    rows.push(click_cost(h, "Next: Connect"));
    rows.push(click_cost(h, "Next: Level"));
    h.state_mut()
        .assume_level_reading(flatfield_app::safe_level::LevelReading {
            bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
            calibrated: true,
        });
    h.step();
    rows.push(click_cost(h, "Next: Measure"));
    rows.push(click_cost(h, "Next: Review"));
    rows.push(click_cost(h, "Home"));
    rows.push(click_cost(h, "New measurement"));
    rows
}

fn print_rows(rows: &[ClickCost]) -> f64 {
    let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    println!("CLICK_COST load={}", load.trim());
    println!(
        "CLICK_COST {:<9} {:<34} {:>9} {:>10} {:>11} {:>7}",
        "screen", "action", "click", "next worst", "next median", "frames"
    );
    let mut worst = 0.0f64;
    for r in rows {
        println!(
            "CLICK_COST {:<9} {:<34} {:>9.2} {:>10.2} {:>11.2} {:>7}",
            format!("{:?}", r.screen),
            r.action,
            r.click,
            r.next_worst,
            r.next_median,
            r.frames
        );
        worst = worst.max(r.click).max(r.next_worst);
    }
    println!("CLICK_COST worst frame={worst:.2} ms");
    worst
}

/// A harness on Home listing the session at `target`, as the app lists a saved
/// measurement; what it writes goes into `dir`.
fn harness_listing(
    target: &std::path::Path,
    dir: &std::path::Path,
) -> Harness<'static, FlatfieldApp> {
    use flatfield_session::{RecentSessions, Session};
    let recents = RecentSessions::at(dir.join("recent.json"));
    let opened = Session::open(target).expect("open session");
    recents.record(target, &opened.session).expect("record");
    drop(opened);
    let (mut h, _) = harness();
    h.state_mut()
        .set_session_store(Some(dir.to_path_buf()), Some(recents));
    h.state_mut()
        .export_state_mut()
        .set_parent_folder(dir.join("export"));
    h
}

const CAL: &str = include_str!("fixtures/umik2_8199999.txt");

/// An unfinished laptop measurement as an older app saved it — eight spots in
/// the manifest, one spot's recordings filed under all eight — with a mic
/// calibration, still being autosaved (so opening it resumes it and leaving
/// Review zips it).
fn eight_spot_session(dir: &std::path::Path) -> std::path::PathBuf {
    use flatfield_session::{AutosaveSession, Session, SpotSpec};
    let first = {
        let (mut h, _) = harness();
        h.state_mut()
            .set_session_store(Some(dir.join("first")), None);
        h.state_mut()
            .load_cal_bytes("umik2_8199999.txt", CAL.as_bytes());
        go_to_measure(&mut h);
        click_button(&mut h, "Measure spot 1");
        h.step();
        while h.state().is_measuring() {
            std::thread::sleep(std::time::Duration::from_millis(2));
            h.step();
        }
        assert_eq!(h.state().measured_spots(), 1);
        let path = h
            .state()
            .active_session_path()
            .expect("autosave")
            .to_path_buf();
        Session::open(&path).expect("open autosave").session
    };
    // The old app stored eight spots: at each ear, and 10 cm forward, back and
    // out to the side of it, all weighing 1.0.
    let mut manifest = first.manifest.clone();
    let old_offsets: [(&str, f32, f32); 4] = [
        ("", 0.0, 0.0),
        (", 10 cm forward", 0.0, 10.0),
        (", 10 cm back", 0.0, -10.0),
        (", 10 cm out to the side", 10.0, 0.0),
    ];
    manifest.spots = ["left", "right"]
        .iter()
        .flat_map(|side| {
            old_offsets
                .iter()
                .map(move |(off, out, fwd)| (side, off, out, fwd))
        })
        .enumerate()
        .map(|(i, (side, off, out, fwd))| SpotSpec {
            index: i + 1,
            label: format!("mic at your {side} ear{off}"),
            seat: None,
            weight: 1.0,
            offset_cm: Some([*out, *fwd, 0.0]),
        })
        .collect();
    let target = dir.join("eight.flatfield");
    let mut auto = AutosaveSession::create(&target, manifest).expect("create");
    auto.set_calibration(first.calibration.clone())
        .expect("cal");
    for spot in 1..=8 {
        for cap in &first.captures {
            if cap.entry.spot_index != Some(1) {
                continue;
            }
            let mut entry = cap.entry.clone();
            entry.spot_index = Some(spot);
            entry.file = format!("s{spot}-{}", entry.file);
            auto.record_capture(entry, &cap.samples).expect("record");
        }
    }
    target
}

/// Every rail click and primary button on a full 8-spot session stays within a
/// frame: nothing slow (reading, analysing or zipping a session) runs on the UI
/// thread. Judged on this thread's CPU time, so a busy machine does not decide it.
#[test]
fn every_click_stays_responsive_on_an_eight_spot_session() {
    let dir = scratch_dir("eight");
    let target = eight_spot_session(&dir);
    let mut h = harness_listing(&target, &dir);
    let rows = tour(&mut h);
    print_rows(&rows);
    assert!(target.is_file(), "leaving Review zipped the session");
    drop(h);
    let _ = std::fs::remove_dir_all(&dir);
    // 16 ms (one 60 Hz frame) in release; a debug build only has to be sane.
    let budget = if cfg!(debug_assertions) { 40.0 } else { 16.0 };
    let slow: Vec<String> = rows
        .iter()
        .filter(|r| r.click >= budget || r.next_worst >= budget)
        .map(|r| {
            format!(
                "{:?} \"{}\": click {:.1} ms, worst later frame {:.1} ms",
                r.screen, r.action, r.click, r.next_worst
            )
        })
        .collect();
    assert!(
        slow.is_empty(),
        "frames over {budget} ms of UI-thread CPU:\n{}",
        slow.join("\n")
    );
}

/// Measurement on a real saved session:
/// `FLATFIELD_SESSION=copy.flatfield cargo test --release -p flatfield-app \
///  --test frame_cost -- --ignored --nocapture click_cost_on_a_saved_session`
#[test]
#[ignore = "needs FLATFIELD_SESSION"]
fn click_cost_on_a_saved_session() {
    let file = std::env::var_os("FLATFIELD_SESSION").expect("FLATFIELD_SESSION");
    let dir = scratch_dir("real");
    let target = dir.join("session.flatfield");
    std::fs::copy(file, &target).expect("copy session");
    let mut h = harness_listing(&target, &dir);
    print_rows(&tour(&mut h));
    drop(h);
    let _ = std::fs::remove_dir_all(&dir);
}

fn scratch_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("clicks-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// The Measure screen with every speaker's chart drawing stays under one 60 Hz frame:
/// while the loop measures and solves, and with the finished spot's charts shown.
#[test]
fn measure_screen_with_charts_stays_under_16_ms() {
    let (mut h, _) = harness();
    go_to_measure(&mut h);
    click_button(&mut h, "Measure spot 1");
    // The click lands on the next frame.
    h.step();
    assert!(h.state().is_measuring(), "Measure spot 1 starts the loop");
    let mut live = Vec::new();
    while h.state().is_measuring() {
        let t0 = Instant::now();
        h.step();
        live.push(t0.elapsed().as_secs_f64() * 1e3);
    }
    h.step();
    assert!(
        h.state()
            .loop_view_of(0)
            .is_some_and(|v| v.charts.len() == 3 && v.rounds >= 2),
        "spot 1 measured in rounds with three charts: error {:?}, view {:?}",
        h.state().error_message(),
        h.state()
            .loop_view_of(0)
            .map(|v| (v.charts.len(), v.rounds, v.work, v.notes))
    );
    let mut idle = Vec::new();
    for _ in 0..100 {
        let t0 = Instant::now();
        h.step();
        idle.push(t0.elapsed().as_secs_f64() * 1e3);
    }
    live.sort_by(f64::total_cmp);
    idle.sort_by(f64::total_cmp);
    let (lm, im) = (live[live.len() / 2], idle[50]);
    println!(
        "FRAME_COST measure charts: live median={lm:.3} ms ({} frames), done median={im:.3} ms",
        live.len()
    );
    assert!(lm < 16.0 && im < 16.0, "live {lm:.3} ms, done {im:.3} ms");
}
