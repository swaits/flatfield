//! Item 2.4 on many ordinary rooms (the safety review's simulation): moving the
//! microphone between spots never stops the run; the volume turned up between spots
//! always does.
//!
//! Each room: two speakers with their own roll-off, room mode, crossover bump and
//! treble tilt, up to 5 dB apart, set out as a desk, a living room or a laptop; early
//! reflections, a reverberant tail and a person beside the mic; 24–37 dB SPL of room
//! noise and a 66–74 dB SPL listening level (turned down if Level says so, at every
//! spot). It runs the real Level loop, then spot 1 as the Measure loop does
//! (pre-ceiling, probe, a plain and a corrected round), then spots 2 and 3, each
//! 10 to 60 cm away by real distances, with its own room modes. Then spots 2 and 3 again with the volume turned up 12 and 20 dB just
//! before them: that spot must stop.
//!
//! `cargo test -p flatfield-app --test sweep_rooms` runs 20 rooms; the full table of
//! 400: `cargo test -p flatfield-app --test sweep_rooms -- --ignored --nocapture`.

use flatfield_app::measure_loop::clip_scale;
use flatfield_app::safe_level::{self, LevelReading};
use flatfield_app::sweep_guard::Guard;
use flatfield_audio::level::{Instruction, LEVEL_DIGITAL_DBFS, LevelRequest, run_level};
use flatfield_audio::spot::TOGETHER_LABEL;
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, MeasureError, MeasureRequest,
    PlayRecordRequest, RecordRequest, Result, SweepFilter, SweepPreset, measure_take,
};
use flatfield_cal::Calibration;
use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::sim::Rng;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone)]
struct Speaker {
    gain: f64,
    delay: usize,
    filters: Vec<FilterSpec>,
    reflections: Vec<(usize, f64)>,
}

struct Room {
    level_dbfs: f64,
    ambient: Vec<f64>,
    here: Mutex<[Speaker; 2]>,
    /// The person's volume knob, dB: it turns every speaker at every spot.
    knob: Mutex<f64>,
}

