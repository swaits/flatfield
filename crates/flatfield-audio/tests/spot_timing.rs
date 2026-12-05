//! Timeline of one full spot on the fake backend (the owner: "the sweeping could
//! be faster, maybe not the individual sweeps, but the time between them").
//!
//! Records every play-and-record call's audio shape and wall time while
//! [`measure_spot`] runs a representative spot (stereo laptop: 3 sweeps per
//! speaker plus the all-together sweep), prints the timeline, and holds the
//! spot's idle time — audio time in which no sweep is playing — under a budget.
//!
//! The idle figure is audio time, not wall time: the fake backend runs far
//! faster than real time, and the person's experience is the audio clock. What
//! that clock cannot see (stream open/close and route checks on real hardware)
//! scales with the number of play-and-record calls, so the call count is
//! budgeted too.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use flatfield_audio::spot::{
    Phase, SpotChannel, SpotEvent, SpotRequest, SpotResult, TakeObserver, TargetResult,
    measure_spot,
};
use flatfield_audio::{
    AudioError, Backend, Capture, DEFAULT_PLAN_TAIL_S, DeviceInfo, FakeBackend, MeasureRequest,
    PlayRecordRequest, RecordRequest, Result, dbfs_to_linear, measure,
};
use flatfield_dsp::fft;
use flatfield_dsp::response::{db, log_grid, response};
use flatfield_dsp::sim::Rng;
use flatfield_dsp::sweep::Sweep;
use flatfield_dsp::timing::{self, RefParams, StimulusPlan, TimingConfig};

/// Laptop preset sweep length (SPEC §5.1): 2^18 samples at 48 kHz.
const SWEEP: usize = 1 << 18;
const FS: f64 = 48_000.0;
/// Idle (audio time not playing a sweep) allowed per spot, seconds. Measured
/// ~16.5 s; with a 1.5 s decay tail and a 1 s capture tail ~19.9 s; with one
/// play-and-record per sweep ~28.1 s; with every capture tail covering the whole
/// 2 s latency search ~21.0 s; with the first tail covering 0.9 s and later ones
/// the measured latency ~16.2 s.
const IDLE_BUDGET_S: f64 = 17.0;

/// One play-and-record call as seen from outside.
#[derive(Clone)]
struct Call {
    stimulus: usize,
    pre_roll: usize,
    tail: usize,
    channels: usize,
    started: Instant,
    ended: Instant,
}

/// The latency part of a call's capture tail, in seconds: the tail minus the drift room
/// `capture_tail_samples` adds (the stimulus length at the default 1000 ppm search limit,
/// rounded up), so these tests keep checking the latency fit exactly.
fn latency_tail_s(c: &Call) -> f64 {
    let drift = (c.stimulus as f64 * 1000.0 * 1e-6).ceil() as usize;
    (c.tail - drift) as f64 / FS
}

/// Wraps the fake backend and records every call's shape and wall times.
struct Timeline {
    inner: FakeBackend,
    calls: std::sync::Mutex<Vec<Call>>,
}

impl Backend for Timeline {
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        self.inner.devices()
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        let started = Instant::now();
        let cap = self.inner.play_record(o, i, req.clone())?;
        self.calls.lock().unwrap().push(Call {
            stimulus: req.stimulus.len(),
            pre_roll: req.pre_roll_samples,
            tail: req.tail_samples,
            channels: req.output_channels().len(),
            started,
            ended: Instant::now(),
        });
        Ok(cap)
    }
    fn record(&self, i: &str, req: RecordRequest) -> Result<Capture> {
        self.inner.record(i, req)
    }
}

fn spot_request() -> SpotRequest {
    SpotRequest::new(
        flatfield_audio::MeasureRequest::new("Fake Output", "Fake UMIK-1"),
        vec![
            SpotChannel {
                index: 0,
                label: "Left".into(),
            },
            SpotChannel {
                index: 1,
                label: "Right".into(),
            },
        ],
    )
}

/// Run one representative spot on a flat speaker (−6 dB, 4 ms latency) and
/// return its result with the recorded call timeline.
fn run_spot() -> (flatfield_audio::spot::SpotResult, Vec<Call>) {
    let mut inner = FakeBackend::delay_gain(192, 0.5);
    inner.progress_pace = std::time::Duration::ZERO;
    let be = Timeline {
        inner,
        calls: std::sync::Mutex::new(Vec::new()),
    };
    let (tx, _rx) = mpsc::channel();
    let res = measure_spot(&be, &spot_request(), &tx).expect("spot succeeds");
    drop(tx);
    let calls = be.calls.lock().unwrap().clone();
    (res, calls)
}

