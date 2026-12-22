//! The solve key must fingerprint everything the solve reads. A real
//! session re-measures one spot at a time, speakers differ per spot, and a
//! loaded mic calibration can differ from another at any frequency: each of
//! those must trigger a new solve, while identical inputs must never
//! re-solve (`poll` runs this check every frame).

use super::*;
use crate::plot::MeasuredCurve;
use crate::spots::SpeakerCurve;
use flatfield_cal::CalPoint;
use std::collections::HashMap;
use std::hint::black_box;
use std::sync::Mutex;

/// Full-grid dB curve: flat `base_db` plus a triangular bump of `bump_db`
/// spread over `width_oct` octaves around `bump_hz` (in log-frequency, like
/// the calibration's interpolation). `bump_db: 0.0` is a flat curve.
fn db_curve(base_db: f64, bump_hz: f64, width_oct: f64, bump_db: f64) -> Vec<f64> {
    grid()
        .iter()
        .map(|&f| {
            let octaves = (f / bump_hz).log2().abs();
            let t = (1.0 - octaves / width_oct).max(0.0);
            base_db + bump_db * t
        })
        .collect()
}

/// A measured speaker curve on the full grid (`points` is only for plotting
/// and the solve never reads it).
fn measured(db: Vec<f64>) -> MeasuredCurve {
    MeasuredCurve {
        freqs_hz: grid(),
        uncalibrated_db: db,
        points: Vec::new(),
        calibrated: false,
        f_lo: NEARFIELD_F1_HZ,
        quiet: Vec::new(),
        room_free_from_hz: None,
        adjust_db: Vec::new(),
    }
}

/// One measured spot: the Left and Right speaker curves the engine labels.
fn stereo_spot(left: Vec<f64>, right: Vec<f64>) -> SpotMeasurement {
    SpotMeasurement {
        curves: vec![
            SpeakerCurve {
                label: "Left".to_string(),
                curve: measured(left),
                ir: None,
            },
            SpeakerCurve {
                label: "Right".to_string(),
                curve: measured(right),
                ir: None,
            },
        ],
        targets: Vec::new(),
    }
}

/// A calibration straight from (freq, dB) rows, without going through parse.
fn cal_rows(rows: &[(f64, f64)]) -> Calibration {
    Calibration {
        sens_factor_db: None,
        again_db: None,
        serial: None,
        points: rows.iter().map(|&(f, db)| CalPoint::new(f, db)).collect(),
        raw_text: String::new(),
    }
}

/// A flat calibration (identity), as a loaded mic file would look.
fn flat_cal() -> Calibration {
    cal_rows(&[(20.0, 0.0), (20_000.0, 0.0)])
}

/// Two-spot stereo session: spot 1 is always flat, spot 2 takes these curves.
fn two_spots(spot2_left: Vec<f64>, spot2_right: Vec<f64>) -> Vec<Option<SpotMeasurement>> {
    let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
    vec![
        Some(stereo_spot(flat(), flat())),
        Some(stereo_spot(spot2_left, spot2_right)),
    ]
}

/// The key for one session state.
fn key_for(spots: &[Option<SpotMeasurement>], cal: Option<&Calibration>) -> SolveKey {
    let channels = build_channel_measurements(spots, &[], cal);
    make_solve_key(&Decisions::default(), &channels, cal)
}

/// (a) Re-measuring spot 2 with different data must change the key.
#[test]
fn remeasuring_spot_2_changes_the_key() {
    let cal = Some(flat_cal());
    let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
    let remeasured = || db_curve(80.0, 200.0, 0.5, 4.0);
    let before = two_spots(flat(), flat());
    let after = two_spots(remeasured(), remeasured());
    assert_ne!(
        key_for(&before, cal.as_ref()),
        key_for(&after, cal.as_ref()),
        "re-measuring spot 2 must trigger a new solve"
    );
}