impl Room {
    /// Room `seed`: spot 1, 2 and 3. Fair to the guard (the re-check's four
    /// corrections): a reverberant tail, so left and right add as power and not as
    /// one coherent sound; speakers up to 5 dB uneven; spots 10 to 60 cm away (10 to
    /// 22 cm for a laptop), forward or back, by distance; and a person beside the
    /// microphone who reflects and shadows.
    fn new(seed: u64, stereo: bool, sens: f64) -> (Self, [[Speaker; 2]; 2]) {
        let mut rng = Rng::new(seed * 104729 + 37);
        let mut u = |lo: f64, hi: f64| lo + rng.uniform() * (hi - lo);

        let target_spl = u(66.0, 74.0);
        let level_dbfs = if u(0.0, 1.0) < 0.60 {
            LEVEL_DIGITAL_DBFS
        } else {
            u(-23.0, -13.0)
        };
        let g = 10f64.powf((target_spl - 3.0 - 94.0 + sens - level_dbfs + 3.01) / 20.0);

        // Uneven speakers: realistic 0 to 5 dB L/R level difference (e.g. one speaker near side wall/corner)
        let lr_imbalance = u(-5.0, 5.0);
        // Speaker geometry (metres):
        // Stereo: include BOTH nearfield desks (d=0.65..1.1 m) and living rooms (d=1.2..2.8 m)
        // Laptop: speakers at (-0.15, 0.55) and (+0.15, 0.55)
        let (half_w, dist_y) = if stereo {
            if seed.is_multiple_of(4) {
                // Nearfield desk stereo: 0.7..1.3 m wide, 0.65..1.1 m away
                (u(0.35, 0.65), u(0.65, 1.10))
            } else {
                // Living room stereo: 1.2..2.6 m wide, 1.2..2.8 m away
                (u(0.60, 1.30), u(1.2, 2.8))
            }
        } else {
            (0.15, u(0.45, 0.70))
        };
        // Mic at Spot 1: 0..12 cm off-center
        let x0 = u(-0.12, 0.12);
        let y0 = u(-0.08, 0.08);
        let dist = |sx: f64, sy: f64, mx: f64, my: f64| {
            ((sx - mx).powi(2) + (sy - my).powi(2)).sqrt().max(0.15)
        };
        let d_l0 = dist(-half_w, dist_y, x0, y0);
        let d_r0 = dist(half_w, dist_y, x0, y0);

        let hp = if stereo {
            u(40.0, 75.0)
        } else {
            u(150.0, 320.0)
        };

        let mut make_speaker = |gain: f64, d_m: f64| {
            let filters = vec![
                FilterSpec::Highpass { f0: hp, q: 0.707 },
                FilterSpec::Peaking {
                    f0: u(85.0, 280.0),
                    q: u(2.5, 5.5),
                    gain_db: u(-5.5, 5.5),
                },
                FilterSpec::Peaking {
                    f0: u(650.0, 3800.0),
                    q: u(1.2, 3.2),
                    gain_db: u(-4.0, 4.0),
                },
                FilterSpec::HighShelf {
                    f0: u(4500.0, 9000.0),
                    q: 0.707,
                    gain_db: u(-3.0, 3.0),
                },
            ];
            let delay = (240.0 + (d_m - d_l0.min(d_r0)) / 343.0 * 48_000.0).round() as usize;
            let mut reflections = Vec::new();
            // Person near microphone: close reflection at 15–40 cm (~20–56 samples)
            let body_d = (u(0.15, 0.40) / 343.0 * 48_000.0) as usize;
            let body_a = u(0.08, 0.22) * if u(0.0, 1.0) < 0.5 { 1.0 } else { -1.0 };
            reflections.push((body_d, body_a));
            // Early reflections (3–4)
            for k in 0..if stereo { 4 } else { 3 } {
                let d = (k + 1) * 110 + u(20.0, 180.0) as usize;
                let a = u(0.10, 0.30) * if u(0.0, 1.0) < 0.5 { 1.0 } else { -1.0 };
                reflections.push((d, a));
            }
            // Diffuse tail (16 taps, 15..120 ms, decaying exponentially; incoherent between L and R)
            let rt60 = if stereo { u(0.25, 0.50) } else { u(0.18, 0.35) };
            for _ in 0..16 {
                let t_s = u(0.015, 0.120);
                let d = (t_s * 48_000.0) as usize;
                let env = 10f64.powf(-3.0 * t_s / rt60);
                let a = u(0.04, 0.14) * env * if u(0.0, 1.0) < 0.5 { 1.0 } else { -1.0 };
                reflections.push((d, a));
            }
            Speaker {
                gain,
                delay,
                filters,
                reflections,
            }
        };

        let left0 = make_speaker(g * 10f64.powf(lr_imbalance / 40.0), d_l0);
        let right0 = make_speaker(g * 10f64.powf(-lr_imbalance / 40.0), d_r0);

        // Spots 2 and 3: physical mic moves of 10 to 60 cm (stereo) or 10 to 25 cm (laptop ear-to-ear)
        let move_cm = if stereo { u(10.0, 60.0) } else { u(10.0, 22.0) };
        let move_m = move_cm / 100.0;
        let move_fwd = if stereo {
            u(-0.20, 0.25)
        } else {
            u(-0.05, 0.08)
        };
        let mut moved = |toward_left: bool| {
            let mx = x0 + if toward_left { -move_m } else { move_m };
            let my = y0 + move_fwd;
            let d_l = dist(-half_w, dist_y, mx, my);
            let d_r = dist(half_w, dist_y, mx, my);
            // Inverse-distance gain change (clamped to realistic reverberant-room slope ~0.75 of free field)
            let dl_db = 20.0 * (d_l0 / d_l).log10() * 0.85;
            let dr_db = 20.0 * (d_r0 / d_r).log10() * 0.85;
            // Person near mic: head/body shadowing on far speaker (-1 to -2.5 dB) or small torso baffle (+0 to +1.5 dB)
            let shadow = u(0.0, 2.0);
            let baffle = u(0.0, 1.5);
            let (mut l, mut r) = (left0.clone(), right0.clone());
            l.gain *= 10f64.powf((dl_db + if toward_left { baffle } else { -shadow }) / 20.0);
            r.gain *= 10f64.powf((dr_db + if toward_left { -shadow } else { baffle }) / 20.0);
            let dmin = d_l.min(d_r);
            l.delay = (240.0 + (d_l - dmin) / 343.0 * 48_000.0).round() as usize;
            r.delay = (240.0 + (d_r - dmin) / 343.0 * 48_000.0).round() as usize;
            // Different room modes + reflections at the moved spot
            for sp in [&mut l, &mut r] {
                sp.filters.push(FilterSpec::Peaking {
                    f0: u(100.0, 450.0),
                    q: 3.5,
                    gain_db: u(-3.5, 3.5),
                });
                sp.filters.push(FilterSpec::Peaking {
                    f0: u(500.0, 2500.0),
                    q: 2.5,
                    gain_db: u(-2.5, 2.5),
                });
            }
            [l, r]
        };
        let spots = [moved(true), moved(false)];
        let noise = 10f64.powf((u(24.0, 37.0) - 94.0 + sens) / 20.0);
        let ambient = (0..48_000).map(|_| rng.gaussian() * noise).collect();
        let room = Self {
            level_dbfs,
            ambient,
            here: Mutex::new([left0, right0]),
            knob: Mutex::new(0.0),
        };
        (room, spots)
    }

