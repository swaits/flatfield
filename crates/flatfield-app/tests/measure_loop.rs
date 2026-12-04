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

struct Spy {
    inner: FakeBackend,
    calls: Mutex<Vec<Call>>,
}

impl Spy {
    /// A linear laptop; `noise` adds room rumble of that rms to every capture: white
    /// noise through two one-pole low-passes at 200 Hz (HVAC, traffic), as real rooms
    /// have most of their noise low. Broadband noise loud enough to unsettle the sweep
    /// would bury the 2–16 kHz timing chirp, which real captures never do (the owner's
    /// session: chirp 55.7–67.0 dB over the floor; noise only: 14.9–19.8 dB).
    fn new(noise: f64) -> Arc<Self> {
        let n = AtomicUsize::new(0);
        Arc::new(Self {
            inner: FakeBackend::with_closure(move |played| {
                let sys = SimSystem::laptop(48_000.0);
                let mut y = sys.run(played, 48_000);
                if noise > 0.0 {
                    let mut rng = Rng::new(1 + n.fetch_add(1, Ordering::SeqCst) as u64);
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
        })
    }
}

impl Backend for Spy {
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        self.inner.devices()
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        self.calls.lock().unwrap().push((
            req.output_channel,
            req.also_output_channels.clone(),
            req.stimulus.clone(),
        ));
        self.inner.play_record(o, i, req)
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
    let spy = Spy::new(noise);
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
        decisions: Decisions::default(),
        cal: None,
        record: Some((on_take, on_verdicts)),
    };
    let view = Mutex::new(LoopView::default());
    let (tx, _rx) = mpsc::channel();
    let backend: Arc<dyn Backend> = spy.clone();
    let m = run_spot(&*backend, &req, &view, &tx, &egui::Context::default()).expect("spot");
    assert_eq!(m.curves.len(), 3, "Left, Right, Both");
    let took = took.lock().unwrap().clone();
    (spy, took, view.into_inner().unwrap(), base)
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
    assert_eq!(
        view.rounds, 2,
        "a noiseless linear spot is steady after 2 rounds"
    );
    let calls = spy.calls.lock().unwrap();
    let order: Vec<(usize, Vec<usize>)> = calls.iter().map(|c| (c.0, c.1.clone())).collect();
    let round = [(0, vec![]), (1, vec![]), (0, vec![1])];
    assert_eq!(order.len(), 6, "{order:?}");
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
    let (_, took, view, _) = run(0.0);
    assert_eq!(view.rounds, 2);
    // Two rounds: the last solve (after round 1) is the correction round 2 played.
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
        let t2 = took.iter().find(|t| t.0 == label && t.1 == 2).unwrap();
        assert!(
            !f.filters.is_empty() || f.gain_db != 0.0,
            "{label}: a real correction"
        );
        let raw = remove(&t2.2, &f.filters, f.gain_db);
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
fn noisy_spot_takes_more_rounds_never_more_than_six() {
    let (_, _, view, _) = run(0.01);
    eprintln!("noisy: {} rounds, {}", view.rounds, view.steady_line());
    assert!((3..=6).contains(&view.rounds), "{} rounds", view.rounds);
}

/// A session saved by the build before the loop (plain sweeps, 3 per speaker per spot,
/// two spots) opens and solves as that build solved it (its numbers were written by
/// that build, main at c1000fe, into `old_session_2spot.expected.txt`; re-written on
/// gate-solver, whose Linked-HF untying and agreed-dip rule change the solve on purpose,
/// docs/dsp-rationale.md). The captures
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
            let v: f64 = pair.split(':').nth(1).unwrap().parse().unwrap();
            worst = worst.max((v - g).abs());
        }
    }
    eprintln!("old session: worst {worst:.4} dB from the earlier build");
    assert!(worst <= 0.05, "{worst:.3} dB");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// RMS distance from `curve` to `target` over the target's range, dB: as is, and with
/// the mean offset removed (shape only).
fn rms_to_target(curve: &flatfield_app::plot::MeasuredCurve, target: &[[f64; 2]]) -> (f64, f64) {
    let d: Vec<f64> = target
        .iter()
        .map(|[x, t]| {
            let f = 10f64.powf(*x);
            let k = curve
                .freqs_hz
                .partition_point(|&g| g < f)
                .min(curve.freqs_hz.len() - 1);
            curve.uncalibrated_db[k] - t
        })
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
        let (er, es) = rms_to_target(est, &c.target);
        let (pr, ps) = rms_to_target(pred, &c.target);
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