/// (b) Changing only the second speaker must change the key.
#[test]
fn changing_only_the_second_speaker_changes_the_key() {
    let cal = Some(flat_cal());
    let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
    let bumped = || db_curve(80.0, 2_000.0, 0.5, -3.0);
    let before = vec![
        Some(stereo_spot(flat(), flat())),
        Some(stereo_spot(flat(), flat())),
    ];
    let after = vec![
        Some(stereo_spot(flat(), bumped())),
        Some(stereo_spot(flat(), bumped())),
    ];
    assert_ne!(
        key_for(&before, cal.as_ref()),
        key_for(&after, cal.as_ref()),
        "changing only the Right speaker must trigger a new solve"
    );
}

/// (c) A calibration differing only at its 100 Hz row must change the key.
///
/// The bracketing rows at 99.3/100.4 Hz keep the difference inside
/// (99.3, 100.4) Hz, where the analysis grid has no point (the nearest are
/// 99.19 and 100.52 Hz), so even the calibrated curves coincide — this is
/// the conservative whole-table rule: a loaded file that differs anywhere
/// re-solves instead of trusting a sampled fingerprint.
#[test]
fn calibration_differing_only_at_100_hz_changes_the_key() {
    let cal_a = Some(cal_rows(&[
        (20.0, 0.0),
        (99.3, 0.0),
        (100.0, 0.0),
        (100.4, 0.0),
        (20_000.0, 0.0),
    ]));
    let cal_b = Some(cal_rows(&[
        (20.0, 0.0),
        (99.3, 0.0),
        (100.0, 3.0),
        (100.4, 0.0),
        (20_000.0, 0.0),
    ]));
    let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
    let spots = two_spots(flat(), flat());
    assert_ne!(
        key_for(&spots, cal_a.as_ref()),
        key_for(&spots, cal_b.as_ref()),
        "a calibration differing only at 100 Hz must trigger a new solve"
    );
}

/// The stale-correction case: a calibration whose difference lands strictly
/// between the old key's sampled grid points (every 16th of 480; the band
/// (103, 125) Hz contains grid points 114..=127 and no multiple of 16)
/// changes the curves the solve reads, so it must change the key too.
#[test]
fn calibration_change_between_sampled_points_changes_key_and_solve_inputs() {
    let cal_a = Some(cal_rows(&[
        (20.0, 0.0),
        (103.0, 0.0),
        (110.0, 0.0),
        (125.0, 0.0),
        (20_000.0, 0.0),
    ]));
    let cal_b = Some(cal_rows(&[
        (20.0, 0.0),
        (103.0, 0.0),
        (110.0, 3.0),
        (125.0, 0.0),
        (20_000.0, 0.0),
    ]));
    let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
    let spots = two_spots(flat(), flat());

    // The calibrated curves the solve reads really do differ.
    let ch_a = build_channel_measurements(&spots, &[], cal_a.as_ref());
    let ch_b = build_channel_measurements(&spots, &[], cal_b.as_ref());
    assert_ne!(
        ch_a, ch_b,
        "the calibration difference must reach the solve inputs"
    );

    // … and the key must say so.
    assert_ne!(
        make_solve_key(&Decisions::default(), &ch_a, cal_a.as_ref()),
        make_solve_key(&Decisions::default(), &ch_b, cal_b.as_ref()),
        "a calibration change the old key sampled past must trigger a new solve"
    );
}

/// Re-measuring spot 1 must also change the key (the old key covered it;
/// full coverage must keep covering it).
#[test]
fn remeasuring_spot_1_changes_the_key() {
    let cal = Some(flat_cal());
    let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
    let remeasured = || db_curve(80.0, 200.0, 0.5, 4.0);
    let before = two_spots(flat(), flat());
    let mut after = before.clone();
    after[0] = Some(stereo_spot(remeasured(), remeasured()));
    assert_ne!(
        key_for(&before, cal.as_ref()),
        key_for(&after, cal.as_ref()),
        "re-measuring spot 1 must trigger a new solve"
    );
}

/// Removing a spot must change the key: which spots are present is an input.
#[test]
fn removing_a_spot_changes_the_key() {
    let cal = Some(flat_cal());
    let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
    let two = two_spots(flat(), flat());
    let one = vec![two[0].clone(), None];
    assert_ne!(
        key_for(&two, cal.as_ref()),
        key_for(&one, cal.as_ref()),
        "removing a measured spot must trigger a new solve"
    );
}

