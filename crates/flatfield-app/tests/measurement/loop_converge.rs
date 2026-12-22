//! The Measure loop closes on the house curve (owner 2026-12-07: "RMSE ZERO"; "it's the
//! alternation between PREDICTED and CORRECTED+MEASURED that over some set of sweeps
//! (ideally the minimal number of sweeps) gets us to PERFECTION"), on a fake speaker that
//! does not play a correction the way a linear model predicts.
//!
//! The fake ([`speaker`]) is flat but for a 7 dB dip at 5 kHz, a 4 dB peak at 1.2 kHz and
//! a 4 dB shelf down above 10 kHz, with steady room noise 60 dB under the first capture,
//! and:
//! 1. a +2 dB error around 3 kHz the first pass misses (it is there in every sweep after
//!    the first round's);
//! 2. compression: a band lifted more than 4 dB over the rest of the sweep delivers 75 %
//!    of the lift (3 dB for lifts of 3 to 4 dB, so the response has no jump);
//! 3. an engine mismatch: any sweep played through filters comes out with a 0.5 dB shelf
//!    up above 8 kHz that the app's filter model does not have;
//! 4. sweep-to-sweep noise: every capture's response is off by a random 0.2 dB (rms) per
//!    1/3-octave band.
//!
//! The lift of (2) is read from the played sweep itself: its level along the sweep
//! against the plain sweep's, over the median of 200 Hz to 10 kHz.

use flatfield_app::Decisions;
use flatfield_app::measure_loop::{LoopRequest, LoopView, RecordTake, RecordVerdicts, run_spot};
use flatfield_app::plot::{MeasuredCurve, PlotPoint};
use flatfield_app::safe_level::{Ceiling, HeldBy, LevelReading};
use flatfield_audio::spot::{SpotChannel, TOGETHER_LABEL};
use flatfield_audio::{Backend, FakeBackend, MeasureRequest, MeasureResult};
use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::push;
use flatfield_dsp::repeats::TakeReport;
use flatfield_dsp::sim::{Rng, SimSystem};
use flatfield_dsp::sweep::Sweep;
use flatfield_dsp::timing::{RefParams, StimulusPlan};
use flatfield_session::PlayedCorrection;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};

const FS: f64 = 48_000.0;
/// Sweep-to-sweep noise per 1/3-octave band, dB rms.
const NOISE_DB: f64 = 0.2;
/// The measured distance from the curve that counts as the noise floor, dB rms: the
/// fake's own 0.2 dB noise, and what the fit leaves.
const FLOOR_DB: f64 = 0.3;
/// Rounds the loop may take to get there (round 1 is the plain sweep; round 2 plays the
/// first correction, round 3 the one corrected for what round 2 measured).
const ROUNDS: usize = 3;

/// What the speaker delivers of a lift of `lift` dB.
fn delivered(lift: f64) -> f64 {
    if lift > 4.0 {
        0.75 * lift
    } else {
        lift.min(3.0)
    }
}

/// `values` at band `centres` read at `f` (straight lines on a log axis).
fn at(centres: &[f64], values: &[f64], f: f64) -> f64 {
    let k = centres.partition_point(|&c| c < f);
    if k == 0 {
        values[0]
    } else if k >= centres.len() {
        values[centres.len() - 1]
    } else {
        let t = (f / centres[k - 1]).log2() / (centres[k] / centres[k - 1]).log2();
        values[k - 1] + t * (values[k] - values[k - 1])
    }
}

/// The fake speaker. `stuck_hz`: a band (1 octave wide) that plays no lift past 2 dB at
/// all (a driver at its excursion limit), which no model with a steady share of the gain
/// predicts.
fn speaker(stuck_hz: Option<f64>) -> FakeBackend {
    speaker_seeded(stuck_hz, 40_000)
}

