//! The Measure loop (SPEC §4 step 5) on fake audio: rounds of Left, Right and Both,
//! sweeps after round 1 played through the correction solved so far, the correction
//! divided back out of every capture, and the stop rule.

use flatfield_app::Decisions;
use flatfield_app::measure_loop::{
    LoopRequest, LoopView, RecordTake, RecordVerdicts, run_spot, sweep_filters, together_filter,
};
use flatfield_app::safe_level::{self, Ceiling, HeldBy, LevelReading};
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
    /// The device's own guard: per push band, the most any sweep may drive it over the
    /// plain sweep at the default level, dB. Every sweep played is checked against it.
    limit: Vec<f64>,
    /// Every capture's level at the mic, linear: each fake is turned down to about
    /// what the quiet Level reading heard, so the sweeps agree with the volume checked.
    at_mic: f64,
}

/// The Spy laptop's level at the mic (−20 dB): about the 60 dB its Level reading
/// says (unscaled it played ~79 dB at the ears, 17 dB over what Level heard).
const AT_MIC: f64 = 0.1;

/// The hard ceiling everywhere (no Level reading needed to reach it in these fakes).
fn hard_limit() -> Vec<f64> {
    vec![flatfield_dsp::push::CEILING_DB; flatfield_dsp::push::centres().len()]
}

/// A quiet, calibrated Level reading: 60 dB SPL in every band (the ears allow 25 dB more,
/// so the hard ceiling holds).
fn quiet_reading() -> LevelReading {
    LevelReading {
        bands: flatfield_audio::level::band_centers(50.0, 20_000.0)
            .into_iter()
            .map(|f| (f, 60.0))
            .collect(),
        calibrated: true,
    }
}

/// The worst excess of `stim`'s sweep over `limit` (per push band, dB over the plain
/// sweep at `base`'s level), read along the sweep: its frequency at each moment is
/// known, so each short stretch (1.5 cycles, at least 1 ms) is compared, RMS to RMS,
/// with the same stretch of the plain sweep. Returns (excess dB, Hz there).
fn excess_db(base: &MeasureRequest, stim: &[f64], limit: &[f64]) -> (f64, f64) {
    let fs = f64::from(base.sample_rate);
    let amp = 10f64.powf(base.level_dbfs.min(base.ceiling_dbfs) / 20.0);
    let plain = plain_sweep(base);
    let sweep = &plain.0;
    let p = sweep.params;
    let (a, _) = segment(base, stim);
    let bands = flatfield_dsp::push::Limits::new();
    let peak = |x: &[f64]| (x.iter().map(|v| v * v).sum::<f64>() / x.len() as f64).sqrt();
    let top = 0.5f64.sqrt() * amp;
    let mut worst = (f64::NEG_INFINITY, 0.0);
    let mut i = p.fade_in;
    let end = p.len - p.fade_out;
    while i < end {
        let f = p.freq_at(i as f64);
        let w = ((1.5 / f * fs) as usize).max(48);
        let j = (i + w).min(end);
        let plain = peak(&sweep.signal[i..j]);
        if plain > 0.1 * top {
            let played = peak(&stim[a + i..a + j]);
            let allowed = limit[bands.band_of(f)].max(limit[bands.band_of(p.freq_at(j as f64))]);
            let x = 20.0 * (played / plain).log10() - allowed;
            if x > worst.0 {
                worst = (x, f);
            }
        }
        i += w.div_ceil(2);
    }
    worst
}

/// How far over its ceiling a sweep may read, dB: the stretch read is 1.5 cycles wide
/// and the correction's filters delay the low end a little.
const READ_SLACK_DB: f64 = 0.3;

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
            limit: hard_limit(),
            at_mic: AT_MIC,
        })
    }
}