/// (d) Identical inputs must give the identical key: no needless re-solves.
#[test]
fn identical_inputs_give_the_identical_key() {
    let cal = Some(flat_cal());
    let build = || {
        let bumpy = || db_curve(80.0, 300.0, 0.75, 2.5);
        (two_spots(bumpy(), bumpy()), cal.clone())
    };
    let (spots_a, cal_a) = build();
    let (spots_b, cal_b) = build();
    assert_eq!(
        key_for(&spots_a, cal_a.as_ref()),
        key_for(&spots_b, cal_b.as_ref()),
        "identical inputs must not re-solve"
    );
    // The common case: poll() rebuilds the key every frame on unchanged data.
    assert_eq!(
        key_for(&spots_a, cal_a.as_ref()),
        key_for(&spots_a.clone(), cal_a.as_ref()),
        "unchanged data must keep the identical key"
    );
}

/// End to end: after a solve lands, re-measuring spot 2 must start a new
/// background solve and land it, while unchanged inputs must not.
#[test]
fn remeasured_spot_2_triggers_a_new_background_solve() {
    let _pool_guard = pool_test_read();
    let ctx = egui::Context::default();
    let cal = Some(flat_cal());
    let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
    let remeasured = || db_curve(80.0, 200.0, 0.5, 4.0);
    let spots_a = two_spots(flat(), flat());
    let spots_b = two_spots(remeasured(), remeasured());
    let mut rs = ReviewState::new();

    rs.poll(&ctx, &spots_a, &[], cal.as_ref());
    assert_eq!(rs.solves_started(), 1, "the first poll must start a solve");
    assert!(rs.is_solving(), "the solve just started is in flight");
    wait_until_solved(&mut rs, &ctx, &spots_a, cal.as_ref());
    assert_eq!(rs.solved().map(|s| s.generation), Some(1));

    // Unchanged inputs: no new solve.
    rs.poll(&ctx, &spots_a, &[], cal.as_ref());
    assert_eq!(rs.solves_started(), 1, "identical inputs must not re-solve");

    // Re-measured spot 2: a new solve must start and land.
    rs.poll(&ctx, &spots_b, &[], cal.as_ref());
    assert_eq!(
        rs.solves_started(),
        2,
        "re-measuring spot 2 must trigger a new solve"
    );
    assert!(rs.is_solving(), "the new solve is in flight");
    wait_until_solved(&mut rs, &ctx, &spots_b, cal.as_ref());
    assert_eq!(rs.solved().map(|s| s.generation), Some(2));
}

/// CPU time of the calling thread, ms (0 where it cannot be read). Unlike the clock
/// on the wall, a thread that gets no processor on a loaded machine does not age.
fn thread_cpu_ms() -> f64 {
    #[cfg(target_os = "linux")]
    {
        let mut t = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `clock_gettime` writes one `timespec` into `t`, which lives here.
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut t) };
        t.tv_sec as f64 * 1e3 + t.tv_nsec as f64 / 1e6
    }
    #[cfg(not(target_os = "linux"))]
    0.0
}

/// Most stop checks that may follow the one that first says "stop": one per other
/// solver thread, and the checks on the way out.
const MAX_CHECKS_AFTER_STOP: usize = 8;
/// Most CPU time any solver thread may work between two of its stop checks, ms: what
/// bounds the work left after a stop. Generous for a slow, busy processor.
const MAX_CPU_BETWEEN_CHECKS_MS: f64 = 300.0;
/// Only a guard against a hang: wall-clock time depends on what else is running.
const HANG_GUARD: Duration = Duration::from_secs(120);

/// Exclusive lock for tests that time `fit::pool()` worker CPU (`assert_stops_at_once`),
/// so concurrent unit tests on the shared pool cannot inflate another thread's CPU gap.
static POOL_TEST_GUARD: std::sync::RwLock<()> = std::sync::RwLock::new(());

pub(crate) fn pool_test_read() -> std::sync::RwLockReadGuard<'static, ()> {
    POOL_TEST_GUARD.read().unwrap_or_else(|e| e.into_inner())
}