    fn fake(&self, outputs: &[usize]) -> FakeBackend {
        let here = self.here.lock().unwrap().clone();
        let knob = 10f64.powf(*self.knob.lock().unwrap() / 20.0);
        let outs = outputs.to_vec();
        let max_tail = here
            .iter()
            .flat_map(|sp| sp.reflections.iter().map(move |(d, _)| sp.delay + *d))
            .max()
            .unwrap_or(1024)
            + 64;
        let mut be = FakeBackend::with_closure(move |played| {
            let mut out = vec![0.0; played.len() + max_tail];
            for sp in outs.iter().map(|&c| &here[c]) {
                let mut x = played.to_vec();
                Cascade::from_specs(&sp.filters, 48_000.0).process(&mut x);
                for (d, a) in std::iter::once((0, 1.0)).chain(sp.reflections.iter().copied()) {
                    for (k, &s) in x.iter().enumerate() {
                        out[k + sp.delay + d] += s * sp.gain * knob * a;
                    }
                }
            }
            out.iter().map(|v| v.clamp(-1.0, 1.0)).collect()
        });
        be.ambient.clone_from(&self.ambient);
        be.loop_speedup = 0.0;
        be.progress_pace = std::time::Duration::ZERO;
        be
    }

    fn turn(&self, db: f64) {
        *self.knob.lock().unwrap() += db;
    }
}

impl Backend for Room {
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        Ok(Vec::new())
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        self.fake(&req.output_channels()).play_record(o, i, req)
    }
    fn record(&self, i: &str, req: RecordRequest) -> Result<Capture> {
        self.fake(&[0]).record(i, req)
    }
    fn play_loop(
        &self,
        o: &str,
        i: &str,
        req: LoopStreamRequest,
        on_chunk: &mut dyn FnMut(&[f64]),
    ) -> Result<()> {
        self.fake(&req.channels()).play_loop(o, i, req, on_chunk)
    }
}

/// The volume turned up just before spot 2 or 3, dB: 12 and 20 must be caught; 6 is
/// at the guard's own threshold, measured only.
const JUMPS: [f64; 3] = [6.0, 12.0, 20.0];

/// One room: whether Level and spot 1 let it measure (else why not), and whether
/// spots 2 and 3 stopped as they are and with the volume up by each of [`JUMPS`].
#[derive(Debug)]
struct Outcome {
    spot1: std::result::Result<(), String>,
    /// Per spot (2, 3), as it is: why it stopped, if it did.
    plain: [Option<String>; 2],
    /// Per jump and spot (2, 3): whether that spot stopped.
    caught: [[bool; 2]; 3],
}

fn sweep(
    room: &Room,
    g: &mut Guard,
    label: &str,
    r: &MeasureRequest,
    f: Option<&SweepFilter>,
) -> std::result::Result<(), MeasureError> {
    let mut req = r.clone();
    req.sweep_filter = f.cloned();
    let also: &[usize] = if label == TOGETHER_LABEL { &[1] } else { &[] };
    let m = measure_take(room, req.clone(), also, None)?;
    let at = req.level_dbfs.min(req.ceiling_dbfs)
        + f.map_or(0.0, |f| 20.0 * clip_scale(&req, f).log10());
    g.check(label, &m, f, at)
}

const LABELS: [(usize, &str); 3] = [(0, "Left"), (1, "Right"), (0, TOGETHER_LABEL)];