fn speaker_seeded(stuck_hz: Option<f64>, seed_base: u64) -> FakeBackend {
    let base = MeasureRequest::new("o", "i");
    let p = base.preset.params(FS, 1.0);
    let unit = Sweep::new(p);
    let plan = StimulusPlan::new(1, 0, 0, &unit, &RefParams::default_at(FS), base.tail_s);
    let centres = push::centres();
    let calls = AtomicUsize::new(0);
    let room: Mutex<Option<f64>> = Mutex::new(None);
    FakeBackend::with_closure(move |played: &[f64]| {
        let k = calls.fetch_add(1, Ordering::SeqCst);
        let mut x = played.to_vec();
        if played.len() == plan.len {
            // The played sweep's level along the sweep against the plain sweep's.
            let rms = |v: &[f64]| (v.iter().map(|s| s * s).sum::<f64>() / v.len() as f64).sqrt();
            let (a, end) = (plan.sweep_pos, p.len - p.fade_out);
            let mut pts: Vec<(usize, f64, f64)> = Vec::new();
            let mut i = p.fade_in;
            while i < end {
                let f = p.freq_at(i as f64);
                let w = ((3.0 / f * FS) as usize).max(96);
                let j = (i + w).min(end);
                let plain = rms(&unit.signal[i..j]);
                if plain > 0.05 {
                    let g = 20.0 * (rms(&played[a + i..a + j]) / plain).max(1e-9).log10();
                    pts.push(((i + j) / 2, p.freq_at(((i + j) / 2) as f64), g));
                }
                i += w.div_ceil(2);
            }
            let mut mid: Vec<f64> = pts
                .iter()
                .filter(|q| (200.0..=10_000.0).contains(&q.1))
                .map(|q| q.2)
                .collect();
            mid.sort_by(f64::total_cmp);
            let rest = mid[mid.len() / 2];
            let filtered = mid[mid.len() - 1] - mid[0] > 0.2;
            let mut rng = Rng::new(seed_base + k as u64);
            let noise: Vec<f64> = centres.iter().map(|_| NOISE_DB * rng.gaussian()).collect();
            // What the speaker does differently from the app's model, dB, at each point.
            let delta: Vec<(usize, f64)> = pts
                .iter()
                .map(|&(at_i, f, g)| {
                    let lift = g - rest;
                    let mut d = at(&centres, &noise, f);
                    d += delivered(lift.max(0.0)) - lift.max(0.0);
                    if filtered {
                        d += 0.5 / (1.0 + (-(f / 8_000.0).log2() * 6.0).exp());
                    }
                    if let Some(hz) = stuck_hz
                        && (f / hz).log2().abs() < 0.5
                    {
                        // (This once also took `lift - 2` out, so the band got
                        // quieter the harder it was driven: no stuck driver does.)
                        d += delivered(lift.max(0.0)).min(2.0) - delivered(lift.max(0.0));
                    }
                    (at_i, d)
                })
                .collect();
            let mut seg = 0;
            for i in delta[0].0..delta[delta.len() - 1].0 {
                while delta[seg + 1].0 <= i {
                    seg += 1;
                }
                let (i0, d0) = delta[seg];
                let (i1, d1) = delta[seg + 1];
                let d = d0 + (d1 - d0) * (i - i0) as f64 / (i1 - i0) as f64;
                x[a + i] *= 10f64.powf(d / 20.0);
            }
        }
        let mut specs = vec![
            FilterSpec::Peaking {
                f0: 5_000.0,
                q: 1.0,
                gain_db: -7.0,
            },
            FilterSpec::Peaking {
                f0: 1_200.0,
                q: 1.2,
                gain_db: 4.0,
            },
            FilterSpec::HighShelf {
                f0: 10_000.0,
                q: 0.7,
                gain_db: -4.0,
            },
        ];
        // The first round (Left, Right, Both) misses this.
        if k >= 3 {
            specs.push(FilterSpec::Peaking {
                f0: 3_000.0,
                q: 1.0,
                gain_db: 2.0,
            });
        }
        Cascade::from_specs(&specs, FS).process(&mut x);
        let mut sys = SimSystem::flat(FS);
        sys.snr_db = None;
        let mut y = sys.run(&x, 48_000);
        let sigma = *room.lock().unwrap().get_or_insert_with(|| {
            let m = played.len().min(y.len());
            (y[..m].iter().map(|v| v * v).sum::<f64>() / m as f64).sqrt() * 1e-3
        });
        let mut floor = Rng::new(9_000 + k as u64);
        // 0.1 (−20 dB): about the 60 dB its Level reading says, so the sweeps agree
        // with the volume checked (unscaled they read 22 dB over it).
        for v in &mut y {
            *v = (*v + sigma * floor.gaussian()) * 0.1;
        }
        y
    })
}

/// What a run left: the final view, the view as each round ended, and every correction
/// played (label, round, its overall gain dB).
struct Ran {
    view: LoopView,
    ended: Vec<LoopView>,
    played: Vec<(String, usize, f64)>,
}

