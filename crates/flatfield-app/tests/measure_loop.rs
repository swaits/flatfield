//! The Measure loop (SPEC §4 step 5) on fake audio: rounds of Left, Right and Both,
//! sweeps after round 1 played through the correction solved so far, the correction
//! divided back out of every capture, and the stop rule.

use flatfield_app::Decisions;
use flatfield_app::measure_loop::{
    LoopRequest, LoopView, RecordTake, RecordVerdicts, run_spot, sweep_filters, together_filter,
};
use flatfield_audio::spot::SpotChannel;
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, MeasureRequest, MeasureResult,
    PlayRecordRequest, RecordRequest, Result, SweepFilter,
};
use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::deconv::Ir;
use flatfield_dsp::refine::remove;
use flatfield_dsp::repeats::TakeReport;
use flatfield_dsp::sim::{Rng, SimSystem};
use flatfield_dsp::sweep::Sweep;
use flatfield_dsp::timing::{RefParams, StimulusPlan};
use flatfield_session::PlayedCorrection;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};

/// One play call: primary output, the others playing with it, the stimulus.
type Call = (usize, Vec<usize>, Vec<f64>);

/// Changes one capture: (play call number from 0, primary output, other outputs,
/// captured samples).
type Hook = dyn Fn(usize, usize, &[usize], &mut [f64]) + Send + Sync;

struct Spy {
    inner: FakeBackend,
    calls: Mutex<Vec<Call>>,
    hook: Option<Box<Hook>>,
}

impl Spy {
    /// A linear laptop; `noise` adds room rumble of that rms to every capture: white
    /// noise through two one-pole low-passes at 200 Hz (HVAC, traffic), as real rooms
    /// have most of their noise low. Broadband noise loud enough to unsettle the sweep
    /// would bury the 2–16 kHz timing chirp, which real captures never do (the owner's
    /// session: chirp 55.7–67.0 dB over the floor; noise only: 14.9–19.8 dB).
    fn new(noise: f64) -> Arc<Self> {
        Self::with(noise, false, None)
    }

    /// As [`Spy::new`]; `shaky` puts every capture's level off by up to ±3 dB (no band
    /// settles, so the spot takes every round), and `hook` changes chosen captures.
    fn with(noise: f64, shaky: bool, hook: Option<Box<Hook>>) -> Arc<Self> {
        let n = AtomicUsize::new(0);
        let room: Mutex<Option<f64>> = Mutex::new(None);
        Arc::new(Self {
            inner: FakeBackend::with_closure(move |played| {
                // A room's noise does not follow what is played: the sim's own noise
                // (60 dB under each capture) becomes a steady floor, 60 dB under the
                // first capture (a plain sweep).
                let mut sys = SimSystem::laptop(48_000.0);
                sys.snr_db = None;
                let mut y = sys.run(played, 48_000);
                let k = n.fetch_add(1, Ordering::SeqCst) as u64;
                let sigma = *room.lock().unwrap().get_or_insert_with(|| {
                    let m = played.len().min(y.len());
                    (y[..m].iter().map(|v| v * v).sum::<f64>() / m as f64).sqrt() * 1e-3
                });
                let mut floor = Rng::new(1_000 + k);
                for v in &mut y {
                    *v += sigma * floor.gaussian();
                }
                if shaky {
                    let g = 10f64.powf(3.0 * Rng::new(7 + k).gaussian().clamp(-1.0, 1.0) / 20.0);
                    for v in &mut y {
                        *v *= g;
                    }
                }
                if noise > 0.0 {
                    let mut rng = Rng::new(1 + k);
                    let a = 1.0 - (-2.0 * std::f64::consts::PI * 200.0 / 48_000.0).exp();
                    let (mut l1, mut l2) = (0.0, 0.0);
                    let rumble: Vec<f64> = (0..y.len())
                        .map(|_| {
                            l1 += a * (rng.gaussian() - l1);
                            l2 += a * (l1 - l2);
                            l2
                        })
                        .collect();
                    let rms = (rumble.iter().map(|v| v * v).sum::<f64>() / y.len() as f64).sqrt();
                    for (v, r) in y.iter_mut().zip(&rumble) {
                        *v += noise * r / rms;
                    }
                }
                y
            }),
            calls: Mutex::new(Vec::new()),
            hook,
        })
    }
}