#[test]
fn spot_idle_time_is_under_budget_and_results_stay_correct() {
    let (res, calls) = run_spot();
    let fs = FS;
    let sweep_s = SWEEP as f64 / fs;

    // No check dropped: 3 kept sweeps per speaker plus the together sweep.
    let targets: Vec<&flatfield_audio::spot::TargetResult> =
        res.channels.iter().chain(res.together.as_ref()).collect();
    assert_eq!(targets.len(), 3, "two speakers plus together");
    let takes: usize = targets.iter().map(|t| t.takes.len()).sum();
    for t in &targets {
        assert_eq!(t.takes.len(), 3, "{}", t.label);
        assert!(!t.combined.need_retake, "{}", t.label);
    }
    assert_eq!(takes, 9);

    // The measurement itself stays correct: every target still measures the
    // flat −6 dB speaker to within 0.15 dB.
    let grid = log_grid(100.0, 15_000.0, 48);
    for t in &targets {
        let resp = response(
            &t.combined.ir.samples,
            t.combined.ir.fs,
            t.combined.ir.t0,
            &grid,
        );
        let worst = resp
            .iter()
            .map(|&c| (db(c) - 20.0 * 0.5f64.log10()).abs())
            .fold(0.0f64, f64::max);
        assert!(worst < 0.15, "{}: worst {worst:.3} dB", t.label);
    }

    // Timeline. Sweeps are the product; everything else is idle.
    println!("spot timeline (audio seconds at {fs:.0} Hz)");
    println!(
        "{:>5} {:>8} {:>9} {:>7} {:>8} {:>8} {:>12}",
        "call", "stim_s", "preroll", "tail_s", "chans", "wall_ms", "gap_ahead_ms"
    );
    let mut prev_end: Option<Instant> = None;
    for (k, c) in calls.iter().enumerate() {
        let gap = prev_end
            .map(|p| c.started.saturating_duration_since(p).as_millis())
            .unwrap_or(0);
        println!(
            "{:>5} {:>8.3} {:>9} {:>7.2} {:>8} {:>8.1} {:>12}",
            k + 1,
            c.stimulus as f64 / fs,
            c.pre_roll,
            c.tail as f64 / fs,
            c.channels,
            c.ended.saturating_duration_since(c.started).as_secs_f64() * 1000.0,
            gap,
        );
        prev_end = Some(c.ended);
    }

    let audio: f64 = calls
        .iter()
        .map(|c| (c.pre_roll + c.stimulus + c.tail) as f64 / fs)
        .sum();
    let sweep_audio = takes as f64 * sweep_s;
    let idle = audio - sweep_audio;

    // Per-target idle: the calls split evenly over the targets (Left, Right,
    // together), each target owning the same number of calls.
    let per_target = calls.len() / 3;
    let sweep_s_target = 3.0 * sweep_s;
    println!("\ncalls per target: {per_target} (sweeps per target: 3, sweep {sweep_s:.3} s)");
    for (j, t) in targets.iter().enumerate() {
        let group = &calls[j * per_target..(j + 1) * per_target];
        let a: f64 = group
            .iter()
            .map(|c| (c.pre_roll + c.stimulus + c.tail) as f64 / fs)
            .sum();
        println!(
            "{:>12}: audio {a:6.2} s, sweeps {sweep_s_target:5.2} s, idle {:5.2} s",
            t.label,
            a - sweep_s_target
        );
    }

    let wall_between: f64 = calls
        .windows(2)
        .map(|w| {
            w[1].started
                .saturating_duration_since(w[0].ended)
                .as_secs_f64()
        })
        .sum();
    let wall_total = calls
        .first()
        .zip(calls.last())
        .map(|(f, l)| l.ended.saturating_duration_since(f.started).as_secs_f64())
        .unwrap_or(0.0);

    println!("\nspot totals");
    println!("  play-and-record calls : {}", calls.len());
    println!("  audio (with capture)  : {audio:.2} s");
    println!("  of which sweeps       : {sweep_audio:.2} s ({takes} sweeps)");
    println!("  idle (not sweeping)   : {idle:.2} s (budget < {IDLE_BUDGET_S:.1} s)");
    println!(
        "  wall on fake backend  : {wall_total:.2} s total, {wall_between:.2} s between calls (analysis; a real backend adds stream open/close and route checks per call)"
    );
    println!(
        "  8 spots               : idle {idle8:.0} s, audio {audio8:.0} s (plus 3 s countdown per spot from the app)",
        idle8 = idle * 8.0,
        audio8 = audio * 8.0
    );

    assert!(
        idle < IDLE_BUDGET_S,
        "idle {idle:.2} s per spot is over the {IDLE_BUDGET_S} s budget"
    );
    // Every extra call costs a real-hardware stream open, route check and
    // xrun-count wait, so the call count is part of the budget.
    assert_eq!(calls.len(), 3, "one play-and-record per target");
}