fn one_room(seed: u64) -> Outcome {
    let stereo = seed.is_multiple_of(2);
    let calibrated = ((seed - 1) / 2).is_multiple_of(2);
    let sens = if calibrated { -11.0 } else { -18.0 };
    let (room, spots) = Room::new(seed, stereo, sens);
    let cal = calibrated.then(|| {
        Calibration::parse("\"Sens Factor =-11.0dB, AGain =18dB, SERNO: 8199999\"\n20 0\n20000 0\n")
            .unwrap()
    });
    let fail = |why: String| Outcome {
        spot1: Err(why),
        plain: [None, None],
        caught: [[false; 2]; 3],
    };
    // Level, turned down as it asks.
    let level = || {
        let mut req = LevelRequest::new("out", "in");
        req.output_channels = vec![0, 1];
        req.digital_dbfs = room.level_dbfs;
        req.sensitivity_dbfs_at_94 = sens;
        req.ear_limit_spl = if calibrated { 85.0 } else { 79.0 };
        req.max_updates = Some(80);
        // Simulated audio runs ahead of real time: no wall clock, so a busy
        // computer never reads as a pause.
        req.wall_s = || 0.0;
        run_level(&room, req, &mut |_| {}).map_err(|e| e.to_string())
    };
    let mut out = match level() {
        Ok(o) => o,
        Err(e) => return fail(e),
    };
    if let Some(Instruction::TurnDown { by_db }) =
        out.last.assessment.as_ref().map(|a| a.instruction.clone())
    {
        room.turn(-(by_db + 0.5));
        out = match level() {
            Ok(o) => o,
            Err(e) => return fail(e),
        };
    }
    if out.last.ended.is_some() || out.room_too_loud || out.last.quieter_db != 0.0 {
        return fail(format!(
            "Level: {:?} at {}",
            out.last.ended, out.last.quieter_db
        ));
    }
    let reading = LevelReading::from_update(&out.last, calibrated);
    let mut base = MeasureRequest::new("out", "in");
    base.level_dbfs = room.level_dbfs;
    base.preset = if stereo {
        SweepPreset::Room
    } else {
        SweepPreset::Laptop
    };
    let level_dbfs = flatfield_audio::safety::playback_dbfs(base.level_dbfs, base.ceiling_dbfs);
    let guard = || Guard::new(Some(&reading), cal.as_ref(), level_dbfs, 2);
    let on = |ch: usize| {
        let mut r = base.clone();
        r.output_channel = ch;
        r.ref_channel = ch;
        r
    };

    // Spot 1, as the Measure loop plays it.
    let mut g = guard();
    let (pre, pre_by) = safe_level::pre_ceiling(Some(&reading), &base);
    let mut ceilings = Vec::new();
    for &(ch, label) in &LABELS[..2] {
        let mut play = |r: &MeasureRequest, f: Option<&SweepFilter>| {
            let mut r = r.clone();
            r.output_channel = ch;
            r.ref_channel = ch;
            let m = measure_take(
                &room,
                {
                    let mut q = r.clone();
                    q.sweep_filter = f.cloned();
                    q
                },
                &[],
                None,
            )?;
            let at = r.level_dbfs.min(r.ceiling_dbfs)
                + f.map_or(0.0, |f| 20.0 * clip_scale(&r, f).log10());
            g.check(label, &m, f, at)?;
            Ok(m)
        };
        match safe_level::probe(label, &on(ch), &pre, &pre_by, &mut play) {
            Ok(c) => ceilings.push(c),
            Err(e) => return fail(format!("probe {label}: {e:?}")),
        }
    }
    let eq = SweepFilter {
        filters: vec![
            FilterSpec::Peaking {
                f0: 250.0,
                q: 2.0,
                gain_db: 3.0,
            },
            FilterSpec::Peaking {
                f0: 1500.0,
                q: 1.5,
                gain_db: -2.0,
            },
        ],
        gain_db: -3.2,
    };
    for round in 0..2 {
        for &(ch, label) in &LABELS {
            let mut r = on(ch);
            let f = (round == 1).then_some(&eq);
            if f.is_some() && label != TOGETHER_LABEL {
                r.level_dbfs = level_dbfs + safe_level::lift_db(&base, &eq, &ceilings[ch].db);
            }
            if let Err(e) = sweep(&room, &mut g, label, &r, f) {
                return fail(format!("spot 1 round {round} {label}: {e:?}"));
            }
        }
    }

    // Spots 2 and 3, each with the volume as it was, then turned up just before it.
    let at_spot = |n: usize, jump: f64| -> Option<String> {
        *room.here.lock().unwrap() = spots[n].clone();
        room.turn(jump);
        let mut g = guard();
        let stop = LABELS.iter().find_map(|&(ch, label)| {
            sweep(&room, &mut g, label, &on(ch), None)
                .err()
                .map(|e| format!("spot {} {label}: {e:?}", n + 2))
        });
        room.turn(-jump);
        stop
    };
    let plain = [0, 1].map(|n| at_spot(n, 0.0));
    let caught = JUMPS.map(|j| [0, 1].map(|n| at_spot(n, j).is_some()));
    Outcome {
        spot1: Ok(()),
        plain,
        caught,
    }
}