/// `run` stops where it is told to: counted in its own stop checks (the same every
/// run), so the machine's load cannot change the verdict. First a full run counts the
/// checks and the most CPU time between two; then the stop flag is set at chosen
/// checks, early to last, and the run must give up with only a few checks after.
fn assert_stops_at_once(what: &str, run: &(dyn Fn(Stop<'_>) -> bool + Sync)) {
    use std::sync::atomic::AtomicUsize;
    let _pool_guard = POOL_TEST_GUARD.write().unwrap_or_else(|e| e.into_inner());
    let last: Mutex<HashMap<std::thread::ThreadId, f64>> = Mutex::new(HashMap::new());
    let checks = AtomicUsize::new(0);
    let widest = Mutex::new(0.0f64);
    let caller = std::thread::current().id();
    last.lock().unwrap().insert(caller, thread_cpu_ms());
    assert!(
        run(&|| {
            checks.fetch_add(1, Ordering::SeqCst);
            let now = thread_cpu_ms();
            // Pooled worker threads carry CPU time from earlier tests, so measure
            // inter-check gaps from each thread's first check in this run (`caller`
            // is seeded above).
            if let Some(prev) = last
                .lock()
                .unwrap()
                .insert(std::thread::current().id(), now)
            {
                let mut w = widest.lock().unwrap();
                *w = w.max(now - prev);
            }
            false
        }),
        "{what}: a run that is never stopped gives a result"
    );
    let tail = thread_cpu_ms() - last.lock().unwrap()[&caller];
    let total = checks.load(Ordering::SeqCst);
    let widest = widest.into_inner().unwrap().max(tail);
    println!(
        "{what}: {total} stop checks, at most {widest:.1} ms of CPU between two ({tail:.1} ms after the last)"
    );
    assert!(total >= 20, "{what}: only {total} stop checks");
    assert!(
        widest <= MAX_CPU_BETWEEN_CHECKS_MS,
        "{what}: {widest:.0} ms of CPU without looking at the stop flag"
    );
    for share in [0.05, 0.3, 0.6, 0.9, 1.0] {
        let at = ((total as f64 * share).round() as usize).clamp(1, total);
        let checks = AtomicUsize::new(0);
        let told = Mutex::new(None);
        let finished = run(&|| {
            let n = checks.fetch_add(1, Ordering::SeqCst) + 1;
            if n == at {
                *told.lock().unwrap() = Some(Instant::now());
            }
            n >= at
        });
        let late = told.into_inner().unwrap().expect("stopped").elapsed();
        let after = checks.load(Ordering::SeqCst) - at;
        println!(
            "{what}: stopped at check {at} of {total}: {after} more checks, {:.1} ms",
            late.as_secs_f64() * 1e3
        );
        assert!(
            !finished,
            "{what}: stopped at check {at}, it still gave a result"
        );
        assert!(
            after <= MAX_CHECKS_AFTER_STOP,
            "{what}: stopped at check {at}, {after} more checks"
        );
        assert!(
            late < HANG_GUARD,
            "{what}: stopped at check {at}, took {late:?}"
        );
    }
}

fn stop_test_channels() -> (Decisions, Vec<ChannelMeasurements>) {
    let left = db_curve(80.0, 300.0, 1.5, 6.0);
    let right = db_curve(80.0, 3_000.0, 1.0, -5.0);
    let spots = two_spots(left, right);
    (
        Decisions::for_scenario(ScenarioKind::Laptop),
        build_channel_measurements(&spots, &[], Some(&flat_cal())),
    )
}

/// Stop ends a solve at its next check wherever it is (the ideal, the realization,
/// the plots), and the stopped solve returns nothing.
#[test]
fn a_stopped_solve_ends_at_its_next_check() {
    let (d, channels) = stop_test_channels();
    assert_stops_at_once("solve", &|stop| {
        compute_solve_until(&d, &channels, stop).is_some()
    });
}

/// The Measure loop's solve: starting from the last round's correction keeps it
/// exactly when the measurements moved by less than the repeatability floor
/// (here a floor far over the change), even though a cold solve of the changed
/// measurements fits something else.
#[test]
fn solve_from_the_last_correction_keeps_it_under_the_floor() {
    let _pool_guard = pool_test_read();
    let (d, channels) = stop_test_channels();
    let first = compute_solve(&d, &channels);
    let changed = build_channel_measurements(
        &two_spots(
            db_curve(80.0, 300.0, 1.5, 5.5),
            db_curve(80.0, 3_000.0, 1.0, -4.5),
        ),
        &[],
        Some(&flat_cal()),
    );
    let kept =
        compute_solve_from_until(&d, &changed, Some(&first.primary), 10.0, &never).expect("solve");
    assert_eq!(
        kept.primary.correction, first.primary.correction,
        "under the floor the last correction is kept exactly"
    );
    let cold = compute_solve(&d, &changed);
    assert_ne!(
        cold.primary.correction, first.primary.correction,
        "a cold solve of the changed measurements moves"
    );
}

/// Export's fitting (every app's own limits, and the one EQ for both speakers) stops
/// the same way (fault 43): before, nothing could stop it.
#[test]
fn a_stopped_export_fit_ends_at_its_next_check() {
    let (d, channels) = stop_test_channels();
    let solved = {
        let _pool_guard = pool_test_read();
        compute_solve(&d, &channels)
    };
    let profiles = flatfield_export::builtin_profiles();
    assert_stops_at_once("one-EQ fit", &|stop| {
        realize_one_eq_until(&solved, &profiles, stop).is_some()
    });
    assert_stops_at_once("per-app fit", &|stop| {
        realize_profiles_until(&solved, &profiles, stop).is_some()
    });
}

/// Poll until the in-flight background solve has landed.
fn wait_until_solved(
    rs: &mut ReviewState,
    ctx: &egui::Context,
    spots: &[Option<SpotMeasurement>],
    cal: Option<&Calibration>,
) {
    let deadline = Instant::now() + Duration::from_secs(600);
    while rs.is_solving() {
        assert!(
            Instant::now() < deadline,
            "background solve did not finish within 600 s"
        );
        rs.poll(ctx, spots, &[], cal);
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The key is rebuilt on the UI thread whenever `poll` runs, so its cost
/// must stay far below a frame. Measures a two-spot stereo session
/// (2 speakers x 2 spots x 480 grid points + a 5-row calibration).
#[test]
fn solve_key_cost_for_a_two_spot_stereo_session() {
    let cal = Some(flat_cal());
    let spots = two_spots(
        db_curve(80.0, 300.0, 0.75, 2.5),
        db_curve(80.0, 3_000.0, 0.75, -2.0),
    );
    let channels = build_channel_measurements(&spots, &[], cal.as_ref());
    let decisions = Decisions::default();

    let mut ns: Vec<f64> = Vec::with_capacity(1_000);
    for _ in 0..1_000 {
        let t0 = Instant::now();
        let key = make_solve_key(&decisions, &channels, cal.as_ref());
        ns.push(t0.elapsed().as_secs_f64() * 1e9);
        black_box(&key);
    }
    ns.sort_by(f64::total_cmp);
    let median = ns[ns.len() / 2];
    let p95 = ns[ns.len() * 95 / 100];
    println!("SOLVE_KEY_COST two-spot stereo: median {median:.0} ns, p95 {p95:.0} ns per build");
    assert!(
        median < 1_000_000.0,
        "key build costs {median:.0} ns, budget is 1 ms per frame"
    );
}

/// Clearing measurements discards the solve. The next solve gets a new generation.
#[test]
fn clearing_measurements_discards_the_solve_and_the_next_one_lands() {
    let _pool_guard = pool_test_read();
    let ctx = egui::Context::default();
    let cal = Some(flat_cal());
    let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
    let spots = two_spots(flat(), flat());
    let mut rs = ReviewState::new();

    rs.poll(&ctx, &spots, &[], cal.as_ref());
    wait_until_solved(&mut rs, &ctx, &spots, cal.as_ref());
    assert!(rs.solved().is_some());

    // Clear all measurements (like clicking "New measurement").
    rs.poll(&ctx, &[], &[], cal.as_ref());
    assert!(rs.solved().is_none());
    assert!(rs.pending.is_none());
    assert!(!rs.is_solving());

    // Start a fresh solve and verify it lands cleanly.
    rs.poll(&ctx, &spots, &[], cal.as_ref());
    assert!(rs.is_solving(), "new solve after clear must be solving");
    wait_until_solved(&mut rs, &ctx, &spots, cal.as_ref());
    assert_eq!(rs.solved().map(|s| s.generation), Some(2));
}

/// Loading a target outside the setup's picker still starts and finishes a solve.
#[test]
fn selecting_curve_outside_scenario_order_starts_solve_and_finishes() {
    let _pool_guard = pool_test_read();
    let ctx = egui::Context::default();
    let cal = Some(flat_cal());
    let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
    let spots = two_spots(flat(), flat());
    let mut rs = ReviewState::new();
    rs.set_scenario(ScenarioKind::StereoRoom);
    assert!(!curves_for(rs.scenario()).contains(&HouseCurve::Laptop));

    rs.poll(&ctx, &spots, &[], cal.as_ref());
    wait_until_solved(&mut rs, &ctx, &spots, cal.as_ref());
    assert_eq!(rs.solves_started(), 1);

    let mut d = rs.decisions().clone();
    d.target = TargetPreset::Laptop;
    rs.set_decisions(d);
    rs.poll(&ctx, &spots, &[], cal.as_ref());
    assert_eq!(
        rs.solves_started(),
        2,
        "a changed target must start a solve"
    );
    wait_until_solved(&mut rs, &ctx, &spots, cal.as_ref());
    assert!(!rs.is_solving());
    assert_eq!(
        rs.solved().map(SolvedReview::curve),
        Some(HouseCurve::Laptop)
    );
}

/// B4: Knob, channel-mode, reset, and scenario changes mid-solve must cancel the
/// stale solve and start the new one immediately instead of waiting for curve 1.
#[test]
fn mid_solve_changes_cancel_stale_solve_at_once() {
    let _pool_guard = pool_test_read();
    let ctx = egui::Context::default();
    let cal = Some(flat_cal());
    let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
    let spots = two_spots(flat(), flat());
    let mut rs = ReviewState::new();
    rs.set_solve_delay_ms(500);

    // Start solve 1 (in flight during delay).
    rs.poll(&ctx, &spots, &[], cal.as_ref());
    assert_eq!(rs.solves_started(), 1);
    assert!(rs.is_solving());
    let cancel1 = Arc::clone(&rs.pending.as_ref().expect("solve 1").cancel);

    // 1) Knob change mid-solve.
    let mut d = rs.decisions().clone();
    d.bass_db = 2.5;
    rs.set_decisions(d);
    rs.poll(&ctx, &spots, &[], cal.as_ref());
    assert!(
        cancel1.load(Ordering::Relaxed),
        "knob change mid-solve must cancel stale solve at once"
    );
    assert_eq!(
        rs.solves_started(),
        2,
        "knob change mid-solve must start a new solve immediately"
    );
    let cancel2 = Arc::clone(&rs.pending.as_ref().expect("solve 2").cancel);

    // 2) Channel-mode change mid-solve.
    let mut d = rs.decisions().clone();
    d.channel_mode = ChannelModeChoice::PerSpeaker;
    rs.set_decisions(d);
    rs.poll(&ctx, &spots, &[], cal.as_ref());
    assert!(
        cancel2.load(Ordering::Relaxed),
        "channel-mode change mid-solve must cancel stale solve at once"
    );
    assert_eq!(rs.solves_started(), 3);
    let cancel3 = Arc::clone(&rs.pending.as_ref().expect("solve 3").cancel);

    // 3) Reset mid-solve.
    rs.set_decisions(Decisions::for_scenario(ScenarioKind::Laptop));
    rs.poll(&ctx, &spots, &[], cal.as_ref());
    assert!(
        cancel3.load(Ordering::Relaxed),
        "reset mid-solve must cancel stale solve at once"
    );
    assert_eq!(rs.solves_started(), 4);
    let cancel4 = Arc::clone(&rs.pending.as_ref().expect("solve 4").cancel);

    // 4) Scenario change mid-solve.
    rs.set_scenario(ScenarioKind::Stereo);
    rs.poll(&ctx, &spots, &[], cal.as_ref());
    assert!(
        cancel4.load(Ordering::Relaxed),
        "scenario change mid-solve must cancel stale solve at once"
    );
    assert_eq!(rs.solves_started(), 5);
    // Cancel final delayed worker so the test finishes cleanly.
    drop(rs);
}

/// N1: Legacy `decisions.json` with `"nearfield"` or `"room"` must reset bass and
/// treble tilt knobs to 0 so the old tilt/bass is not double-applied on top of the
/// house curve; current curve names keep their saved knobs.
#[test]
fn legacy_decisions_json_resets_moved_knobs_and_keeps_new_curves() {
    let legacy_nearfield = r#"{
        "target": "nearfield",
        "bass_db": 1.0,
        "treble_tilt_db_per_oct": -0.5,
        "max_boost_db": 4.5,
        "correct_up_to_hz": 8000.0,
        "channel_mode": "per_speaker"
    }"#;
    let d: Decisions = serde_json::from_str(legacy_nearfield).expect("parse nearfield");
    assert_eq!(d.target, TargetPreset::Laptop);
    assert_eq!(d.bass_db, 0.0, "legacy nearfield bass_db must reset to 0");
    assert_eq!(
        d.treble_tilt_db_per_oct, 0.0,
        "legacy nearfield treble_tilt must reset to 0"
    );
    assert_eq!(d.max_boost_db, 4.5);
    assert_eq!(d.correct_up_to_hz, 8000.0);
    assert_eq!(d.channel_mode, ChannelModeChoice::PerSpeaker);

    let legacy_room = r#"{
        "target": "room",
        "bass_db": 2.0,
        "treble_tilt_db_per_oct": -0.5,
        "max_boost_db": 3.0,
        "correct_up_to_hz": 10000.0,
        "channel_mode": "linked"
    }"#;
    let d: Decisions = serde_json::from_str(legacy_room).expect("parse room");
    assert_eq!(d.target, TargetPreset::HarmanRoom);
    assert_eq!(d.bass_db, 0.0, "legacy room bass_db must reset to 0");
    assert_eq!(
        d.treble_tilt_db_per_oct, 0.0,
        "legacy room treble_tilt must reset to 0"
    );

    let current_laptop = r#"{
        "target": "laptop",
        "bass_db": 2.0,
        "treble_tilt_db_per_oct": -0.5,
        "max_boost_db": 6.0,
        "correct_up_to_hz": 10000.0,
        "channel_mode": "linked"
    }"#;
    let d: Decisions = serde_json::from_str(current_laptop).expect("parse laptop");
    assert_eq!(d.target, TargetPreset::Laptop);
    assert_eq!(d.bass_db, 2.0);
    assert_eq!(d.treble_tilt_db_per_oct, -0.5);

    let car = current_laptop.replace("\"laptop\"", "\"car\"");
    let d: Decisions = serde_json::from_str(&car).expect("parse retired Car target");
    assert_eq!(d.target, TargetPreset::HarmanRoom);
    assert_eq!(d.bass_db, 2.0);
}

/// Setting the saved scenario before the saved decisions preserves both.
#[test]
fn set_scenario_before_set_decisions_preserves_scenario_and_decisions() {
    let mut rs = ReviewState::new();
    rs.set_scenario(ScenarioKind::StereoRoom);
    assert_eq!(rs.scenario(), ScenarioKind::StereoRoom);
    assert_eq!(rs.decisions().target, TargetPreset::HarmanRoom);
    assert_eq!(default_curve(rs.scenario()), HouseCurve::HarmanRoom);

    let custom = Decisions {
        target: TargetPreset::Bk1974,
        bass_db: 1.5,
        ..Decisions::for_scenario(ScenarioKind::StereoRoom)
    };
    rs.set_decisions(custom.clone());
    assert_eq!(rs.scenario(), ScenarioKind::StereoRoom);
    assert_eq!(rs.decisions(), &custom);
}

/// A solve that dies says so and offers Try again, which solves again; it never
/// waits for ever.
#[test]
fn a_failed_solve_offers_try_again() {
    use egui_kittest::{Harness, kittest::Queryable as _};
    let _pool_guard = pool_test_read();
    let ctx = egui::Context::default();
    let cal = Some(flat_cal());
    let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
    let spots = two_spots(flat(), flat());
    let mut rs = ReviewState::new();
    rs.poll(&ctx, &spots, &[], cal.as_ref());
    // The solve in flight dies.
    rs.pending = Some(PendingSolve {
        job: Worker::start(&ctx, || -> Option<SolvedReview> { panic!("solver died") }),
        cancel: Arc::new(AtomicBool::new(false)),
    });
    let began = Instant::now();
    while rs.is_solving() {
        assert!(began.elapsed() < Duration::from_secs(10), "still solving");
        std::thread::sleep(Duration::from_millis(5));
        rs.poll(&ctx, &spots, &[], cal.as_ref());
    }
    let mut h = Harness::builder()
        .with_context_setup(crate::theme::install_fonts)
        .build_ui_state(
            |ui, (rs, spots): &mut (ReviewState, Vec<Option<SpotMeasurement>>)| {
                let tokens = crate::theme::apply_theme_to_ui(ui, crate::theme::ThemeMode::Dark);
                let ctx = ui.ctx().clone();
                rs.draw(ui, &ctx, &tokens, spots, false, (None, None));
            },
            (rs, spots),
        );
    h.get_by_label("Try again").click_accesskit();
    h.step();
    h.step();
    let (rs, spots) = h.state_mut();
    rs.poll(&ctx, spots, &[], cal.as_ref());
    assert_eq!(rs.solves_started(), 2, "Try again starts a new solve");
}

#[test]
fn invalid_decisions_bounds_are_rejected() {
    for bad in [
        r#"{"target":"laptop","bass_db":1e100,"treble_tilt_db_per_oct":0.0,"max_boost_db":6.0,"correct_up_to_hz":20000.0,"channel_mode":"linked"}"#,
        r#"{"target":"laptop","bass_db":0.0,"treble_tilt_db_per_oct":0.0,"max_boost_db":-5.0,"correct_up_to_hz":20000.0,"channel_mode":"linked"}"#,
        r#"{"target":"laptop","bass_db":0.0,"treble_tilt_db_per_oct":0.0,"max_boost_db":6.0,"correct_up_to_hz":10.0,"channel_mode":"linked"}"#,
    ] {
        assert!(serde_json::from_str::<Decisions>(bad).is_err(), "{bad}");
    }
}

#[test]
fn review_verdict_empty_range_scored_points_and_asymmetry() {
    let _pool_guard = pool_test_read();
    use crate::chart::{Line, hz_edge};
    assert_eq!(Line::After.names().1, "After (predicted)");
    let (freqs, base) = (grid(), db_curve(75.0, 800.0, 0.7, 5.0));
    let mk = |name: &str, q: f64| {
        let s0 = freqs
            .iter()
            .zip(&base)
            .map(|(&f, &v)| if f < q { f64::NAN } else { v })
            .collect();
        ChannelMeasurements {
            name: name.into(),
            positions: vec![s0, base.clone()],
            weights: vec![1.0, 1.0],
        }
    };
    let mut d = Decisions::for_scenario(ScenarioKind::Stereo);
    (d.target, d.correct_up_to_hz) = (TargetPreset::HarmanRoom, 500.0);
    let e = compute_solve(&d, &[mk("Left", 550.0), mk("Right", 550.0)]);
    let es = e.summary_sentence.to_lowercase();
    assert!(es.contains("not enough was measured") && !es.contains("0.0 db"));
    assert!(e.session_miss().1.is_nan());
    let m = compute_solve(&d, &[mk("Left", 0.0), mk("Right", 550.0)]);
    assert!(m.summary_sentence.contains("Right speaker did not"));
    d.correct_up_to_hz = FULL_RANGE_HZ;
    for (ql, qr, must) in [
        (215.0, 215.0, "too quiet"),
        (
            0.0,
            150.0,
            "Only the left speaker was loud enough to measure below",
        ),
    ] {
        let s = compute_solve(&d, &[mk("Left", ql), mk("Right", qr)]);
        assert!(
            s.summary_sentence.contains(must),
            "{:?}",
            s.summary_sentence
        );
        for sp in &s.speaker_plots {
            let (lo, hi) = sp.scored_range.unwrap();
            let (a, b) = (hz_edge(lo), hz_edge(hi));
            assert!(s.summary_sentence.contains(&a) && s.summary_sentence.contains(&b));
        }
    }
}