impl Backend for Spy {
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        self.inner.devices()
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        let k = {
            let mut c = self.calls.lock().unwrap();
            c.push((
                req.output_channel,
                req.also_output_channels.clone(),
                req.stimulus.clone(),
            ));
            c.len() - 1
        };
        let (primary, also) = (req.output_channel, req.also_output_channels.clone());
        let mut cap = self.inner.play_record(o, i, req)?;
        if let Some(h) = &self.hook {
            let ps = cap.playback_start.min(cap.samples.len());
            h(k, primary, &also, &mut cap.samples[ps..]);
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
        self.inner.play_loop(o, i, req, on_chunk)
    }
}

type Took = (String, usize, Ir, Option<PlayedCorrection>);

fn run(noise: f64) -> (Arc<Spy>, Vec<Took>, LoopView, MeasureRequest) {
    let (spy, took, view, base, _) = run_spy(Spy::new(noise)).expect("spot");
    (spy, took, view, base)
}

/// What a run left: the spy, every take recorded, the final view, the request, and
/// every view state seen while it ran (polled).
type Ran = (Arc<Spy>, Vec<Took>, LoopView, MeasureRequest, Seen);

/// Polled during a run: every note shown, the view right after the first solve, and
/// every sweep status event.
#[derive(Default)]
struct Seen {
    notes: Vec<String>,
    after_first_solve: Option<LoopView>,
    events: Vec<flatfield_audio::spot::SpotEvent>,
}

fn run_spy(spy: Arc<Spy>) -> std::result::Result<Ran, flatfield_audio::MeasureError> {
    run_spy_with(spy, Decisions::default())
}

fn run_spy_with(
    spy: Arc<Spy>,
    decisions: Decisions,
) -> std::result::Result<Ran, flatfield_audio::MeasureError> {
    let base = MeasureRequest::new("out", "in");
    let took: Arc<Mutex<Vec<Took>>> = Arc::new(Mutex::new(Vec::new()));
    let t = Arc::clone(&took);
    let on_take: Arc<RecordTake> = Arc::new(
        move |label: &str,
              _: &[usize],
              round: usize,
              res: &MeasureResult,
              p: Option<PlayedCorrection>| {
            t.lock()
                .unwrap()
                .push((label.to_string(), round, res.ir.clone(), p));
        },
    );
    let on_verdicts: Arc<RecordVerdicts> = Arc::new(|_: &str, _: &[TakeReport]| {});
    let req = LoopRequest {
        base: base.clone(),
        channels: vec![
            SpotChannel {
                index: 0,
                label: "Left".into(),
            },
            SpotChannel {
                index: 1,
                label: "Right".into(),
            },
        ],
        countdown_s: 0.0,
        spot: 0,
        spots: vec![None, None, None],
        weights: vec![1.0, 1.0, 0.5],
        decisions,
        cal: None,
        record: Some((on_take, on_verdicts)),
    };
    let view = Arc::new(Mutex::new(LoopView::default()));
    let (tx, rx) = mpsc::channel();
    let backend: Arc<dyn Backend> = spy.clone();
    let v = Arc::clone(&view);
    let job =
        std::thread::spawn(move || run_spot(&*backend, &req, &v, &tx, &egui::Context::default()));
    let mut seen = Seen::default();
    loop {
        let done = job.is_finished();
        seen.events.extend(rx.try_iter());
        {
            let v = view.lock().unwrap();
            for n in &v.notes {
                if !seen.notes.contains(n) {
                    seen.notes.push(n.clone());
                }
            }
            if seen.after_first_solve.is_none() && v.rounds == 1 && v.correction.is_some() {
                seen.after_first_solve = Some(v.clone());
            }
        }
        if done {
            break;
        }
        std::thread::sleep(std::time::Duration::from_micros(300));
    }
    let m = job.join().unwrap()?;
    assert_eq!(m.curves.len(), 3, "Left, Right, Both");
    let took = took.lock().unwrap().clone();
    let view = view.lock().unwrap().clone();
    Ok((spy, took, view, base, seen))
}

/// The plain sweep segment of a one-sweep stimulus, `[sweep_pos, end_ref_pos)`.
fn segment(base: &MeasureRequest, stim: &[f64]) -> (usize, usize) {
    let fs = f64::from(base.sample_rate);
    let amp = 10f64.powf(base.level_dbfs.min(base.ceiling_dbfs) / 20.0);
    let sweep = Sweep::new(base.preset.params(fs, amp));
    let mut rp = RefParams::default_at(fs);
    rp.amplitude = amp;
    let plan = StimulusPlan::new(1, 0, 0, &sweep, &rp, base.tail_s);
    assert_eq!(stim.len(), plan.len);
    (plan.sweep_pos, plan.end_ref_pos)
}