fn run(fake: FakeBackend) -> Ran {
    let n = push::centres().len();
    let ceiling = ["Left", "Right"]
        .map(|label| Ceiling {
            label: label.into(),
            db: vec![push::CEILING_DB; n],
            held_by: vec![HeldBy::Hard; n],
            probe: push::Limits::new(),
        })
        .to_vec();
    let played: Arc<Mutex<Vec<(String, usize, f64)>>> = Arc::new(Mutex::new(Vec::new()));
    let pl = Arc::clone(&played);
    let on_take: Arc<RecordTake> = Arc::new(
        move |label: &str,
              _: &[usize],
              round: usize,
              _: &MeasureResult,
              p: Option<PlayedCorrection>| {
            if let Some(p) = p {
                pl.lock()
                    .unwrap()
                    .push((label.to_string(), round, p.gain_db));
            }
        },
    );
    let on_verdicts: Arc<RecordVerdicts> = Arc::new(|_: &str, _: &[TakeReport]| {});
    let req = LoopRequest {
        base: MeasureRequest::new("out", "in"),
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
        decisions: Decisions {
            target: flatfield_app::review::TargetPreset::Flat,
            ..Decisions::default()
        },
        cal: None,
        record: Some((on_take, on_verdicts)),
        reading: Some(LevelReading {
            bands: flatfield_audio::level::band_centers(50.0, 20_000.0)
                .into_iter()
                .map(|f| (f, 60.0))
                .collect(),
            calibrated: true,
        }),
        ceiling: Some(ceiling),
        room_free: false,
        close_mic: Vec::new(),
    };
    let view = Arc::new(Mutex::new(LoopView::default()));
    let (tx, rx) = mpsc::channel();
    let backend: Arc<dyn Backend> = Arc::new(fake);
    let v = Arc::clone(&view);
    let job =
        std::thread::spawn(move || run_spot(&*backend, &req, &v, &tx, &egui::Context::default()));
    let mut ended: Vec<LoopView> = Vec::new();
    loop {
        let done = job.is_finished();
        for _ in rx.try_iter() {}
        {
            let v = view.lock().unwrap();
            if v.rounds > ended.len() {
                assert_eq!(v.rounds, ended.len() + 1, "a round ended unseen");
                ended.push(v.clone());
            }
        }
        if done {
            break;
        }
        std::thread::sleep(std::time::Duration::from_micros(300));
    }
    job.join().unwrap().expect("spot");
    let view = view.lock().unwrap().clone();
    let played = played.lock().unwrap().clone();
    Ran {
        view,
        ended,
        played,
    }
}

/// Root-mean-square distance of `curve` from the drawn `target` over 200 Hz to 16 kHz
/// (every grid point alike), with the level they differ by over 500 Hz to 2 kHz taken
/// out, dB. The test's own reading of a capture, nothing of the loop's.
fn rms_off(curve: &MeasuredCurve, target: &[PlotPoint]) -> f64 {
    let d: Vec<(f64, f64)> = target
        .iter()
        .map(|p| (10f64.powf(p.x), p.y))
        .filter(|(f, _)| (200.0..=16_000.0).contains(f))
        .map(|(f, t)| {
            let k = curve
                .freqs_hz
                .partition_point(|&g| g < f * 0.999)
                .min(curve.freqs_hz.len() - 1);
            (f, curve.uncalibrated_db[k] - t)
        })
        .collect();
    let mid: Vec<f64> = d
        .iter()
        .filter(|(f, _)| (500.0..=2_000.0).contains(f))
        .map(|(_, v)| *v)
        .collect();
    let off = mid.iter().sum::<f64>() / mid.len() as f64;
    (d.iter().map(|(_, v)| (v - off).powi(2)).sum::<f64>() / d.len() as f64).sqrt()
}

/// Per round from 2 and speaker: the capture through the correction against the target,
/// by the test's own reading. Prints the table (with the loop's own number beside it
/// where the build has one).
fn table(ran: &Ran) -> Vec<(usize, String, f64)> {
    let mut rows = Vec::new();
    println!("round  speaker  measured off the curve (dB rms, 200 Hz-16 kHz)");
    for (r, v) in ran.ended.iter().enumerate() {
        for c in v.charts.iter().filter(|c| c.label != TOGETHER_LABEL) {
            let Some(through) = &c.through else { continue };
            let x = rms_off(through, &c.target);
            println!("{:>5}  {:<7}  {x:.3}", r + 1, c.label);
            rows.push((r + 1, c.label.clone(), x));
        }
    }
    rows
}