/// Rooms `from..from + n` on every core: the table, and the counts it asserts on.
fn rooms(from: u64, n: u64) -> (usize, usize, [usize; 2], usize) {
    let next = AtomicUsize::new(0);
    let all = Mutex::new(Vec::new());
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let k = next.fetch_add(1, Ordering::SeqCst) as u64;
                    if k >= n {
                        break;
                    }
                    let o = one_room(from + k);
                    all.lock().unwrap().push((from + k, o));
                }
            });
        }
    });
    let mut all = all.into_inner().unwrap();
    all.sort_by_key(|r| r.0);
    // Per kind, calibration and spot: measured, false stops, and each jump caught.
    let mut table = std::collections::BTreeMap::<String, [usize; 5]>::new();
    let (mut measured, mut stops, mut caught) = (0, 0, [0; 3]);
    for (seed, o) in &all {
        let kind = if seed % 2 == 0 { "stereo" } else { "laptop" };
        let cal = if (seed - 1) / 2 % 2 == 0 {
            "calibrated"
        } else {
            "uncalibrated"
        };
        if let Err(why) = &o.spot1 {
            println!("room {seed}: stopped before spot 2: {why}");
            continue;
        }
        measured += 1;
        stops += usize::from(o.plain.iter().any(Option::is_some));
        for spot in 0..2 {
            let row = table
                .entry(format!("{kind} | {cal} | spot {}", spot + 2))
                .or_default();
            row[0] += 1;
            if let Some(why) = &o.plain[spot] {
                println!("room {seed}: false stop: {why}");
                row[1] += 1;
            }
            for (j, c) in o.caught.iter().enumerate() {
                row[2 + j] += usize::from(c[spot]);
                caught[j] += usize::from(c[spot]);
                if !c[spot] && j > 0 {
                    println!("room {seed}: +{} dB missed at spot {}", JUMPS[j], spot + 2);
                }
            }
        }
    }
    println!(
        "rooms {from}..{}: kind | mic | spot | measured | false stops | caught +6 | +12 | +20 dB",
        from + n
    );
    for (key, r) in &table {
        println!(
            "{key} | {} | {} | {} | {} | {}",
            r[0], r[1], r[2], r[3], r[4]
        );
    }
    let pct = |k: usize, of: usize| 100.0 * k as f64 / of.max(1) as f64;
    println!(
        "total: {measured} of {n} rooms measured; rooms with a false stop {stops} ({:.2}%); caught of {} spots: +6 dB {} ({:.1}%), +12 dB {} ({:.1}%), +20 dB {} ({:.1}%)",
        pct(stops, measured),
        2 * measured,
        caught[0],
        pct(caught[0], 2 * measured),
        caught[1],
        pct(caught[1], 2 * measured),
        caught[2],
        pct(caught[2], 2 * measured),
    );
    (
        measured,
        stops,
        [caught[1], caught[2]],
        all.len() - measured,
    )
}

/// Over every room of `batches` (`(first seed, rooms)`) together: at most 1% false
/// stops, 95% of +12 dB jumps and every +20 dB jump caught.
fn judge(batches: &[(u64, u64)]) {
    let (mut measured, mut stops, mut caught) = (0, 0, [0, 0]);
    for &(from, n) in batches {
        let (m, s, c, _) = rooms(from, n);
        (measured, stops) = (measured + m, stops + s);
        caught = [caught[0] + c[0], caught[1] + c[1]];
    }
    assert!(
        stops * 100 <= measured,
        "{stops} false stops in {measured} rooms"
    );
    assert!(
        caught[0] * 100 >= 95 * 2 * measured,
        "+12 dB: {caught:?} of {measured}"
    );
    assert_eq!(caught[1], 2 * measured, "+20 dB");
}

#[test]
fn twenty_rooms() {
    judge(&[(1, 20)]);
}

/// 400 rooms: seeds 1–200 and 1001–1200 (`ROOMS` and `SEED` run one batch instead).
#[test]
#[ignore = "minutes: the full table"]
fn many_rooms() {
    match (std::env::var("ROOMS"), std::env::var("SEED")) {
        (Err(_), Err(_)) => judge(&[(1, 200), (1001, 200)]),
        (n, seed) => judge(&[(
            1 + seed.map_or(0, |s| s.parse().unwrap()),
            n.map_or(200, |s| s.parse().unwrap()),
        )]),
    }
}