#[test]
fn error_shapes_pass_through_the_recorder() {
    // Sanity for the harness itself: a rate mismatch still surfaces as an
    // error through the recording wrapper.
    let mut inner = FakeBackend::delay_gain(192, 0.5).with_rates(44_100, 48_000);
    inner.progress_pace = std::time::Duration::ZERO;
    let be = Timeline {
        inner,
        calls: std::sync::Mutex::new(Vec::new()),
    };
    let (tx, _rx) = mpsc::channel();
    let err = measure_spot(&be, &spot_request(), &tx).unwrap_err();
    assert!(matches!(
        err,
        flatfield_audio::MeasureError::Audio(AudioError::SampleRateMismatch { .. })
    ));
}

#[test]
fn stop_mid_sweep_is_honoured_promptly() {
    // Paced like the app tests (real-time progress). Stopping mid-sweep must
    // end the run at once: the backend marks the capture stopped and the spot
    // returns Stopped. A fake backend that ground through the rest of its
    // buffer after the stop measured 5-8 s here (SCHED_IDLE, loaded machine);
    // healthy is well under a second.
    let mut inner = FakeBackend::delay_gain(192, 0.5);
    inner.progress_pace = std::time::Duration::from_millis(50);
    let be = Timeline {
        inner,
        calls: std::sync::Mutex::new(Vec::new()),
    };
    let (tx, rx) = mpsc::channel();
    let req = spot_request();
    let stop = req.base.stop.clone();
    let worker = std::thread::spawn(move || {
        let r = measure_spot(&be, &req, &tx);
        drop(tx);
        r
    });
    // Wait for the first sweep event, then stop mid-sweep.
    while let Ok(e) = rx.recv() {
        if matches!(e.phase, flatfield_audio::spot::Phase::Sweep { .. }) {
            break;
        }
    }
    stop.stop();
    let t0 = Instant::now();
    let res = worker.join().unwrap();
    let ms = t0.elapsed().as_secs_f64() * 1e3;
    println!("stop-to-return: {ms:.1} ms");
    assert!(
        matches!(res, Err(flatfield_audio::MeasureError::Stopped)),
        "{res:?}"
    );
    assert!(ms < 2_000.0, "stop took {ms:.1} ms");
}

/// A flat −6 dB speaker behind a sound card `delay` samples late.
fn late_backend(delay: usize) -> FakeBackend {
    let mut be = FakeBackend::delay_gain(delay, 0.5);
    be.progress_pace = std::time::Duration::ZERO;
    be
}

fn targets(res: &SpotResult) -> impl Iterator<Item = &TargetResult> {
    res.channels.iter().chain(res.together.as_ref())
}

/// Reopening a saved session re-analyses every stored take from its raw capture
/// (the app's `SpotMeasurement::from_captures`; a take that fails is silently
/// left out of the median). So every stored take must analyse again, to the
/// same IR, including with a sound card near the 0.5 s limit of the search for
/// the first timing chirp.
#[test]
fn every_stored_take_reanalyses_to_the_same_response() {
    for delay in [192, 23_500] {
        let (tx, _rx) = mpsc::channel();
        let req = spot_request();
        let res = measure_spot(&late_backend(delay), &req, &tx).expect("spot succeeds");
        for t in targets(&res) {
            assert_eq!(t.takes.len(), 3, "{}", t.label);
            for (k, take) in t.takes.iter().enumerate() {
                let amp = dbfs_to_linear(take.effective_level_dbfs);
                let sweep = Sweep::new(req.base.preset.params(FS, amp));
                let mut r = RefParams::default_at(FS);
                r.amplitude = amp;
                let plan = StimulusPlan::new(1, 0, 0, &sweep, &r, req.base.tail_s);
                let again = timing::analyze(
                    take.capture.trimmed_to_playback(),
                    &plan,
                    &sweep,
                    &r.signal(),
                    &TimingConfig::default(),
                )
                .unwrap_or_else(|e| {
                    panic!(
                        "{} take {} (delay {delay}): {e}; {} samples stored",
                        t.label,
                        k + 1,
                        take.capture.samples.len()
                    )
                });
                assert!(again.ir.samples == take.ir.samples, "{} {}", t.label, k + 1);
                assert!(take.capture.playback_start > 0, "pre-roll is stored");
            }
        }
    }
}