/// Per round and band from 2.5 kHz up (where the fake compresses and its filters are
/// off), the Left speaker's model: gain asked (over the rest of the sweep), level
/// delivered over the plain sweep, the share delivered as the model has it, the gap
/// between measured and predicted, and what the band is doing.
fn trace(ran: &Ran) {
    let centres = push::centres();
    for (r, v) in ran.ended.iter().enumerate() {
        for spk in ["Left", "Right"] {
            let Some((_, m)) = v.models.iter().find(|(l, _)| l == spk) else {
                continue;
            };
            println!(
                "round {}: {spk}, band: asked / delivered / share / gap / err / hold / state",
                r + 1
            );
            for (b, hz) in centres.iter().enumerate().filter(|(_, hz)| **hz >= 2_400.0) {
                println!(
                    "  {hz:>7.0} Hz: {:+6.2} / {:+6.2} / {:.2} / {:+5.2} / {:+5.2} / {:+5.2} / {:?}{}",
                    m.c[b],
                    m.m[b] - m.raw[b],
                    m.e[b],
                    m.gap[b],
                    m.err[b],
                    m.hold[b],
                    m.state[b],
                    if m.fallback[b] {
                        " (measured-only)"
                    } else {
                        ""
                    }
                );
            }
        }
    }
}

#[test]
fn loop_reaches_the_noise_floor_on_a_speaker_that_compresses() {
    let ran = run(speaker(None));
    trace(&ran);
    let rows = table(&ran);
    let view = &ran.view;
    println!("rounds: {}", view.rounds);
    for c in view.charts.iter().filter(|c| c.label != TOGETHER_LABEL) {
        println!(
            "{}: the loop's own measured numbers by round (from 2): {:.3?}; Review's predicted: {:.3?}",
            c.label, c.measured, c.errors
        );
    }
    println!(
        "bands that left the model (measured-only): {:?}; repeatability {:?} dB",
        view.fallback, view.repeat_db
    );
    println!(
        "bands blocked (off the curve for good) and why: {:?}",
        view.blocked
    );
    for n in &view.notes {
        println!("note: {n}");
    }
    // The rule for every measure-loop fake: steady room noise (in `speaker`), and a
    // correction played at under -6 dB in all.
    let quietest = ran.played.iter().map(|p| p.2).fold(f64::INFINITY, f64::min);
    println!("quietest correction played: {quietest:.2} dB");
    assert!(quietest < -6.0, "{:?}", ran.played);
    // The floor is reached within ROUNDS rounds by both speakers, and stays reached.
    for label in ["Left", "Right"] {
        let first = rows
            .iter()
            .find(|r| r.1 == label && r.2 <= FLOOR_DB)
            .map(|r| r.0);
        println!("{label}: at the floor ({FLOOR_DB} dB) from round {first:?}");
        assert!(
            first.is_some_and(|r| r <= ROUNDS),
            "{label}: not within {FLOOR_DB} dB of the curve by round {ROUNDS}: {rows:?}"
        );
        let last = rows.iter().rev().find(|r| r.1 == label).unwrap();
        assert!(last.2 <= FLOOR_DB, "{label}: ended at {:.3} dB", last.2);
        // The loop's own number (Review's weighting) agrees it got there.
        let own = view.charts.iter().find(|c| c.label == label).unwrap();
        assert!(
            own.measured.last().is_some_and(|m| *m <= FLOOR_DB),
            "{label}: the loop measured {:?}",
            own.measured
        );
    }
    // No bounce: no round measures further from the curve than the one before, by
    // more than two sweeps of the same thing differ.
    let repeat = view.repeat_db.expect("a measured repeatability");
    for label in ["Left", "Right"] {
        let of: Vec<f64> = rows.iter().filter(|r| r.1 == label).map(|r| r.2).collect();
        for w in of.windows(2) {
            assert!(
                w[1] <= w[0] + repeat,
                "{label}: bounced from {:.3} to {:.3} dB (repeatability {repeat:.3}): {of:.3?}",
                w[0],
                w[1]
            );
        }
    }
    // It stops once there: what is left off by then is how sweeps differ.
    assert!(view.rounds <= ROUNDS, "{} rounds", view.rounds);
}