impl Backend for Spy {
    fn checks_mic_volume(&self, i: &str) -> bool {
        self.inner.checks_mic_volume(i)
    }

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
        let (worst, hz) = excess_db(&MeasureRequest::new("o", "i"), &req.stimulus, &self.limit);
        assert!(
            worst <= READ_SLACK_DB,
            "call {k}: the device was driven {worst:.2} dB past its safe ceiling at {hz:.0} Hz"
        );
        let (primary, also) = (req.output_channel, req.also_output_channels.clone());
        let mut cap = self.inner.play_record(o, i, req)?;
        if let Some(h) = &self.hook {
            let ps = cap.playback_start.min(cap.samples.len());
            h(k, primary, &also, &mut cap.samples[ps..]);
        }
        for v in &mut cap.samples {
            *v *= self.at_mic;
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

/// (label, round, IR, correction played, level played dBFS).
type Took = (String, usize, Ir, Option<PlayedCorrection>, f64);

/// A chart's label, target line and low end ("can't play this low" below it).
type Line = (String, Vec<flatfield_app::plot::PlotPoint>, Option<f64>);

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
    /// The view as each round ended (before the next solve), round 1 first.
    ended: Vec<LoopView>,
    /// Every different set of (chart label, target line, low end) shown.
    lines: Vec<Vec<Line>>,
    events: Vec<flatfield_audio::spot::SpotEvent>,
}

fn run_spy(spy: Arc<Spy>) -> std::result::Result<Ran, flatfield_audio::MeasureError> {
    run_spy_with(spy, Decisions::default())
}

fn run_spy_with(
    spy: Arc<Spy>,
    decisions: Decisions,
) -> std::result::Result<Ran, flatfield_audio::MeasureError> {
    let n = flatfield_dsp::push::centres().len();
    let hard = ["Left", "Right"]
        .map(|label| Ceiling {
            label: label.into(),
            db: hard_limit(),
            held_by: vec![HeldBy::Hard; n],
            probe: flatfield_dsp::push::Limits::new(),
        })
        .to_vec();
    run_full(spy, decisions, Some(quiet_reading()), Some(hard), false)
}

/// As [`run_spy_with`], with the Level step's `reading` and the speakers probed first.
fn run_probed(
    spy: Arc<Spy>,
    decisions: Decisions,
    reading: LevelReading,
) -> std::result::Result<Ran, flatfield_audio::MeasureError> {
    run_full(spy, decisions, Some(reading), None, false)
}

fn run_full(
    spy: Arc<Spy>,
    decisions: Decisions,
    reading: Option<LevelReading>,
    ceiling: Option<Vec<Ceiling>>,
    room_free: bool,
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
            t.lock().unwrap().push((
                label.to_string(),
                round,
                res.ir.clone(),
                p,
                res.effective_level_dbfs,
            ));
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
        reading,
        ceiling,
        room_free,
        close_mic: Vec::new(),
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
            let lines: Vec<Line> = v
                .charts
                .iter()
                .map(|c| {
                    (
                        c.label.clone(),
                        c.target.clone(),
                        c.limits.map(|l| l.low_hz),
                    )
                })
                .collect();
            if seen.lines.last() != Some(&lines) {
                seen.lines.push(lines);
            }
            if v.rounds > seen.ended.len() {
                assert_eq!(v.rounds, seen.ended.len() + 1, "a round ended unseen");
                seen.ended.push(v.clone());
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
    let plain = plain_sweep(base);
    let plan = &plain.1;
    assert_eq!(stim.len(), plan.len);
    (plan.sweep_pos, plan.end_ref_pos)
}

/// `base`'s plain sweep at its level and that sweep's one-sweep stimulus plan, built
/// once per request shape: the spy reads every played sweep against it, and building
/// a sweep (with its inverse filters) costs more than the rest of that reading.
fn plain_sweep(base: &MeasureRequest) -> Arc<(Sweep, StimulusPlan)> {
    type Plain = (
        flatfield_dsp::sweep::SweepParams,
        f64,
        Arc<(Sweep, StimulusPlan)>,
    );
    static BUILT: Mutex<Vec<Plain>> = Mutex::new(Vec::new());
    let fs = f64::from(base.sample_rate);
    let amp = 10f64.powf(base.level_dbfs.min(base.ceiling_dbfs) / 20.0);
    let params = base.preset.params(fs, amp);
    let mut built = BUILT.lock().unwrap();
    if let Some((_, _, p)) = built
        .iter()
        .find(|(q, t, _)| *q == params && *t == base.tail_s)
    {
        return p.clone();
    }
    let sweep = Sweep::new(params);
    let mut rp = RefParams::default_at(fs);
    rp.amplitude = amp;
    let plan = StimulusPlan::new(1, 0, 0, &sweep, &rp, base.tail_s);
    let p = Arc::new((sweep, plan));
    built.push((params, base.tail_s, p.clone()));
    p
}

#[test]
fn rounds_cycle_left_right_both_and_quiet_spot_stops_after_one_corrected_round() {
    let (spy, took, view, base) = run(0.0);
    // A noiseless linear laptop: the plain round gives everything, and the round
    // through the correction measures just what was predicted (the through reading
    // is the plain reading through the filters' exact response, at the solve's own
    // level), so it is the last. Bands even the ideal leaves off (under the 150 Hz
    // high-pass, the 400 Hz comb dip and the other dips the target lets be) are not
    // judged; the rest are on the curve, but for the low end at its boost limit.
    // Before the reading and level fixes: 5 rounds, 12 Unfollowable, 32 Stalled
    // (the corrected curve re-levelled by its own mid band read +0.4 dB everywhere,
    // and the corrected capture's window cut the filters' ringing, up to 0.5 dB).
    println!("blocked: {:?}", view.blocked);
    println!(
        "floor: {:?} dB, repeatability {:?} dB",
        view.floor_db, view.repeat_db
    );
    assert!(
        view.rounds <= 2,
        "a noiseless linear spot: the plain round and one through the correction, got {}",
        view.rounds
    );
    use flatfield_dsp::loop_model::State;
    for why in [State::Unfollowable, State::Stalled] {
        assert!(
            !view.blocked.iter().any(|(_, _, w)| *w == why),
            "no {why:?} band: {:?}",
            view.blocked
        );
    }
    assert!(
        view.blocked
            .iter()
            .all(|(_, hz, w)| *w == State::AtLimit && *hz < 150.0),
        "only the low end at its boost limit is blocked: {:?}",
        view.blocked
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
        let lift = took
            .iter()
            .find(|t| t.0 == label && t.1 == 2)
            .map(|t| t.4 - base.level_dbfs)
            .unwrap();
        let mut want: Vec<f64> = plain.iter().map(|v| v * 10f64.powf(lift / 20.0)).collect();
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
        // The IR is normalized to the level its sweep played at, so only the
        // correction itself is divided out.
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
fn noisy_spot_takes_more_rounds_never_more_than_the_limit() {
    let (_, _, view, _) = run(0.01);
    eprintln!("noisy: {} rounds, {}", view.rounds, view.steady_line());
    // Room rumble below 200 Hz leaves the bands it buries unread and the solve plays
    // little there, so nothing is offered more and no round is spent on them; more rounds
    // here made the error worse (1.28 dB after 2 rounds, 1.68 after 8), not better.
    assert!(
        (2..=flatfield_dsp::push::MAX_ROUNDS).contains(&view.rounds),
        "{} rounds",
        view.rounds
    );
}

/// A synthetic schema-1 session with plain 50 Hz sweeps from two measured spots.
/// It must open and keep the 50 Hz sweep start through analysis, solving and plotting.
/// The golden response is rebuilt only after a deliberate change to the fixture or solver.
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
        // Frames drawn back to back would take as much CPU as the solve waited for.
        std::thread::sleep(std::time::Duration::from_millis(40));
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
    eprintln!("old session: worst {worst:.4} dB from the expected response");
    // FLATFIELD_REWRITE_EXPECTED=1 re-writes the numbers after a deliberate solver change.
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
    assert!((s.decisions.swept_from_hz - 50.0).abs() < 1e-9);
    for sp in &s.speaker_plots {
        let first = 10f64.powf(sp.overall_measured[0].x);
        assert!(
            (50.0..51.0).contains(&first),
            "{}: drawn from {first} Hz",
            sp.name
        );
    }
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
        *v += 0.15 * rng.gaussian();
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

/// B2: a door slam over the Right speaker's start chirp in round 2, and over the
/// Both sweep's in the same round: each sweep is taken again and the spot goes on.
#[test]
fn a_noise_on_a_timing_chirp_retakes_that_sweep() {
    let hits = Arc::new(AtomicUsize::new(0));
    let h = Arc::clone(&hits);
    // Round r's calls: Left 3(r-1), Right 3(r-1)+1, Both 3(r-1)+2; the Right retake
    // shifts the Both call by one. Round 2, the first through a correction: a
    // noiseless spot whose level alone shakes may end after it.
    let hook: Box<Hook> = Box::new(move |k, _, _, y: &mut [f64]| {
        if k == 4 || k == 6 {
            h.fetch_add(1, Ordering::SeqCst);
            slam_chirp(y, k as u64);
        }
    });
    let (spy, _, view, _, seen) = run_spy(Spy::with(0.0, true, Some(hook))).expect("spot");
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert!(view.rounds >= 2, "{} rounds", view.rounds);
    let calls = spy.calls.lock().unwrap();
    let order: Vec<(usize, Vec<usize>)> = calls.iter().map(|c| (c.0, c.1.clone())).collect();
    assert_eq!(order[4], (1, vec![]), "round 2 Right");
    assert_eq!(order[5], (1, vec![]), "round 2 Right again");
    assert_eq!(order[6], (0, vec![1]), "round 2 Both");
    assert_eq!(order[7], (0, vec![1]), "round 2 Both again");
    assert_eq!(calls[4].2, calls[5].2, "the same sweep again");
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
    assert_eq!(
        took.iter().map(|t| (t.0.as_str(), t.1)).collect::<Vec<_>>(),
        [("Left", 1), ("Right", 1), ("All together", 1), ("Left", 2)],
        "the finished Left sweep survives even though Right never finished"
    );
    // Compare against stopping before even the Left sweep of round 2.
    let earlier: Box<Hook> = Box::new(|k, _, _, y| {
        if k >= 3 {
            slam_chirp(y, k as u64);
        }
    });
    let (_, _, before, _, _) = run_spy(Spy::with(0.0, false, Some(earlier))).unwrap();
    assert_eq!(view.proven, before.proven);
    for (after, prior) in view.charts.iter().zip(&before.charts) {
        assert_eq!(
            after.steady.as_ref().unwrap().uncalibrated_db,
            prior.steady.as_ref().unwrap().uncalibrated_db
        );
    }
    assert_eq!(spy.calls.lock().unwrap().len(), 3 + 1 + 3);
    let last = view.notes.last().expect("a note");
    assert!(
        last.starts_with("Stopped after 1 pass: a noise kept covering the timing chirp"),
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
            .any(|n| n.starts_with("Left speaker, pass 2: a noise spoiled the sweep")),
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
        assert!(!n.contains("another pass"), "the spot has ended: {n}");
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

/// N2 and the owner's rule that the curve is the curve: from the spot's first solve on,
/// every target line shown is the curve as defined at every frequency (one level offset,
/// the same for every point) and never moves, whatever later rounds measure or prove;
/// only the low end ("can't play this low") may move.
#[test]
fn target_line_is_the_solves_target() {
    let flat = Decisions {
        target: flatfield_app::review::TargetPreset::Flat,
        ..Decisions::default()
    };
    for (name, fake, decisions) in [
        ("hidden limits", hidden_limit_laptop(), flat),
        ("linear laptop", Spy::new(0.0), Decisions::default()),
    ] {
        let curve = decisions.to_target();
        let (_, _, view, _, seen) = run_spy_with(fake, decisions).expect("spot");
        assert!(view.rounds >= 2);
        let solved = seen.after_first_solve.expect("seen after the first solve");
        for chart in &solved.charts {
            let label = &chart.label;
            if label == "All together" {
                continue;
            }
            let line = &chart.target;
            assert!(line.len() > 100, "{label}: {} points", line.len());
            let (lo, hi) = (line[0].x, line[line.len() - 1].x);
            assert!(
                lo <= 21f64.log10() && hi >= 19_900f64.log10(),
                "{label}: the line covers {:.0}-{:.0} Hz",
                10f64.powf(lo),
                10f64.powf(hi)
            );
            let off: Vec<f64> = line
                .iter()
                .map(|p| p.y - curve.shape_db(10f64.powf(p.x)))
                .collect();
            let spread = off.iter().fold(f64::MIN, |m, v| m.max(*v))
                - off.iter().fold(f64::MAX, |m, v| m.min(*v));
            assert!(spread < 1e-9, "{label}: {spread} dB off the curve's shape");
            let (mut shown, mut lows) = (0, Vec::new());
            for set in &seen.lines {
                let Some((_, l, low)) = set.iter().find(|c| c.0 == *label) else {
                    continue;
                };
                if l.is_empty() {
                    assert_eq!(shown, 0, "{label}: the line vanished");
                    continue;
                }
                assert_eq!(l, line, "{label}: the target line moved");
                shown += 1;
                if lows.last() != Some(low) {
                    lows.push(*low);
                }
            }
            let last = view.charts.iter().find(|c| c.label == *label).unwrap();
            assert_eq!(&last.target, line, "{label}: the final line");
            assert!(shown >= 1, "{label}: no view held the line");
            println!(
                "{name}, {label}: {} points, shape {spread:.1e} dB off the curve, one line \
                 over {} rounds ({shown} distinct views); low end shown {lows:.1?}",
                line.len(),
                view.rounds
            );
        }
    }
}

/// A laptop that rattles: above the plain sweep's level plus `limit_db`, in the band
/// around `hz` (band-passed, Q 1.5; `None`: the whole signal), the excess is added back
/// three times over. Loud from 900 Hz to 3 kHz (+15 dB) and +5 dB at 200 Hz, so against
/// the curve anchored on 500 Hz–2 kHz it plays about 11 dB short at 600 Hz and 5.4 dB
/// short at 200 Hz, over wide stretches. Steady room noise 60 dB under the first capture.
/// `limit` is the device's own guard ([`Spy::limit`]).
fn rattling_laptop(rattles: Vec<(Option<f64>, f64)>, limit: Vec<f64>) -> Arc<Spy> {
    use flatfield_dsp::biquad::Cascade;
    let fs = 48_000.0;
    let amp = 10f64.powf(MeasureRequest::new("o", "i").level_dbfs / 20.0);
    let n = AtomicUsize::new(0);
    let room: Mutex<Option<f64>> = Mutex::new(None);
    let fake = FakeBackend::with_closure(move |played: &[f64]| {
        let mut x = played.to_vec();
        for &(hz, limit_db) in &rattles {
            let mut band = played.to_vec();
            if let Some(hz) = hz {
                Cascade::from_specs(&[FilterSpec::Bandpass { f0: hz, q: 1.5 }], fs)
                    .process(&mut band);
            }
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
        limit,
        // It plays 26 dB over its reading, 9 dB over the plain laptop.
        at_mic: AT_MIC / 2.0,
    })
}

/// Hidden real limits: clean up to 9 dB over the plain sweep's level at 600 Hz,
/// rattling past 4 dB over it at 200 Hz.
fn hidden_limit_laptop() -> Arc<Spy> {
    rattling_laptop(vec![(Some(600.0), 9.0), (Some(200.0), 4.0)], hard_limit())
}

/// A fragile speaker: the whole signal rattles from 2 dB over the plain sweep's level.
fn fragile_laptop() -> Arc<Spy> {
    rattling_laptop(vec![(None, 2.0)], hard_limit())
}

fn flat() -> Decisions {
    Decisions {
        target: flatfield_app::review::TargetPreset::Flat,
        ..Decisions::default()
    }
}

/// The loop's run on [`hidden_limit_laptop`] (Flat, probed first), with what it found
/// printed.
fn run_hidden_limits() -> (LoopView, Vec<(String, f64, f64, flatfield_dsp::push::Band)>) {
    let (spy, _, view, _, seen) =
        run_probed(hidden_limit_laptop(), flat(), quiet_reading()).expect("spot");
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
            let c = view.ceiling.iter().find(|c| &c.label == label).unwrap();
            println!(
                "{label} {hz} Hz (band {:.0} Hz): clean {:+.2} dB, failed {:?}, {:?}; ceiling {:.2} dB",
                b.hz,
                b.clean_db,
                b.bad_db,
                b.why,
                c.at(hz)
            );
            let p = &c.probe.bands[c.probe.band_of(hz)];
            println!(
                "    probe (how loud the band may be driven): clean {:+.2} dB, failed {:?}, {:?}",
                p.clean_db, p.bad_db, p.why
            );
            found.push((label.clone(), hz, want, *b));
        }
    }
    for c in &view.charts {
        println!("{}: off the curve by round {:.2?} dB", c.label, c.errors);
    }
    assert_eq!(found.len(), 4, "Left and Right, both bands");
    (view, found)
}

/// The hidden limits are how loud a band may be driven (the fake rattles past a level,
/// whatever the shape of the sweep), so they are the safe ceiling's to find: the probe
/// before the first round finds both to within 1 dB (its last clean step and the step
/// that distorted), and the loop never drives a band past it
/// ([`no_sweep_drives_past_the_safe_ceiling_in_any_band`]). A lift over the rest of the
/// sweep is a different thing since weak-correction-lifts (owner 2026-12-07): it is
/// tried in full with the whole sweep turned down under that ceiling, where this speaker
/// plays it clean, so the loop's own limits ([`LoopView::proven`]) hold no failed lift
/// here. This test used to read the hidden limits from those, from when a lift was
/// always played louder. The error against the curve comes down.
#[test]
fn loop_finds_hidden_limits_within_1_db() {
    let (view, found) = run_hidden_limits();
    for (label, hz, want, _) in found {
        let c = view.ceiling.iter().find(|c| c.label == label).unwrap();
        let b = c.probe.bands[c.probe.band_of(hz)];
        assert!(
            (b.clean_db - want).abs() <= 1.0,
            "{label} {hz} Hz: found {:.2} dB, the limit is {want} dB",
            b.clean_db
        );
        assert!(
            b.bad_db.is_some_and(|bad| bad > want),
            "{label} {hz} Hz: no failed level over the limit: {b:?}"
        );
        assert_eq!(b.why, flatfield_dsp::push::Why::Distorts, "{label} {hz} Hz");
    }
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

/// Every sweep of a run, band by band: how many dB over its speaker's safe ceiling it
/// drove its outputs (the device's own reading, [`excess_db`]); the sweep on every
/// speaker at once is held to the lowest of their ceilings.
fn over_ceiling(
    base: &MeasureRequest,
    calls: &[Call],
    ceiling: &[Ceiling],
) -> Vec<(usize, f64, f64)> {
    let of = |i: usize| -> Vec<f64> {
        let label = ["Left", "Right"][i];
        ceiling
            .iter()
            .find(|c| c.label == label)
            .unwrap()
            .db
            .clone()
    };
    calls
        .iter()
        .enumerate()
        .map(|(k, c)| {
            let limit = if c.1.is_empty() {
                of(c.0)
            } else {
                let (a, b) = (of(0), of(1));
                a.iter().zip(&b).map(|(x, y)| x.min(*y)).collect()
            };
            let (x, hz) = excess_db(base, &c.2, &limit);
            (k, x, hz)
        })
        .collect()
}

/// Owner 2026-12-05: louder, but never past the safe ceiling the Level step's reading
/// and the probe set. Every sweep of every round (probe included), read sample by sample
/// against its speaker's ceiling, on the hidden-limit laptop and the plain fake; and the
/// boosted sweeps do play louder than the plain one (the louder level).
#[test]
fn no_sweep_drives_past_the_safe_ceiling_in_any_band() {
    for (name, fake, decisions) in [
        ("hidden limits", hidden_limit_laptop(), flat()),
        ("linear laptop", Spy::new(0.0), Decisions::default()),
    ] {
        let (spy, took, view, base, _) =
            run_probed(fake, decisions, quiet_reading()).expect("spot");
        let calls = spy.calls.lock().unwrap();
        let all = over_ceiling(&base, &calls, &view.ceiling);
        let worst = all.iter().max_by(|a, b| a.1.total_cmp(&b.1)).unwrap();
        println!(
            "{name}: {} sweeps, closest to the ceiling {:+.2} dB (call {}, {:.0} Hz)",
            all.len(),
            worst.1,
            worst.0,
            worst.2
        );
        let over: Vec<_> = all.iter().filter(|x| x.1 > READ_SLACK_DB).collect();
        assert!(over.is_empty(), "{name}: past the ceiling: {over:?}");
        let louder = took.iter().filter(|t| t.4 > base.level_dbfs + 1.0).count();
        assert!(louder > 0, "{name}: no boosted sweep played louder");
    }
}

/// A fragile speaker (rattling from 2 dB over the plain sweep's level): the probe holds
/// most bands at its first step (3 dB) and the rest by the second (bass tolerates more
/// distortion before it counts), the loop never plays above that, and every boost stays
/// within it.
#[test]
fn fragile_speaker_gets_a_low_ceiling() {
    let (spy, _, view, base, _) =
        run_probed(fragile_laptop(), flat(), quiet_reading()).expect("spot");
    for c in &view.ceiling {
        let most = c.most_db();
        let speaker = c.held_by.iter().filter(|h| **h == HeldBy::Speaker).count();
        println!(
            "{}: ceiling up to {most:.2} dB, {speaker} bands held by the speaker",
            c.label
        );
        let step = safe_level::PROBE_STEP_DB;
        let low = c.db.iter().filter(|d| **d <= step + 0.05).count();
        assert!(most <= 2.0 * step + 0.05, "{}: {most}", c.label);
        assert!(
            low * 2 > c.db.len(),
            "{}: {low} bands at the first step",
            c.label
        );
        assert!(
            speaker * 2 > c.held_by.len(),
            "{}: {speaker} held by the speaker",
            c.label
        );
    }
    let calls = spy.calls.lock().unwrap();
    let over: Vec<_> = over_ceiling(&base, &calls, &view.ceiling)
        .into_iter()
        .filter(|x| x.1 > READ_SLACK_DB)
        .collect();
    assert!(over.is_empty(), "past the ceiling: {over:?}");
    // The ceiling holds how loud a sweep plays (checked above: no sweep went past it),
    // not how far a band is lifted over the rest: a lift is tried with the whole sweep
    // turned down, so a proven lift may be larger than its band's ceiling, up to the
    // most any band is lifted.
    for (label, l) in &view.proven {
        for x in &l.bands {
            assert!(
                x.clean_db <= flatfield_dsp::push::CEILING_DB + 1e-9
                    && x.max_db == flatfield_dsp::push::CEILING_DB,
                "{label} {:.0} Hz: {x:?}",
                x.hz
            );
        }
    }
}

/// A loud system read through a calibrated mic (82 dB SPL in every band): the ears'
/// limit holds every band's ceiling at 3 dB, and no sweep goes past it.
#[test]
fn loud_system_is_held_by_the_ear_limit() {
    let loud = LevelReading {
        bands: flatfield_audio::level::band_centers(50.0, 20_000.0)
            .into_iter()
            .map(|f| (f, 82.0))
            .collect(),
        calibrated: true,
    };
    let (limit, _) = safe_level::pre_ceiling(Some(&loud), &MeasureRequest::new("o", "i"));
    let spy = Arc::new(Spy {
        limit,
        ..Arc::try_unwrap(Spy::new(0.0)).ok().unwrap()
    });
    let (spy, _, view, base, _) = run_probed(spy, Decisions::default(), loud).expect("spot");
    for c in &view.ceiling {
        println!("{}: ceiling up to {:.2} dB", c.label, c.most_db());
        assert!(
            c.held_by.iter().all(|h| *h == HeldBy::Ear),
            "{:?}",
            c.held_by
        );
        assert!(c.db.iter().all(|d| *d <= 3.0 + 0.05), "{:?}", c.db);
    }
    let calls = spy.calls.lock().unwrap();
    let over: Vec<_> = over_ceiling(&base, &calls, &view.ceiling)
        .into_iter()
        .filter(|x| x.1 > READ_SLACK_DB)
        .collect();
    assert!(over.is_empty(), "past the ceiling: {over:?}");
}

/// The solve of what a view shows: its estimates as spot 1 and the limits it holds.
fn solve_of(view: &LoopView, base: &Decisions, pushing: bool) -> flatfield_app::SolvedReview {
    let m = flatfield_app::SpotMeasurement {
        curves: view
            .charts
            .iter()
            .map(|c| flatfield_app::SpeakerCurve {
                label: c.label.clone(),
                curve: c.steady.clone().expect("an estimate"),
                ir: None,
            })
            .collect(),
        targets: Vec::new(),
    };
    let spots = [Some(m), None, None];
    let channels =
        flatfield_app::review::build_channel_measurements(&spots, &[1.0, 1.0, 0.5], None);
    let solver_channels =
        flatfield_app::review::build_solver_channel_measurements(&spots, &[1.0, 1.0, 0.5], None);
    let mut d = base.clone();
    d.room_free_from_hz = flatfield_app::review::room_free_from_hz(&spots);
    d.set_proven(&view.proven, pushing);
    flatfield_app::review::compute_solve_with_solver_until(
        &d,
        &channels,
        &solver_channels,
        None,
        flatfield_dsp::optimize::REPEAT_FLOOR_DB,
        &|| false,
    )
    .expect("solve finishes")
}

/// The Measure screen's per-round errors, the session list's error and Review's loudness
/// line and gap lines: each round's error is Review's own number from that round's
/// solve (the first the spot without correction), the last is the number Review shows
/// for the same measurements, solved afresh, and every one is the drawn lines' RMS
/// distance from the drawn target over the corrected range.
#[test]
fn every_shown_number_matches_the_drawn_data() {
    let flat = Decisions {
        target: flatfield_app::review::TargetPreset::Flat,
        ..Decisions::default()
    };
    let (_, _, view, _, seen) = run_spy_with(hidden_limit_laptop(), flat.clone()).expect("spot");
    assert_eq!(seen.ended.len(), view.rounds);
    let review = solve_of(&view, &flat, false);
    let shown = view.solve.as_ref().expect("the loop's last solve");
    let mut last = Vec::new();
    let mut checked = 0;
    for chart in view.charts.iter().filter(|c| c.label != "All together") {
        assert_eq!(chart.errors.len(), view.rounds + 1, "{}", chart.label);
        let sp = shown
            .speaker_plots
            .iter()
            .find(|p| p.name == chart.label)
            .unwrap();
        let fresh = review
            .speaker_plots
            .iter()
            .find(|p| p.name == chart.label)
            .unwrap();
        let mine = *chart.errors.last().unwrap();
        println!(
            "{}: errors {:.4?}; Measure's chart {:.4} -> {:.4}; Review {:.4} -> {:.4}",
            chart.label,
            chart.errors,
            sp.miss_before_db,
            sp.miss_after_db,
            fresh.miss_before_db,
            fresh.miss_after_db
        );
        assert_eq!(mine, sp.miss_after_db, "{}", chart.label);
        assert!((mine - fresh.miss_after_db).abs() < 1e-9, "{}", chart.label);
        assert!(
            (sp.miss_before_db - fresh.miss_before_db).abs() < 1e-9,
            "{}",
            chart.label
        );
        checked += chart.errors.len();
        last.push(mine);
    }
    let mine = (last.iter().map(|e| e * e).sum::<f64>() / last.len() as f64).sqrt();
    let session = flatfield_app::measure_loop::session_error_db(&view).expect("an error");
    println!("session list: shown {session:.4} dB, from the drawn data {mine:.4} dB");
    assert!((mine - session).abs() < 1e-9);
    assert!((review.session_miss().1 - session).abs() < 1e-9);

    // Review's loudness line under each chart, from its drawn curves.
    let solve = solve_of(&view, &flat, false);
    let mut losses = 0;
    for sp in &solve.speaker_plots {
        println!("{}: {}", sp.name, sp.loudness);
        let low = sp.lf_cutoff_hz.max(20.0);
        let miss = |curve: &[flatfield_app::plot::PlotPoint]| {
            let d: Vec<f64> = curve
                .iter()
                .zip(&sp.target_curve)
                .filter(|(p, _)| {
                    let f = 10f64.powf(p.x);
                    f >= low - 1e-6 && f <= sp.upper_limit_hz + 1e-6
                })
                .map(|(p, t)| p.y - t.y)
                .collect();
            (d.iter().map(|v| v * v).sum::<f64>() / d.len() as f64).sqrt()
        };
        // The volume is what Save writes. By its own rule that is never louder than the
        // largest gain any channel's correction gives anywhere, at any rate it may be
        // played at (44.1 to 192 kHz), plus 0.5 dB allows; loud programs may need less.
        let corr = &solve.primary.correction;
        let peak = flatfield_dsp::optimize::PLAYBACK_RATES
            .iter()
            .flat_map(|&fs| {
                let freqs: Vec<f64> = (0..=3_200)
                    .map(|k| 2f64.powf(f64::from(k) / 192.0))
                    .filter(|f| *f < fs / 2.0 - 1.0)
                    .collect();
                (0..corr.channels.len())
                    .flat_map(|c| corr.response_db(c, fs, &freqs))
                    .collect::<Vec<_>>()
            })
            .map(|v| v - corr.preamp_db)
            .fold(0.0f64, f64::max);
        let numbers: Vec<f64> = sp
            .loudness
            .split_whitespace()
            .filter_map(|w| w.parse().ok())
            .collect();
        assert_eq!(numbers.len(), 3, "{}", sp.loudness);
        let want = [
            miss(&sp.overall_measured),
            miss(&sp.predicted_curve),
            -solve.exported_gain_db,
        ];
        assert!(want[2] >= peak + 0.5 - 0.05, "{} vs {peak}", want[2]);
        println!("  from the drawn data: {want:.3?}");
        for (k, (got, mine)) in numbers.iter().zip(want).enumerate() {
            let tolerance = if k == 2 { 0.1 } else { 0.0501 };
            assert!(
                (got - mine).abs() <= tolerance,
                "{}: {got} vs {mine}",
                sp.loudness
            );
            losses += 1;
        }
    }
    println!(
        "checked from the drawn data: {checked} round errors, 1 session error, {losses} \
         loudness-line numbers"
    );
}

/// A laptop at the ear whose first arrival leads the IR's peak by 0.25 ms, then its desk
/// bounce `1 / (2 null_hz)` after the peak: as the owner's 2026-12-06 session reads
/// (every capture's onset 0.14–0.22 ms before its reference), the in-room reading's lead-in
/// taper all but drops the first arrival, so peak and bounce cancel into a deep null near
/// `null_hz` that the room-free reading (gated from the onset, first arrival kept) does
/// not have. Linear, steady room noise 60 dB under the first capture.
fn desk_null_laptop(null_hz: f64) -> Arc<Spy> {
    let n = AtomicUsize::new(0);
    let room: Mutex<Option<f64>> = Mutex::new(None);
    let fake = FakeBackend::with_closure(move |played: &[f64]| {
        let mut sys = desk_null_system(null_hz);
        sys.snr_db = None;
        let mut y = sys.run(played, 48_000);
        let k = n.fetch_add(1, Ordering::SeqCst) as u64;
        let sigma = *room.lock().unwrap().get_or_insert_with(|| {
            let m = played.len().min(y.len());
            (y[..m].iter().map(|v| v * v).sum::<f64>() / m as f64).sqrt() * 1e-3
        });
        let mut floor = Rng::new(9_000 + k);
        for v in &mut y {
            *v += sigma * floor.gaussian();
        }
        y
    });
    Arc::new(Spy {
        inner: fake,
        calls: Mutex::new(Vec::new()),
        hook: None,
        limit: hard_limit(),
        at_mic: AT_MIC,
    })
}

fn desk_null_system(null_hz: f64) -> SimSystem {
    use flatfield_dsp::sim::Reflection;
    let mut sys = SimSystem::laptop(48_000.0);
    sys.room_modes = flatfield_dsp::biquad::Cascade::default();
    // Overall level as the plain laptop's: the three arrivals sum to about 4.
    sys.gain = 0.5 / 4.0 * 1.5;
    let lead = 0.000_25;
    sys.reflections = [
        (lead, 1.5),
        (lead + 1.0 / (2.0 * null_hz), 1.2),
        (0.006, 0.3),
    ]
    .into_iter()
    .map(|(delay_s, gain)| Reflection { delay_s, gain })
    .collect();
    sys
}

/// Bands 2.5–3.15 kHz: where the desk null sits in-room.
fn null_bands(l: &flatfield_dsp::push::Limits) -> Vec<flatfield_dsp::push::Band> {
    l.bands
        .iter()
        .filter(|b| (2_400.0..=3_200.0).contains(&b.hz))
        .copied()
        .collect()
}

/// Deepest point 2–3.6 kHz below the 500 Hz–2 kHz mean, dB, and where.
fn deepest(c: &flatfield_app::plot::MeasuredCurve) -> (f64, f64) {
    let mid: Vec<f64> = c
        .freqs_hz
        .iter()
        .zip(&c.uncalibrated_db)
        .filter(|(f, _)| (500.0..=2_000.0).contains(*f))
        .map(|(_, d)| *d)
        .collect();
    let m = mid.iter().sum::<f64>() / mid.len() as f64;
    c.freqs_hz
        .iter()
        .zip(&c.uncalibrated_db)
        .filter(|(f, _)| (2_000.0..=3_600.0).contains(*f))
        .map(|(f, d)| (d - m, *f))
        .fold((f64::INFINITY, 0.0), |a, v| if v.0 < a.0 { v } else { a })
}

/// The loop on [`desk_null_laptop`] (Flat, hard ceiling): `room_free` as a laptop is
/// measured now; `false` as the loop read a laptop before (in-room).
fn run_desk_null(room_free: bool) -> (LoopView, Seen) {
    let n = flatfield_dsp::push::centres().len();
    let hard = ["Left", "Right"]
        .map(|label| Ceiling {
            label: label.into(),
            db: hard_limit(),
            held_by: vec![HeldBy::Hard; n],
            probe: flatfield_dsp::push::Limits::new(),
        })
        .to_vec();
    let (_, _, view, _, seen) = run_full(
        desk_null_laptop(2_800.0),
        flat(),
        Some(quiet_reading()),
        Some(hard),
        room_free,
    )
    .expect("spot");
    (view, seen)
}

/// The fake has the owner's desk null (first arrival 0.25 ms before the IR peak, a
/// 1.2-gain bounce half a period of 2.8 kHz after it): a real dip about 10 dB deep at
/// 3.1 kHz, in both readings. Before the in-room window faded in ahead of the first
/// arrival (docs/findings/2026-12-06-first-arrival.md) the in-room reading read it more
/// than 10 dB deeper than room-free, a false null; now the two agree to 1.5 dB.
#[test]
fn desk_null_fake_reads_like_the_owners_laptop() {
    let mut sp = flatfield_dsp::sweep::SweepParams::laptop(48_000.0);
    sp.amplitude = 0.28;
    let sweep = Sweep::new(sp);
    let mut rp = RefParams::default_at(48_000.0);
    rp.amplitude = 0.28;
    let plan = StimulusPlan::new(1, 0, 0, &sweep, &rp, 1.25);
    let stim = plan.render(&sweep, &rp.signal()).remove(0);
    let mut sys = desk_null_system(2_800.0);
    sys.snr_db = None;
    let y = sys.run(&stim, 48_000);
    let ir = flatfield_dsp::timing::analyze(
        &y,
        &plan,
        &sweep,
        &rp.signal(),
        &flatfield_dsp::timing::TimingConfig::default(),
    )
    .expect("sweep found")
    .ir;
    let in_room = deepest(&flatfield_app::plot::MeasuredCurve::from_ir(&ir, None));
    let free = deepest(&flatfield_app::plot::MeasuredCurve::from_ir_room_free(
        &ir, None, 20.0,
    ));
    println!("in-room {in_room:.1?}, room-free {free:.1?} (dB, Hz)");
    assert!(free.0 < -8.0, "a real dip: {free:?}");
    assert!(
        (in_room.0 - free.0).abs() < 1.5,
        "no false in-room null: {in_room:?} vs {free:?}"
    );
}

/// A laptop's loop reads room-free, as Review does: the desk null (a dip the room-free
/// reading fills as the speaker's own) caps no boost (no limit found at 2.5–3.15 kHz), the shortfall
/// there is boosted to within 1.5 dB of the curve, and every error the loop shows is
/// Review's: its last equals Review's "after" of the same spot exactly.
#[test]
fn desk_null_caps_no_boost_on_a_room_free_laptop() {
    let (view, seen) = run_desk_null(true);
    check_desk_null(&view, &seen);
}

/// The old in-room reading on the same fake, for the record (not part of the check:
/// run with `-- --ignored` to see it fail).
#[test]
#[ignore = "shows the in-room loop failing the desk-null check"]
fn desk_null_in_room_loop_fails() {
    let (view, seen) = run_desk_null(false);
    check_desk_null(&view, &seen);
}

fn check_desk_null(view: &LoopView, seen: &Seen) {
    println!("rounds {}", view.rounds);
    for n in &seen.notes {
        println!("note: {n}");
    }
    let solve = solve_of(view, &flat(), false);
    for (label, l) in &view.proven {
        let bands = null_bands(l);
        for b in &bands {
            println!(
                "{label} {:.0} Hz: clean {:+.2} dB, failed {:?}, {:?}",
                b.hz, b.clean_db, b.bad_db, b.why
            );
        }
        let sp = solve
            .speaker_plots
            .iter()
            .find(|p| &p.name == label)
            .unwrap();
        let chart = view.charts.iter().find(|c| &c.label == label).unwrap();
        println!(
            "{label}: loop errors {:.4?}; Review {:.4} -> {:.4}; reading deepest {:.1?}",
            chart.errors,
            sp.miss_before_db,
            sp.miss_after_db,
            deepest(chart.steady.as_ref().unwrap())
        );
        for b in &bands {
            assert!(
                b.bad_db.is_none(),
                "{label} {:.0} Hz: a boost limit was recorded ({:?} at {:?})",
                b.hz,
                b.why,
                b.bad_db
            );
        }
        assert_eq!(
            chart.errors.last().copied(),
            Some(sp.miss_after_db),
            "{label}"
        );
        assert_eq!(
            chart.limits.map(|l| l.miss),
            Some((sp.miss_before_db, sp.miss_after_db))
        );
        // Predicted (Review's after) and before, per band, around the null.
        let edge = 2f64.powf(1.0 / 6.0);
        for b in &bands {
            let mean = |curve: &[flatfield_app::plot::PlotPoint]| {
                let d: Vec<f64> = curve
                    .iter()
                    .zip(&sp.target_curve)
                    .filter(|(p, _)| {
                        let f = 10f64.powf(p.x);
                        f >= b.hz / edge && f < b.hz * edge
                    })
                    .map(|(p, t)| p.y - t.y)
                    .collect();
                d.iter().sum::<f64>() / d.len() as f64
            };
            let (before, after) = (mean(&sp.overall_measured), mean(&sp.predicted_curve));
            println!(
                "{label} {:.0} Hz: {before:+.2} dB before, {after:+.2} dB after",
                b.hz
            );
            assert!(
                after.abs() <= 1.5,
                "{label} {:.0} Hz: {after:+.2} dB from the curve after (before {before:+.2})",
                b.hz
            );
        }
    }
    let session = flatfield_app::measure_loop::session_error_db(view).unwrap();
    let review: Vec<f64> = solve
        .speaker_plots
        .iter()
        .map(|p| p.miss_after_db)
        .collect();
    let rms = (review.iter().map(|e| e * e).sum::<f64>() / review.len() as f64).sqrt();
    assert_eq!(session, rms);
}

/// The owner's laptop as the fake: every sweep played through spot 1's measured Left IR
/// (`FLATFIELD_OWNER_SESSION`, a scratch copy; never committed), steady room noise 60 dB
/// under the first capture. Prints each round's loop error beside Review's, the largest
/// boost proven and the 2–3.6 kHz bands before and after.
#[test]
#[ignore = "needs a copy of the owner's session (FLATFIELD_OWNER_SESSION)"]
fn owner_ir_loop_replay() {
    let path = std::env::var("FLATFIELD_OWNER_SESSION").expect("set FLATFIELD_OWNER_SESSION");
    let opened = flatfield_session::Session::open(&path).expect("open");
    let m = flatfield_app::SpotMeasurement::from_captures(1, &opened.session.captures, None)
        .expect("spot 1");
    let ir = m
        .curves
        .iter()
        .find(|c| c.label == "Left")
        .and_then(|c| c.ir.clone())
        .expect("a Left IR");
    let taps = ir.samples.clone();
    let n = AtomicUsize::new(0);
    let room: Mutex<Option<f64>> = Mutex::new(None);
    let fake = FakeBackend::with_closure(move |played: &[f64]| {
        let mut y = flatfield_dsp::fft::convolve(played, &taps);
        let k = n.fetch_add(1, Ordering::SeqCst) as u64;
        let sigma = *room.lock().unwrap().get_or_insert_with(|| {
            let m = played.len().min(y.len());
            (y[..m].iter().map(|v| v * v).sum::<f64>() / m as f64).sqrt() * 1e-3
        });
        let mut floor = Rng::new(7_000 + k);
        for v in &mut y {
            *v += sigma * floor.gaussian();
        }
        y
    });
    let spy = Arc::new(Spy {
        inner: fake,
        calls: Mutex::new(Vec::new()),
        hook: None,
        limit: hard_limit(),
        at_mic: AT_MIC,
    });
    let bands = flatfield_dsp::push::centres().len();
    let hard = ["Left", "Right"]
        .map(|label| Ceiling {
            label: label.into(),
            db: hard_limit(),
            held_by: vec![HeldBy::Hard; bands],
            probe: flatfield_dsp::push::Limits::new(),
        })
        .to_vec();
    let decisions = Decisions::default();
    let (_, _, view, _, seen) = run_full(
        spy,
        decisions.clone(),
        Some(quiet_reading()),
        Some(hard),
        true,
    )
    .expect("spot");
    for note in &seen.notes {
        println!("note: {note}");
    }
    let solve = solve_of(&view, &decisions, false);
    for sp in &solve.speaker_plots {
        let chart = view.charts.iter().find(|c| c.label == sp.name).unwrap();
        println!(
            "{}: loop errors per round {:.3?}; Review {:.3} -> {:.3}; last differs by {:.4} dB",
            sp.name,
            chart.errors,
            sp.miss_before_db,
            sp.miss_after_db,
            (chart.errors.last().unwrap() - sp.miss_after_db).abs()
        );
        let edge = 2f64.powf(1.0 / 6.0);
        for c in [2_000.0, 2_520.0, 3_175.0] {
            let mean = |curve: &[flatfield_app::plot::PlotPoint]| {
                let d: Vec<f64> = curve
                    .iter()
                    .zip(&sp.target_curve)
                    .filter(|(p, _)| {
                        let f = 10f64.powf(p.x);
                        f >= c / edge && f < c * edge
                    })
                    .map(|(p, t)| p.y - t.y)
                    .collect();
                d.iter().sum::<f64>() / d.len() as f64
            };
            println!(
                "{} {c:.0} Hz: {:+.2} dB before, {:+.2} dB after",
                sp.name,
                mean(&sp.overall_measured),
                mean(&sp.predicted_curve)
            );
        }
    }
    for (label, l) in &view.proven {
        let top = l.bands.iter().fold((0.0f64, 0.0), |a, b| {
            if b.clean_db > a.0 {
                (b.clean_db, b.hz)
            } else {
                a
            }
        });
        println!(
            "{label}: largest boost proven {:+.2} dB at {:.0} Hz",
            top.0, top.1
        );
    }
}

#[test]
fn two_clipped_sweeps_drop_level_with_note_and_finish() {
    // A mic input that overloads at -30 and -40 dBFS and is clean at -50. Every sweep
    // reads its true loudness (an overload marked by one sample at full scale): one that
    // read far louder than Level heard would be a volume jump, and stop (2.4-F1).
    let spy = Spy::with(
        0.0,
        false,
        Some(Box::new(|_, _, _, samples| {
            if samples.iter().any(|v| (*v * 120.0).abs() >= 1.0) {
                samples[samples.len() / 2] = 1.0 / AT_MIC;
            }
        })),
    );
    let (_, took, _, _, seen) = run_spy(spy).expect("recovers by dropping level");
    assert!(
        seen.notes.iter().any(|n| n.contains(
            "That sweep was too loud for the microphone, so it is being repeated quieter"
        )),
        "missing clip retake note: {:?}",
        seen.notes
    );
    assert!(
        took.iter()
            .filter(|t| t.1 == 1)
            .all(|(_, _, _, _, lvl)| (*lvl - -50.0).abs() < 1e-6),
        "round 1 takes should reflect backed-off -50 dBFS level: {:?}",
        took.iter().map(|t| (&t.0, t.1, t.4)).collect::<Vec<_>>()
    );

    // A capture 80 dB hotter than Level heard, clipped: a volume jump, stopped on the
    // first sweep, never repeated (2.4-F1; it used to retry down to -60 dBFS).
    let always = Spy::with(
        0.0,
        false,
        Some(Box::new(|_, _, _, samples| {
            for v in samples {
                *v *= 10_000.0;
            }
        })),
    );
    let Err(err) = run_spy(always.clone()) else {
        panic!("expected a stop");
    };
    assert!(
        matches!(err, flatfield_audio::MeasureError::VolumeChanged(_)),
        "expected a volume stop, got {err:?}"
    );
    assert_eq!(always.calls.lock().unwrap().len(), 1);
}

#[test]
fn reopened_spot_with_sweep_lift_keeps_quiet_rounds() {
    use flatfield_dsp::sweep::{Sweep, SweepParams};
    use flatfield_dsp::timing::{RefParams, StimulusPlan};
    use flatfield_session::{CaptureEntry, SessionCapture, StimulusParams};

    let fs = 48_000.0;
    let sim = SimSystem::laptop(fs);
    let mut caps = Vec::new();
    for (idx, level_db) in [(-30.0f64, 1usize), (-22.0, 2), (-22.0, 3)]
        .into_iter()
        .map(|(lvl, tk)| (tk, lvl))
    {
        let amp = flatfield_audio::dbfs_to_linear(level_db);
        let sw_p = SweepParams::laptop(fs);
        let mut play_p = sw_p;
        play_p.amplitude = amp;
        let sw = Sweep::new(play_p);
        let mut rp = RefParams::default_at(fs);
        rp.amplitude = amp;
        let plan = StimulusPlan::new(1, 0, 0, &sw, &rp, 1.0);
        let played = plan.render(&sw, &rp.signal())[0].clone();
        let mut s = sim.clone();
        s.snr_db = None;
        let mut cap = s.run(&played, (fs * 0.5) as usize);
        let mut rng = Rng::new(100 + idx as u64);
        for v in &mut cap {
            *v += 1e-4 * rng.gaussian();
        }
        let stim = StimulusParams::standard(play_p, rp, 1.0, level_db, -10.0);
        let mut entry = CaptureEntry::sweep(1, "Left", vec![0], idx, 48_000, stim);
        entry.playback_start_sample = 0;
        caps.push(SessionCapture {
            entry,
            samples: cap.into_iter().map(|v| v as f32).collect(),
        });
    }
    let m = flatfield_app::SpotMeasurement::from_captures(1, &caps, None).expect("reopens spot");
    let target = m.targets.iter().find(|t| t.label == "Left").expect("Left");
    assert_eq!(target.dots.len(), 3);
    assert!(
        target.dots.iter().all(|&d| d == flatfield_app::Dot::Kept),
        "expected all 3 takes Kept with +8 dB sweep lift: {:?}",
        target.dots
    );
}