/// A machine that drops out during any stream longer than two sweeps: one long
/// stream per speaker can never finish there, single sweeps can.
struct LongStreamsDrop {
    inner: FakeBackend,
    calls: AtomicUsize,
}

impl Backend for LongStreamsDrop {
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        self.inner.devices()
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if req.stimulus.len() > 2 * SWEEP {
            return Err(AudioError::Backend(format!(
                "{}: test",
                flatfield_audio::cpal_backend::DROPOUT
            )));
        }
        self.inner.play_record(o, i, req)
    }
    fn record(&self, i: &str, req: RecordRequest) -> Result<Capture> {
        self.inner.record(i, req)
    }
}

#[test]
fn a_machine_that_drops_out_on_long_streams_still_finishes_the_spot() {
    let be = LongStreamsDrop {
        inner: late_backend(192),
        calls: AtomicUsize::new(0),
    };
    let (tx, _rx) = mpsc::channel();
    let res = measure_spot(&be, &spot_request(), &tx).expect("spot succeeds one sweep at a time");
    for t in targets(&res) {
        assert_eq!(t.takes.len(), 3, "{}", t.label);
    }
    // Per target: the long stream once, then three single sweeps.
    assert_eq!(be.calls.load(Ordering::SeqCst), 3 * 4);
}

#[test]
fn progress_moves_through_every_sweep_and_never_goes_back() {
    let (tx, rx) = mpsc::channel();
    measure_spot(&late_backend(192), &spot_request(), &tx).expect("spot succeeds");
    drop(tx);
    let ev: Vec<SpotEvent> = rx.iter().collect();
    for w in ev.windows(2) {
        assert!(
            w[1].overall >= w[0].overall - 1e-9,
            "progress went back from {:.4} to {:.4} at {:?}",
            w[0].overall,
            w[1].overall,
            w[1].phase
        );
    }
    for k in 1..=3 {
        let mut seen: Vec<f64> = ev
            .iter()
            .filter(|e| e.target == "Left" && e.repeat == k)
            .filter(|e| matches!(e.phase, Phase::Sweep { .. }))
            .map(|e| e.overall)
            .collect();
        let events = seen.len();
        seen.dedup();
        assert!(
            events > 50 && seen.len() > 50,
            "sweep {k}: {} progress values in {events} events",
            seen.len()
        );
    }
}

/// Autosave callbacks come take by take and then the verdicts, speaker by
/// speaker; a sweep that cannot be analysed does not lose the ones before it.
#[test]
fn takes_are_saved_in_order_and_a_failed_sweep_keeps_the_earlier_ones() {
    fn logged(be: &dyn Backend) -> (Vec<String>, bool) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (a, b) = (Arc::clone(&log), Arc::clone(&log));
        let mut req = spot_request();
        req.observer = Some(TakeObserver {
            on_take: Arc::new(move |label, _played, take, _res| {
                a.lock().unwrap().push(format!("take {label} {take}"));
            }),
            on_verdicts: Arc::new(move |label, reports| {
                b.lock()
                    .unwrap()
                    .push(format!("verdicts {label} {}", reports.len()));
            }),
        });
        let (tx, _rx) = mpsc::channel();
        let ok = measure_spot(be, &req, &tx).is_ok();
        let log = log.lock().unwrap().clone();
        (log, ok)
    }

    let (log, ok) = logged(&late_backend(192));
    assert!(ok);
    let want: Vec<String> = ["Left", "Right", "All together"]
        .iter()
        .flat_map(|l| {
            [
                format!("take {l} 1"),
                format!("take {l} 2"),
                format!("take {l} 3"),
                format!("verdicts {l} 3"),
            ]
        })
        .collect();
    assert_eq!(log, want);

    // The last timing chirp is lost: the third sweep cannot be analysed.
    let mut broken = FakeBackend::with_closure(|played| {
        let mut y: Vec<f64> = played.iter().map(|v| 0.5 * v).collect();
        let n = y.len();
        y[n - 12_000..].fill(0.0);
        y
    });
    broken.progress_pace = std::time::Duration::ZERO;
    let (log, ok) = logged(&broken);
    assert!(!ok);
    assert_eq!(log, ["take Left 1", "take Left 2"]);
}