/// A band the model cannot predict (no lift past 2 dB comes out at 5 kHz, where the
/// speaker is 7 dB short) leaves the model and is stepped from its measurements; the
/// loop still ends, with the rest of the range at the curve.
#[test]
fn a_band_the_model_cannot_predict_falls_back_to_measured_only() {
    let ran = run(speaker(Some(5_000.0)));
    trace(&ran);
    let rows = table(&ran);
    let view = &ran.view;
    println!("rounds: {}; fallback: {:?}", view.rounds, view.fallback);
    for n in &view.notes {
        println!("note: {n}");
    }
    for label in ["Left", "Right"] {
        assert!(
            view.fallback
                .iter()
                .any(|(l, hz)| l == label && (hz / 5_000.0).log2().abs() <= 0.5),
            "{label}: no band near 5 kHz left the model: {:?}",
            view.fallback
        );
    }
    assert!(view.rounds <= push::MAX_ROUNDS, "{} rounds", view.rounds);
    // Away from the stuck band, nothing fell back.
    assert!(
        view.fallback
            .iter()
            .all(|(_, hz)| (hz / 5_000.0).log2().abs() <= 1.0),
        "{:?}",
        view.fallback
    );
    // Pushing a band that does not give more never takes the speaker further from
    // the curve: from the second round through a correction on, no round measures
    // worse than the one before by more than two sweeps differ.
    let repeat = view.repeat_db.expect("a measured repeatability");
    for label in ["Left", "Right"] {
        let of: Vec<f64> = rows.iter().filter(|r| r.1 == label).map(|r| r.2).collect();
        println!("{label}: by round from 2: {of:.3?} (repeatability {repeat:.3})");
        assert!(!of.is_empty());
        for w in of.windows(2).skip(1) {
            assert!(
                w[1] <= w[0] + repeat,
                "{label}: bounced from {:.3} to {:.3} dB: {of:.3?}",
                w[0],
                w[1]
            );
        }
    }
}

#[test]
#[ignore = "20-seed bounce measurement for stuck-band scenario"]
fn stuck_band_20_seeds() {
    let seeds: Vec<u64> = match std::env::var("FLATFIELD_SEEDS") {
        Ok(s) => s.split(',').filter_map(|x| x.trim().parse().ok()).collect(),
        Err(_) => (1..=20).map(|i| 40_000 + i * 1_000).collect(),
    };
    let verbose = std::env::var_os("FLATFIELD_FIT_TRACE").is_some();
    let results: Vec<(u64, bool, f64, String)> = std::thread::scope(|s| {
        let chunks: Vec<_> = seeds.chunks(4).collect();
        let handles: Vec<_> = chunks
            .into_iter()
            .map(|chunk| {
                s.spawn(move || {
                    chunk
                        .iter()
                        .map(|&seed| {
                            let ran = run(speaker_seeded(Some(5_000.0), seed));
                            if verbose {
                                println!("=== SEED {seed} ===");
                                trace(&ran);
                            }
                            let repeat = ran.view.repeat_db.expect("repeat");
                            let mut bounced = false;
                            let mut detail = String::new();
                            for label in ["Left", "Right"] {
                                let of: Vec<f64> = ran
                                    .ended
                                    .iter()
                                    .filter_map(|v| {
                                        let c = v.charts.iter().find(|c| c.label == label)?;
                                        Some(rms_off(c.through.as_ref()?, &c.target))
                                    })
                                    .collect();
                                for w in of.windows(2).skip(1) {
                                    if w[1] > w[0] + repeat {
                                        bounced = true;
                                        detail.push_str(&format!(
                                            " {label} {:.3}->{:.3} (rep {repeat:.3}) {of:.3?}",
                                            w[0], w[1]
                                        ));
                                    }
                                }
                            }
                            (seed, bounced, repeat, detail)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().unwrap())
            .collect()
    });
    let mut n_bounced = 0;
    for (seed, bounced, repeat, detail) in &results {
        if *bounced {
            n_bounced += 1;
            println!("seed {seed}: BOUNCED (rep {repeat:.3}){detail}");
        } else {
            println!("seed {seed}: ok (rep {repeat:.3})");
        }
    }
    println!(
        "SUMMARY: {n_bounced}/{} seeds bounced > repeatability",
        results.len()
    );
}