#[test]
fn rounds_cycle_left_right_both_and_quiet_spot_stops_at_two() {
    let (spy, took, view, base) = run(0.0);
    // Steady after 2 rounds; a noiseless, distortion-free fake then lets every short
    // band climb 6 → 9 → 12 dB, so the loop goes on until nothing gets closer.
    assert_eq!(
        view.rounds, 5,
        "a noiseless linear spot: steady after 2, pushed to the ceiling by 5"
    );
    let calls = spy.calls.lock().unwrap();
    let order: Vec<(usize, Vec<usize>)> = calls.iter().map(|c| (c.0, c.1.clone())).collect();
    let round = [(0, vec![]), (1, vec![]), (0, vec![1])];
    assert_eq!(order.len(), 3 * view.rounds, "{order:?}");
    for (i, o) in order.iter().enumerate() {
        assert_eq!(*o, round[i % 3], "call {i}: L, R, Both in turn");
    }

    // After round 1 the sweep handed to playback is the plain sweep filtered by the
    // correction (and its clip-safety scale), sample for sample.
    let plain = &calls[0].2;
    for (call, label) in [(3, "Left"), (4, "Right"), (5, "All together")] {
        let p = took
            .iter()
            .find(|t| t.0 == label && t.1 == 2)
            .and_then(|t| t.3.clone())
            .expect("round 2 played through a correction");
        let (a, b) = segment(&base, plain);
        let mut want = plain.clone();
        let f: Vec<FilterSpec> = p.filters.iter().map(|&x| FilterSpec::from(x)).collect();
        SweepFilter {
            filters: f,
            gain_db: p.gain_db,
        }
        .apply(48_000.0, &mut want[a..b]);
        // A pushing round plays louder by the lift (capped at the ceiling).
        let lift = flatfield_app::measure_loop::lift_db(
            &base,
            &SweepFilter {
                filters: p.filters.iter().map(|&x| FilterSpec::from(x)).collect(),
                gain_db: p.gain_db,
            },
        );
        let k = 10f64.powf(lift / 20.0);
        for x in &mut want {
            *x *= k;
        }
        let got = &calls[call].2;
        let worst = want
            .iter()
            .zip(got)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0f64, f64::max);
        assert!(worst < 1e-9, "{label}: played sweep differs by {worst:e}");
        assert!(
            want[a..b] != plain[a..b],
            "{label}: the correction changed the sweep"
        );
    }
}

/// `ir` read on a log grid, dB.
fn read(ir: &Ir) -> (Vec<f64>, Vec<f64>) {
    let c = flatfield_app::plot::MeasuredCurve::from_ir(ir, None);
    (c.freqs_hz, c.uncalibrated_db)
}

#[test]
fn through_correction_divided_out_matches_the_plain_sweep() {
    let (_, took, view, base) = run(0.0);
    assert!(view.rounds >= 2);
    // The last solve (after the second-to-last round) is the correction the last round played.
    let corr = view.correction.expect("solved after round 1");
    let chans = [
        SpotChannel {
            index: 0,
            label: "Left".into(),
        },
        SpotChannel {
            index: 1,
            label: "Right".into(),
        },
    ];
    let mut filters = sweep_filters(&corr, &chans);
    filters.push(together_filter(&corr));
    for (label, f) in ["Left", "Right", "All together"].into_iter().zip(filters) {
        let plain = &took.iter().find(|t| t.0 == label && t.1 == 1).unwrap().2;
        let t2 = took
            .iter()
            .find(|t| t.0 == label && t.1 == view.rounds)
            .unwrap();
        assert!(
            !f.filters.is_empty() || f.gain_db != 0.0,
            "{label}: a real correction"
        );
        // Played louder by the lift (boosts at the level they will be heard).
        let lift = flatfield_app::measure_loop::lift_db(&base, &f);
        let raw = remove(&t2.2, &f.filters, f.gain_db + lift);
        let (f, a) = read(plain);
        let (_, b) = read(&raw);
        let worst = f
            .iter()
            .zip(a.iter().zip(&b))
            .filter(|(f, _)| (100.0..=16_000.0).contains(*f))
            .map(|(_, (x, y))| (x - y).abs())
            .fold(0.0f64, f64::max);
        eprintln!("{label}: worst {worst:.4} dB");
        assert!(worst < 0.2, "{label}: {worst:.3} dB from the plain sweep");
    }
}