/// The decay tail after each sweep was shortened from 1.5 s. In a live room
/// (reverberation time 0.9 s) the shorter tail measures the same response.
#[test]
fn the_shorter_decay_tail_measures_a_live_room_the_same() {
    // The tail must hold the whole IR window plus the 10 ms the analysis closes
    // before the end chirp, at 48 and at 44.1 kHz.
    let cfg = TimingConfig::default();
    for fs in [44_100.0, FS] {
        let window = (cfg.ir_len - cfg.ir_pre) as f64 / fs;
        assert!(DEFAULT_PLAN_TAIL_S >= window + 0.02, "{window} s at {fs}");
    }

    let mut rng = Rng::new(7);
    let mut room = vec![0.0f64; (1.2 * FS) as usize];
    room[0] = 0.5;
    for (n, v) in room.iter_mut().enumerate().skip(96) {
        *v = 0.01 * rng.gaussian() * (-6.9 * n as f64 / (0.9 * FS)).exp();
    }
    let mut be = FakeBackend::with_closure(move |played| fft::convolve(played, &room));
    be.progress_pace = std::time::Duration::ZERO;
    let grid = log_grid(60.0, 18_000.0, 48);
    let measured = |tail_s: f64| {
        let mut req = MeasureRequest::new("Fake Output", "Fake UMIK-1");
        req.tail_s = tail_s;
        let m = measure(&be, req).expect("measures");
        response(&m.ir.samples, m.ir.fs, m.ir.t0, &grid)
    };
    let (long, short) = (measured(1.5), measured(DEFAULT_PLAN_TAIL_S));
    let worst = long
        .iter()
        .zip(&short)
        .map(|(&a, &b)| (db(a) - db(b)).abs())
        .fold(0.0f64, f64::max);
    println!("live room, 1.5 s vs {DEFAULT_PLAN_TAIL_S} s tail: worst {worst:.4} dB");
    assert!(worst < 0.05, "worst {worst:.4} dB");
}

/// The first stream's capture tail covers 0.9 s of latency (the spot does not know
/// the sound card's yet); later streams cover what the sweeps measured. A sound card
/// 1.5 s late loses only the first stream's last end reference: that sweep is taken
/// again over the whole search window, and every take measures the true latency.
#[test]
fn a_latency_beyond_the_first_tail_still_measures_every_sweep() {
    let delay = 72_000; // 1.5 s
    let mut inner = late_backend(delay);
    inner.progress_pace = std::time::Duration::ZERO;
    let be = Timeline {
        inner,
        calls: std::sync::Mutex::new(Vec::new()),
    };
    let (tx, _rx) = mpsc::channel();
    let res = measure_spot(&be, &spot_request(), &tx).expect("spot succeeds");
    for t in targets(&res) {
        assert_eq!(t.takes.len(), 3, "{}", t.label);
        for (k, take) in t.takes.iter().enumerate() {
            assert!(
                (take.latency_s - delay as f64 / FS).abs() < 1e-3,
                "{} take {}: latency {}",
                t.label,
                k + 1,
                take.latency_s
            );
        }
    }
    let calls = be.calls.lock().unwrap().clone();
    let tails: Vec<f64> = calls.iter().map(latency_tail_s).collect();
    println!("tails per call: {tails:?}");
    // Left: the stream, then its last sweep again; Right and together: one stream each.
    assert_eq!(calls.len(), 4, "tails {tails:?}");
    assert!((tails[0] - 1.0).abs() < 1e-9, "first tail {}", tails[0]);
    assert!(
        tails[1] > 2.0,
        "re-take covers the whole window: {}",
        tails[1]
    );
    for t in &tails[2..] {
        assert!((t - 1.75).abs() < 0.01, "fitted tail {t}");
    }
}

/// On a sound card a little late (0.65 s, as measured through PipeWire on a laptop)
/// every stream fits its tail: no sweep is taken twice, and streams after the first
/// cover only the measured latency.
#[test]
fn a_laptop_latency_needs_no_retake_and_later_tails_shrink() {
    let delay = 31_200; // 0.65 s
    let be = Timeline {
        inner: late_backend(delay),
        calls: std::sync::Mutex::new(Vec::new()),
    };
    let (tx, _rx) = mpsc::channel();
    measure_spot(&be, &spot_request(), &tx).expect("spot succeeds");
    let tails: Vec<f64> = be
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(latency_tail_s)
        .collect();
    assert_eq!(tails.len(), 3, "tails {tails:?}");
    assert!((tails[0] - 1.0).abs() < 1e-9, "first tail {}", tails[0]);
    for t in &tails[1..] {
        assert!((t - 0.9).abs() < 0.01, "fitted tail {t}");
    }
}