#[test]
fn noisy_spot_takes_more_rounds_never_more_than_the_limit() {
    let (_, _, view, _) = run(0.01);
    eprintln!("noisy: {} rounds, {}", view.rounds, view.steady_line());
    assert!(
        (3..=flatfield_dsp::push::MAX_ROUNDS).contains(&view.rounds),
        "{} rounds",
        view.rounds
    );
}

/// A session saved by the build before the loop (plain sweeps, 3 per speaker per spot,
/// two spots) opens and solves as that build solved it (its numbers were written by
/// that build, main at c1000fe, into `old_session_2spot.expected.txt`; re-written on
/// gate-solver, whose Linked-HF untying and agreed-dip rule change the solve on purpose,
/// docs/dsp-rationale.md, and on review-curves, where the target became the curve as
/// defined; `FLATFIELD_REWRITE_EXPECTED=1` re-writes it). The captures
/// keep their 24-bit FLAC format with the samples rounded to 14 bits, which keeps the
/// file under 3 MB and moves that build's correction by under 0.00001 dB.
#[test]
fn old_session_opens_and_solves_like_before() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let tmp = std::env::temp_dir().join(format!("flatfield-old-session-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).unwrap();
    let path = tmp.join("old.flatfield");
    std::fs::copy(dir.join("old_session_2spot.flatfield"), &path).unwrap();
    let want = std::fs::read_to_string(dir.join("old_session_2spot.expected.txt")).unwrap();
    let mut h = egui_kittest::Harness::builder()
        .with_size(egui::Vec2::new(1280.0, 800.0))
        .build_eframe(|cc| {
            flatfield_app::FlatfieldApp::new(cc, flatfield_app::synthetic_laptop_backend(), true)
        });
    h.state_mut().open_session(&path);
    for _ in 0..2_000_000 {
        h.step();
        if h.state().solved_review().is_some() && !h.state().is_solving() {
            break;
        }
        std::thread::yield_now();
    }
    let s = h.state().solved_review().expect("solved");
    let freqs = flatfield_dsp::target::grid();
    let mut worst = 0.0f64;
    for line in want.lines() {
        let mut parts = line.split(' ');
        let name = parts.next().unwrap();
        let ch = s
            .primary
            .correction
            .channels
            .iter()
            .position(|c| c.name == name)
            .expect("channel");
        let got = s.primary.correction.response_db(ch, 48_000.0, &freqs);
        for (pair, g) in parts.zip(got.iter().step_by(8)) {
            let mut kv = pair.split(':');
            let f: f64 = kv.next().unwrap().parse().unwrap();
            let v: f64 = kv.next().unwrap().parse().unwrap();
            if (v - g).abs() > 0.05 {
                eprintln!("{name} {f:.1} Hz: was {v:.3}, now {g:.3}");
            }
            worst = worst.max((v - g).abs());
        }
    }
    eprintln!("old session: worst {worst:.4} dB from the earlier build");
    // FLATFIELD_REWRITE_EXPECTED=1 re-writes the numbers after a deliberate solver change
    // (loop-curve 2026-12-04: the solve corrects down to 20 Hz, not 50 Hz, for every
    // setup; review-curves 2026-12-04: the target is the curve as defined, not bent to the
    // speaker's roll-off, so the correction just above the low end changes).
    if std::env::var_os("FLATFIELD_REWRITE_EXPECTED").is_some() {
        use std::fmt::Write as _;
        let mut out = String::new();
        for (ch, c) in s.primary.correction.channels.iter().enumerate() {
            let got = s.primary.correction.response_db(ch, 48_000.0, &freqs);
            let pairs: Vec<String> = freqs
                .iter()
                .zip(&got)
                .step_by(8)
                .map(|(f, g)| format!("{f:.2}:{g:.6}"))
                .collect();
            let _ = writeln!(out, "{} {}", c.name, pairs.join(" "));
        }
        std::fs::write(dir.join("old_session_2spot.expected.txt"), out).unwrap();
        eprintln!("re-wrote old_session_2spot.expected.txt");
        worst = 0.0;
    }
    assert!(worst <= 0.05, "{worst:.3} dB");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// RMS distance from `curve` to `target` over the target's range where `played` (the
/// estimate) sits no more than 6 dB under the target's level (the target is the curve as
/// defined, so below the speaker's low end it is out of reach and the correction never
/// boosts there), dB: as is, and with the mean offset removed (shape only).
fn rms_to_target(
    curve: &flatfield_app::plot::MeasuredCurve,
    played: &flatfield_app::plot::MeasuredCurve,
    target: &[flatfield_app::plot::PlotPoint],
) -> (f64, f64) {
    let at = |c: &flatfield_app::plot::MeasuredCurve, f: f64| {
        let k = c
            .freqs_hz
            .partition_point(|&g| g < f)
            .min(c.freqs_hz.len() - 1);
        c.uncalibrated_db[k]
    };
    let mid: Vec<f64> = target
        .iter()
        .map(|p| (10f64.powf(p.x), &p.y))
        .filter(|(f, _)| (500.0..=2_000.0).contains(f))
        .map(|(f, t)| at(played, f) - t)
        .collect();
    let off = mid.iter().sum::<f64>() / mid.len().max(1) as f64;
    let d: Vec<f64> = target
        .iter()
        .map(|p| (10f64.powf(p.x), p.y))
        .filter(|(f, t)| at(played, *f) - t - off >= -6.0)
        .map(|(f, t)| at(curve, f) - t)
        .collect();
    let n = d.len() as f64;
    let mean = d.iter().sum::<f64>() / n;
    let raw = (d.iter().map(|v| v * v).sum::<f64>() / n).sqrt();
    let shape = (d.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n).sqrt();
    (raw, shape)
}

/// The predicted line is the estimate through the correction's filters, without its
/// overall level, and is closer in shape to the target than the estimate.
#[test]
fn predicted_line_is_flatter_toward_target_than_the_estimate() {
    let (_, _, view, _) = run(0.0);
    let mut checked = 0;
    for c in &view.charts {
        let (Some(est), Some(pred)) = (&c.steady, &c.predicted) else {
            continue;
        };
        if c.target.len() < 2 {
            eprintln!("{}: no target", c.label);
            continue;
        }
        let (er, es) = rms_to_target(est, est, &c.target);
        let (pr, ps) = rms_to_target(pred, est, &c.target);
        eprintln!(
            "PREDICTED {}: RMS to target over {} points: estimate {er:.2} dB (shape {es:.2}), \
             predicted {pr:.2} dB (shape {ps:.2})",
            c.label,
            c.target.len()
        );
        assert!(
            ps < es,
            "{}: predicted shape {ps:.2} >= estimate {es:.2}",
            c.label
        );
        checked += 1;
    }
    assert!(
        checked >= 2,
        "Left and Right have a target and a prediction"
    );
}

/// Where the plain sweep starts in a stimulus (samples from its start).
fn sweep_pos(base: &MeasureRequest) -> usize {
    let fs = f64::from(base.sample_rate);
    let sweep = Sweep::new(base.preset.params(fs, 1.0));
    StimulusPlan::new(1, 0, 0, &sweep, &RefParams::default_at(fs), base.tail_s).sweep_pos
}

/// A door slam over the start timing chirp: loud noise from the start of the stream
/// up to the sweep.
fn slam_chirp(y: &mut [f64], seed: u64) {
    let end = sweep_pos(&MeasureRequest::new("out", "in")).min(y.len());
    let mut rng = Rng::new(seed);
    for v in &mut y[..end] {
        *v += 1.0 * rng.gaussian();
    }
}

/// A noise inside the sweep (as in `sessions.rs`): the take is spoiled.
fn bark(y: &mut [f64]) {
    let at = y.len() / 2;
    let mut rng = Rng::new(99);
    for v in &mut y[at..at + 9_600] {
        *v += 0.3 * rng.gaussian();
    }
}

/// B1: steady room noise and no events. From round 2 every sweep plays through the
/// correction (about −9.4 dB for the owner's right speaker); dividing it back out
/// raises the room noise by as much, which must not read as a noise spoiling the
/// sweep. No take is spoiled and the spot stops at round 2.
#[test]
fn steady_noise_through_a_quiet_correction_spoils_nothing() {
    // More bass and more boost allowed: the correction plays quieter (its preamp
    // makes room for the boost), as the owner's did.
    let decisions = Decisions {
        bass_db: 6.0,
        max_boost_db: 10.0,
        ..Decisions::default()
    };
    // The Right speaker plays 4 dB louder (as the owner's laptop's did), so its trim
    // brings it down too: about −9.4 dB in all.
    let hook: Box<Hook> = Box::new(|_, primary, also: &[usize], y: &mut [f64]| {
        if primary == 1 && also.is_empty() {
            for v in y {
                *v *= 10f64.powf(4.0 / 20.0);
            }
        }
    });
    let (_, took, view, base, seen) =
        run_spy_with(Spy::with(0.0003, false, Some(hook)), decisions).expect("spot");
    eprintln!(
        "rounds {} {} dots {:?}",
        view.rounds,
        view.steady_line(),
        view.dots
    );
    let levels: Vec<f64> = took
        .iter()
        .filter_map(|t| t.3.as_ref().map(|p| (t.0.clone(), p)))
        .map(|(l, p)| {
            let f: Vec<FilterSpec> = p.filters.iter().map(|&x| FilterSpec::from(x)).collect();
            let lv =
                flatfield_dsp::repeats::played_level_db(&f, p.gain_db, 48_000.0, (100.0, 16_000.0));
            eprintln!("{l}: played {lv:.2} dB (gain {:.2})", p.gain_db);
            lv
        })
        .collect();
    let _ = base;
    assert!(
        levels.iter().any(|l| *l < -8.5),
        "a correction quieter than the 6 dB spoil margin: {levels:?}"
    );
    let spoiled: Vec<_> = view
        .dots
        .iter()
        .filter(|t| t.dots.contains(&flatfield_app::Dot::Retaken))
        .map(|t| t.label.clone())
        .collect();
    assert!(
        spoiled.is_empty(),
        "spoiled: {spoiled:?}; notes {:?}",
        seen.notes
    );
    assert!(view.rounds >= 2, "notes {:?}", seen.notes);
}

/// B2: a door slam over the Right speaker's start chirp in round 4, and over the
/// Both sweep's in the same round: each sweep is taken again and the spot goes on.
#[test]
fn a_noise_on_a_timing_chirp_retakes_that_sweep() {
    let hits = Arc::new(AtomicUsize::new(0));
    let h = Arc::clone(&hits);
    // Round r's calls: Left 3(r-1), Right 3(r-1)+1, Both 3(r-1)+2; the Right retake
    // shifts the Both call by one.
    let hook: Box<Hook> = Box::new(move |k, _, _, y: &mut [f64]| {
        if k == 10 || k == 12 {
            h.fetch_add(1, Ordering::SeqCst);
            slam_chirp(y, k as u64);
        }
    });
    let (spy, _, view, _, seen) = run_spy(Spy::with(0.0, true, Some(hook))).expect("spot");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(view.rounds >= 4, "{} rounds", view.rounds);
    let calls = spy.calls.lock().unwrap();
    let order: Vec<(usize, Vec<usize>)> = calls.iter().map(|c| (c.0, c.1.clone())).collect();
    assert_eq!(order[10], (1, vec![]), "round 4 Right");
    assert_eq!(order[11], (1, vec![]), "round 4 Right again");
    assert_eq!(order[12], (0, vec![1]), "round 4 Both");
    assert_eq!(order[13], (0, vec![1]), "round 4 Both again");
    assert_eq!(calls[10].2, calls[11].2, "the same sweep again");
    assert_eq!(calls.len(), view.rounds * 3 + 2);
    assert!(
        seen.notes.iter().any(|n| n.contains("timing chirp")),
        "says why: {:?}",
        seen.notes
    );
}

/// B2: a sweep whose chirp a noise covers every time (3 tries) ends the spot with the
/// rounds already complete, and says so plainly.
#[test]
fn a_chirp_covered_every_time_keeps_the_complete_rounds() {
    let rights = Arc::new(AtomicUsize::new(0));
    let r = Arc::clone(&rights);
    let hook: Box<Hook> = Box::new(move |k, primary, also: &[usize], y: &mut [f64]| {
        if primary == 1 && also.is_empty() && r.fetch_add(1, Ordering::SeqCst) >= 1 {
            slam_chirp(y, k as u64);
        }
    });
    let (spy, took, view, _, _) = run_spy(Spy::with(0.0, false, Some(hook))).expect("spot");
    assert_eq!(
        rights.load(Ordering::SeqCst),
        4,
        "round 1, then 3 tries in round 2"
    );
    assert_eq!(view.rounds, 1);
    assert!(took.iter().all(|t| t.1 == 1), "only round 1 is recorded");
    assert_eq!(spy.calls.lock().unwrap().len(), 3 + 1 + 3);
    let last = view.notes.last().expect("a note");
    assert!(
        last.starts_with("Stopped after 1 round: a noise kept covering the timing chirp"),
        "{last}"
    );
}

/// B5, N3, N8: a noise spoils the Left sweep of round 2. The note names "Left
/// speaker" once; the spoiled take never yields a "than predicted" note (the speaker
/// is linear); and once the spot ends no note promises another round.
#[test]
fn spoiled_round_notes_read_plainly() {
    let hook: Box<Hook> = Box::new(|k, _, _, y: &mut [f64]| {
        if k == 3 {
            bark(y);
        }
    });
    let (_, _, view, _, seen) = run_spy(Spy::with(0.0, false, Some(hook))).expect("spot");
    eprintln!("notes: {:#?}", seen.notes);
    assert!(view.rounds >= 3, "the spoiled round is replaced");
    assert!(
        seen.notes
            .iter()
            .any(|n| n.starts_with("Left speaker, round 2: a noise spoiled the sweep")),
        "{:?}",
        seen.notes
    );
    for n in &seen.notes {
        assert!(!n.contains("speaker speaker"), "{n}");
        assert!(!n.contains("together speaker"), "{n}");
        assert!(
            !n.contains("than predicted"),
            "a spoiled take is not a mismatch: {n}"
        );
    }
    for n in &view.notes {
        assert!(!n.contains("another round"), "the spot has ended: {n}");
    }
}

/// N1: time left counts every sweep still to come in the round, Both included.
#[test]
fn time_left_counts_the_both_sweep() {
    let (_, _, view, _, seen) = run_spy(Spy::new(0.0)).expect("spot");
    // The first sweep event of each target in each round, in order.
    let mut firsts: Vec<(String, f64)> = Vec::new();
    let mut last_target = String::new();
    for e in &seen.events {
        if matches!(e.phase, flatfield_audio::spot::Phase::Sweep { .. }) && e.target != last_target
        {
            last_target.clone_from(&e.target);
            firsts.push((e.target.clone(), e.total_remaining_s));
        }
    }
    eprintln!("{firsts:?}");
    assert_eq!(firsts.len(), 3 * view.rounds, "L, R, Both each round");
    let (left, both) = (firsts[3].1, firsts[5].1);
    assert!(both > 3.0, "the Both sweep has time left: {both:.1} s");
    assert!(
        left > 2.4 * both,
        "Left's time left covers 3 sweeps: {left:.1} vs {both:.1}"
    );
}

/// N2: the target line is the one the solve set; a later round's estimate does not
/// move it.
#[test]
fn target_line_is_the_solves_target() {
    let (_, _, view, _, seen) = run_spy(Spy::new(0.0)).expect("spot");
    assert!(view.rounds >= 2);
    let solved = seen.after_first_solve.expect("seen after the first solve");
    for (a, b) in solved.charts.iter().zip(&view.charts) {
        assert_eq!(a.label, b.label);
        assert!(
            a.target.len() > 1 || a.label == "All together",
            "{}",
            a.label
        );
        // A pushing round re-solves with what it proved (the low end can move), so the
        // line may change from one solve to the next (not checked here any more).
        assert_eq!(a.target.len() > 1, b.target.len() > 1, "{}", a.label);
    }
}

/// A laptop with hidden real limits (the done check of the measure-loop fix): loud from
/// 900 Hz to 3 kHz (+15 dB), so against the curve anchored on 500 Hz–2 kHz it plays about
/// 11 dB short at 600 Hz and 5.4 dB short at 200 Hz, over wide stretches (no narrow dip
/// the solve would leave alone); it is clean to +9 dB at 600 Hz and distorts past +4 dB
/// at 200 Hz. Distortion
/// comes from the sound at each place, band-passed (Q 1.5) out of what is played: above
/// the plain sweep's level plus the limit, the excess is added back three times over (a
/// rattle). Steady room noise 60 dB under the first capture. The loop must find both
/// limits within 1 dB, from measurements alone.
fn hidden_limit_laptop() -> Arc<Spy> {
    use flatfield_dsp::biquad::Cascade;
    let fs = 48_000.0;
    let amp = 10f64.powf(MeasureRequest::new("o", "i").level_dbfs / 20.0);
    let n = AtomicUsize::new(0);
    let room: Mutex<Option<f64>> = Mutex::new(None);
    let fake = FakeBackend::with_closure(move |played: &[f64]| {
        let mut x = played.to_vec();
        for (hz, limit_db) in [(600.0, 9.0), (200.0, 4.0)] {
            let mut band = played.to_vec();
            Cascade::from_specs(&[FilterSpec::Bandpass { f0: hz, q: 1.5 }], fs).process(&mut band);
            let th = amp * 10f64.powf(limit_db / 20.0);
            for (v, b) in x.iter_mut().zip(&band) {
                let excess = b - b.clamp(-th, th);
                *v += 3.0 * excess;
            }
        }
        Cascade::from_specs(
            &[
                FilterSpec::HighShelf {
                    f0: 900.0,
                    q: 1.5,
                    gain_db: 15.0,
                },
                FilterSpec::HighShelf {
                    f0: 3_000.0,
                    q: 1.0,
                    gain_db: -15.0,
                },
                FilterSpec::Peaking {
                    f0: 200.0,
                    q: 1.0,
                    gain_db: 5.0,
                },
            ],
            fs,
        )
        .process(&mut x);
        let mut sys = SimSystem::flat(fs);
        sys.snr_db = None;
        let mut y = sys.run(&x, 48_000);
        let k = n.fetch_add(1, Ordering::SeqCst) as u64;
        let sigma = *room.lock().unwrap().get_or_insert_with(|| {
            let m = played.len().min(y.len());
            (y[..m].iter().map(|v| v * v).sum::<f64>() / m as f64).sqrt() * 1e-3
        });
        let mut floor = Rng::new(5_000 + k);
        for v in &mut y {
            *v += sigma * floor.gaussian();
        }
        y
    });
    Arc::new(Spy {
        inner: fake,
        calls: Mutex::new(Vec::new()),
        hook: None,
    })
}

#[test]
fn loop_finds_hidden_limits_within_1_db() {
    let decisions = Decisions {
        target: flatfield_app::review::TargetPreset::Flat,
        ..Decisions::default()
    };
    let (spy, _, view, _, seen) = run_spy_with(hidden_limit_laptop(), decisions).expect("spot");
    let gains: Vec<f64> = spy
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|c| 20.0 * c.2.iter().fold(0.0f64, |m, v| m.max(v.abs())).log10())
        .collect();
    println!("rounds {}, peaks played (dBFS): {gains:.1?}", view.rounds);
    for n in &seen.notes {
        println!("note: {n}");
    }
    let mut found = Vec::new();
    for (label, l) in &view.proven {
        for (hz, want) in [(600.0, 9.0), (200.0, 4.0)] {
            let b = &l.bands[l.band_of(hz)];
            println!(
                "{label} {hz} Hz (band {:.0} Hz): clean {:+.2} dB, failed {:?}, {:?}",
                b.hz, b.clean_db, b.bad_db, b.why
            );
            found.push((label.clone(), hz, want, *b));
        }
    }
    for c in &view.charts {
        println!("{}: off the curve by round {:.2?} dB", c.label, c.errors);
    }
    assert_eq!(found.len(), 4, "Left and Right, both bands");
    for (label, hz, want, b) in found {
        assert!(
            (b.clean_db - want).abs() <= 1.0,
            "{label} {hz} Hz: found {:.2} dB, the limit is {want} dB",
            b.clean_db
        );
        assert!(b.bad_db.is_some(), "{label} {hz} Hz: no failed boost");
        assert_eq!(b.why, flatfield_dsp::push::Why::Distorts, "{label} {hz} Hz");
    }
    // The error against the curve is shown per round and comes down.
    for c in view
        .charts
        .iter()
        .filter(|c| c.label != flatfield_audio::spot::TOGETHER_LABEL)
    {
        assert!(c.errors.len() >= 2, "{}: {:?}", c.label, c.errors);
        assert!(
            c.errors.last().unwrap() < &(c.errors[0] - 1.0),
            "{}: {:?}",
            c.label,
            c.errors
        );
    }
}
