//! A real recorded laptop session, reopened and solved through the app's own path
//! (`FlatfieldApp::open_session` → Review's solve), checked against what the raw
//! recordings hold.
//!
//! The first such session (`2026-12-03 16-10 Laptop`) was recorded with 0.62–0.66 s of
//! sound-server latency. The timing search stopped at 0.5 s then, locked onto noise, and
//! the solve came out with a −3.75 dB Right trim from mid-band readings near −60 dB, 30 dB
//! under what the recordings held. So each reading is checked against its own recording
//! ([`recorded_mid_db`], which uses no timing), and the trim against the readings: how
//! loud a session reads is set by the person's volume knob, so no figure from one
//! recording holds for another.
//!
//! The recording is the owner's and is never committed:
//! `FLATFIELD_OWNER_SESSION=<a copy of the .flatfield> cargo test -p flatfield-app
//! --test owner_session owner_session:: -- --ignored --nocapture`.
//!
//! `owner_session_export` saves it through the Export screen's "Save all formats" and
//! reads every file back, the one-EQ files too. With `FLATFIELD_OWNER_EXPORT=<a folder that does not exist>`
//! the files are kept there; without it they go to a temporary folder and are removed.

use egui::Vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT as _, Queryable as _};
use flatfield_app::review::{SolvedReview, one_eq};
use flatfield_app::{FlatfieldApp, RecentSessions, Screen, synthetic_laptop_backend};
use flatfield_dsp::fft;
use flatfield_dsp::sweep::{Sweep, SweepParams};
use flatfield_dsp::target::{
    BOOST_RAMP_OCT, ChannelRegion, DIP_AGREE_DB, MID_BAND_HZ, WEIGHT_FLOOR,
};
use flatfield_export::{
    FormatId, export_named, export_one_eq, is_one_eq, log_grid_48ppo, read_back_response_db,
};
use std::path::{Path, PathBuf};

const BANDS: [f64; 9] = [
    63.0, 125.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0,
];

fn band_of(f: f64) -> usize {
    BANDS
        .iter()
        .position(|&c| f < c * 2f64.sqrt())
        .unwrap_or(BANDS.len() - 1)
}

fn row(label: &str, v: &[f64]) {
    let cells: Vec<String> = v.iter().map(|x| format!("{x:6.2}")).collect();
    println!("{label:>22} {}", cells.join(" "));
}

/// Plain (unweighted) RMS of `deviation + corr` over the correction range: one value
/// per spot.
fn per_spot_error(freqs: &[f64], r: &ChannelRegion, corr: &[f64]) -> Vec<f64> {
    r.deviation_db
        .iter()
        .map(|d| {
            let (mut s, mut n) = (0.0, 0.0);
            for i in 0..freqs.len() {
                if r.in_range[i] && freqs[i] >= r.lf_cutoff_hz {
                    s += (d[i] + corr[i]).powi(2);
                    n += 1.0;
                }
            }
            (s / n).sqrt()
        })
        .collect()
}

/// Mean of `x` over the grid points of each octave band inside the correction range.
fn band_means(freqs: &[f64], r: &ChannelRegion, x: &[f64]) -> Vec<f64> {
    let (mut s, mut n) = (vec![0.0; BANDS.len()], vec![0.0; BANDS.len()]);
    for i in 0..freqs.len() {
        if r.in_range[i] && freqs[i] >= r.lf_cutoff_hz {
            s[band_of(freqs[i])] += x[i];
            n[band_of(freqs[i])] += 1.0;
        }
    }
    s.iter()
        .zip(&n)
        .map(|(s, n)| if *n > 0.0 { s / n } else { f64::NAN })
        .collect()
}

/// Weight from which a grid point counts in the gate: its spots agree and it is no
/// deliberate null (see `target::prepare`).
const GATE_WEIGHT: f64 = 0.5;
/// The gate's thresholds, dB: a point this far off target...
const GATE_OFF_DB: f64 = 3.0;
/// ...must be moved at least this far toward it, where its own limit allows that much.
const GATE_MOVE_DB: f64 = 1.0;

/// A flagged ramp-shoulder point whose correction is within this of the ideal's is held
/// back, not failed (dip-follow, 2026-12-03: the owner's Right at 3024 Hz gets 0.94 dB
/// against an ideal of 0.97 dB and a required 0.95 dB).
const GATE_IDEAL_DB: f64 = 0.5;

/// Spots' level range (dB) from which a de-weighted dip counts as position-dependent:
/// the middle of [`DIP_AGREE_DB`], where the solver's agreement credit (a smoothstep
/// across it) falls under one half. The far end (no credit at all) failed a dip the
/// solver protects at 9 % credit: the owner's room-free Left at 2854 Hz, spots
/// −4.4 / −4.8 / −8.1 dB (3.6 dB apart), weight 0.06 (bass-measure, 2026-12-05).
const POSITION_DIP_RANGE_DB: f64 = 0.5 * (DIP_AGREE_DB.0 + DIP_AGREE_DB.1);

fn house_deviation(r: &ChannelRegion, i: usize) -> f64 {
    r.deviation_db
        .iter()
        .zip(&r.position_weights)
        .map(|(d, w)| w * d[i])
        .sum()
}

/// Reconstruct the weaker speaker's achievable level from the two independent
/// solves. Neither the paired ideal nor the correction being tested sets this bar.
fn check_pair_offsets(solved: &SolvedReview) {
    if solved.primary.correction.mode == flatfield_dsp::correction::ChannelMode::Global {
        for r in &solved.regions {
            assert!(r.pair_offset_db.iter().all(|&x| x == 0.0));
        }
        return;
    }
    let (original, ideal) = solved.unpaired.as_deref().expect("unpaired laptop solve");
    let freqs = &solved.freqs;
    assert_eq!(original.len(), 2);
    assert_eq!(solved.regions.len(), 2);
    let mut expected = vec![0.0_f64; freqs.len()];
    for (ci, r) in original.iter().enumerate() {
        let curve = &ideal.curves_db[ci];
        let paired = &solved.regions[ci];
        assert_eq!(r.target_db, paired.target_db);
        assert_eq!(r.deviation_db, paired.deviation_db);
        assert_eq!(r.position_weights, paired.position_weights);
        assert!(r.pair_offset_db.iter().all(|&x| x == 0.0));
        assert!(
            r.rms_error_db(curve) < r.rms_error_db(&vec![0.0; freqs.len()]),
            "{}: unpaired ideal did not improve house error",
            r.name
        );

        // Interpolate through noise-masked gaps in log frequency, holding the ends.
        let measured: Vec<_> = (0..freqs.len())
            .filter(|&i| !r.quiet[i])
            .map(|i| (freqs[i].log2(), house_deviation(r, i) + curve[i]))
            .collect();
        let power: Vec<_> = freqs
            .iter()
            .map(|f| {
                let x = f.log2();
                let j = measured.partition_point(|&(u, _)| u < x);
                let (lo, a) = measured[j.saturating_sub(1)];
                let (hi, b) = measured[j.min(measured.len() - 1)];
                let db = if lo == hi {
                    a
                } else {
                    a + (b - a) * (x - lo) / (hi - lo)
                };
                10f64.powf(db.clamp(-80.0, 40.0) / 10.0)
            })
            .collect();
        let smoothed = flatfield_dsp::smoothing::fractional_octave(freqs, &power, 3.0);
        for (offset, p) in expected.iter_mut().zip(smoothed) {
            *offset = offset.min(10.0 * p.log10());
        }
    }
    for r in &solved.regions {
        for (i, &want) in expected.iter().enumerate() {
            let got = r.pair_offset_db[i];
            assert!(
                (got - want).abs() < 1e-9,
                "{} at {} Hz: pair offset {got}, expected {want}",
                r.name,
                freqs[i]
            );
        }
    }
}

/// The correction gate's findings for one channel.
#[derive(Default)]
struct Gate {
    /// Points that fail the gate.
    failures: Vec<String>,
    /// Short of the house move but already within tolerance of the verified pair.
    held_by_pair: Vec<String>,
    /// Flagged points on the shoulder of a position-dependent dip: their boost limit is
    /// ramped down toward the protected dip (see `target::prepare`) and even the ideal
    /// correction under the same limits falls short of the gate's required move there.
    /// Listed with their numbers, not counted as failures.
    held_back: Vec<String>,
}

/// The correction gate, per grid point (an octave-band mean lets a cut peak cancel an
/// unfilled dip, and lets a deliberately unfilled null drag a band; findings 2026-12-03):
/// every in-range point above the LF cutoff whose weight is at least [`GATE_WEIGHT`] and
/// whose position-weighted deviation is more than [`GATE_OFF_DB`] off the paired target must be
/// moved toward the target by at least [`GATE_MOVE_DB`], or as far as its own limit
/// allows if that is less. A flagged boost point whose limit was lowered by the ramp
/// from a neighbouring protected, position-dependent dip (weight below [`GATE_WEIGHT`],
/// spots at least [`POSITION_DIP_RANGE_DB`] apart, within [`BOOST_RAMP_OCT`]), and where
/// `ideal` (the channel's ideal correction: fine bank, same limits) cannot make the
/// required move either, or the correction is within [`GATE_IDEAL_DB`] of the ideal,
/// goes to [`Gate::held_back`]; every other flagged point fails.
fn gate(freqs: &[f64], r: &ChannelRegion, corr: &[f64], ideal: &[f64]) -> Gate {
    let cap = r
        .max_db
        .iter()
        .zip(&r.in_range)
        .filter(|(_, ir)| **ir)
        .fold(0.0f64, |m, (x, _)| m.max(*x));
    let slope = cap / BOOST_RAMP_OCT;
    let range = |j: usize| {
        let (lo, hi) = r
            .deviation_db
            .iter()
            .zip(&r.position_weights)
            .filter(|(_, w)| **w > 0.0)
            .fold((f64::MAX, f64::MIN), |(lo, hi), (d, _)| {
                (lo.min(d[j]), hi.max(d[j]))
            });
        hi - lo
    };
    // The protected, position-dependent dip whose ramp sets point `i`'s boost limit.
    let ramp_source = |i: usize| {
        let own = cap.min(cap * r.weight[i].max(WEIGHT_FLOOR));
        if r.max_db[i] >= own - 0.05 {
            return None;
        }
        (0..freqs.len()).find(|&j| {
            let doct = (freqs[i] / freqs[j]).log2().abs();
            r.in_range[j]
                && doct <= BOOST_RAMP_OCT
                && r.weight[j] < GATE_WEIGHT
                && range(j) >= POSITION_DIP_RANGE_DB
                && r.max_db[i] <= r.max_db[j] + slope * doct + 0.05
        })
    };
    let mut out = Gate::default();
    for i in 0..freqs.len() {
        if !r.in_range[i] || freqs[i] < r.lf_cutoff_hz || r.weight[i] < GATE_WEIGHT {
            continue;
        }
        let house = house_deviation(r, i);
        let d = house - r.pair_offset_db[i];
        // Inside the pair tolerance, check the original house move for reporting.
        let within_pair = d.abs() <= GATE_OFF_DB;
        let off = if within_pair { house } else { d };
        let (moved, allowed) = if off < -GATE_OFF_DB {
            (corr[i], r.max_db[i])
        } else if off > GATE_OFF_DB {
            (-corr[i], -r.min_db[i])
        } else {
            continue;
        };
        let need = GATE_MOVE_DB.min(allowed) - 0.05;
        let spoiled = within_pair && (d + corr[i]).abs() > GATE_OFF_DB;
        if moved < need || spoiled {
            let line = format!(
                "{:.0} Hz: {house:.2} dB off house, pair offset {:.2} dB, {d:.2} dB off pair, correction {:.2} dB, ideal {:.2} dB, own limit allows {allowed:.2} dB, weight {:.2}",
                freqs[i], r.pair_offset_db[i], corr[i], ideal[i], r.weight[i]
            );
            if spoiled {
                out.failures.push(line);
                continue;
            }
            if within_pair {
                out.held_by_pair.push(line);
                continue;
            }
            // Held back only where the ideal (many narrow filters, same limits) cannot
            // make the move either: a shortfall the ideal avoids is the realization's.
            // A ramp-shoulder point the realized bank follows to within GATE_IDEAL_DB of
            // the ideal is as far as this kind of correction goes there.
            let ideal_short =
                d < 0.0 && (ideal[i] < need || (ideal[i] - corr[i]).abs() <= GATE_IDEAL_DB);
            match ideal_short.then(|| ramp_source(i)).flatten() {
                Some(j) => out.held_back.push(format!(
                    "{line}; limit ramped from the dip at {:.0} Hz (spots {:.1} dB apart, weight {:.2}, limit {:.2} dB)",
                    freqs[j],
                    range(j),
                    r.weight[j],
                    r.max_db[j]
                )),
                None => out.failures.push(line),
            }
        }
    }
    out
}

#[test]
fn gate_requires_movement_in_the_direction_of_the_paired_target() {
    use flatfield_dsp::target::{ChannelMeasurements, Rules, Target, prepare};
    let freqs = [500.0, 1000.0, 2000.0];
    let channel = ChannelMeasurements {
        name: "Left".into(),
        positions: vec![vec![0.0; 3]; 2],
        weights: vec![3.0, 1.0],
    };
    let mut regions = prepare(&freqs, &[channel], &Target::flat(), &Rules::nearfield());
    let r = &mut regions[0];
    r.deviation_db[0][1] = -8.0; // Weighted mean −6 dB, arithmetic mean −4 dB.
    let mut check = |offset, correction| {
        r.pair_offset_db[1] = offset;
        gate(&freqs, r, &[0.0, correction, 0.0], &[0.0; 3])
    };
    // The house calls for a boost, but this pair needs a cut.
    assert_eq!(check(-10.0, 1.0).failures.len(), 1);
    assert!(check(-10.0, -1.0).failures.is_empty());
    assert_eq!(check(-2.99, 0.0).failures.len(), 1);
    assert_eq!(check(-2.99, 0.94).failures.len(), 1);
    assert!(check(-2.99, 0.95).failures.is_empty());
    assert_eq!(check(-3.0, 0.0).held_by_pair.len(), 1);
    assert_eq!(check(-3.0, -1.0).failures.len(), 1);
    assert_eq!(check(0.0, 0.0).failures.len(), 1);
    // Exactly on the house curve, but 4 dB above the pair.
    r.deviation_db[0][1] = 0.0;
    r.pair_offset_db[1] = -4.0;
    assert_eq!(gate(&freqs, r, &[0.0; 3], &[0.0; 3]).failures.len(), 1);
}

/// How far a mid-band reading may be from what its recording holds, dB. The reading
/// leaves out the room (a laptop) and the recording's whole energy does not.
const RECORDED_TOL_DB: f64 = 3.0;

/// The mid-band level a recording holds, with no timing analysis: the energy of the whole
/// recording over the energy of the sweep that was played, the mean over 1/6-octave bands.
fn recorded_mid_db(c: &flatfield_session::SessionCapture) -> f64 {
    let stim = c.entry.stimulus.expect("a sweep");
    let sweep = Sweep::new(SweepParams::from(stim.sweep));
    let x: Vec<f64> = c.samples[c.entry.playback_start_sample..]
        .iter()
        .map(|&v| f64::from(v))
        .collect();
    let n = x.len().max(sweep.signal.len()).next_power_of_two();
    let (y, p) = (fft::rfft(&x, n), fft::rfft(&sweep.signal, n));
    let bin = |f: f64| (f * n as f64 / stim.sweep.sample_rate_hz) as usize;
    let step = 2f64.powf(1.0 / 6.0);
    let (mut f, mut sum, mut bands) = (MID_BAND_HZ.0, 0.0, 0.0);
    while f < MID_BAND_HZ.1 {
        let band = bin(f)..bin(f * step);
        let heard: f64 = y[band.clone()].iter().map(|v| v.norm_sqr()).sum();
        let played: f64 = p[band].iter().map(|v| v.norm_sqr()).sum();
        sum += 10.0 * (heard / played).log10();
        bands += 1.0;
        f *= step;
    }
    sum / bands
}

#[test]
#[ignore = "needs a copy of the owner's session (FLATFIELD_OWNER_SESSION)"]
fn owner_session_reads_the_real_arrival() {
    let path = std::env::var("FLATFIELD_OWNER_SESSION").expect("set FLATFIELD_OWNER_SESSION");
    let dir = std::env::temp_dir().join(format!("flatfield-owner-session-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (sessions, recents) = (
        dir.join("sessions"),
        RecentSessions::at(dir.join("recent.json")),
    );
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, synthetic_laptop_backend(), true);
            a.set_session_store(Some(sessions), Some(recents));
            a
        });
    while h.state().devices_loading() {
        h.step();
    }
    h.state_mut().open_session(&path);
    assert_eq!(h.state().error_message(), None);
    let started = std::time::Instant::now();
    while h.state().is_solving() || h.state().solved_review().is_none() {
        h.step();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(started.elapsed().as_secs() < 900, "solve did not finish");
    }
    let app = h.state();
    let solved = app.solved_review().expect("solved");
    let freqs = &solved.freqs;
    let fs = 48_000.0;
    println!(
        "spots analysed: {} of {}",
        app.measured_spots(),
        app.spot_count()
    );
    println!("{}", solved.summary_sentence);

    // Mid-band level each spot reads, per speaker, against what its recordings hold
    // (before calibration, which moves this band by under 0.1 dB).
    let session = flatfield_session::Session::open(&path).unwrap().session;
    let mut used = 0;
    let mut misread = Vec::new();
    for i in 0..app.spot_count() {
        let Some(m) = app.spot_measurement(i) else {
            println!("spot {}: no usable sweeps", i + 1);
            continue;
        };
        for label in ["Left", "Right"] {
            let Some(c) = m.curves.iter().find(|c| c.label == label) else {
                println!("spot {} {label}: no usable sweeps", i + 1);
                continue;
            };
            let c = &c.curve;
            used += 1;
            let mid: Vec<f64> = c
                .freqs_hz
                .iter()
                .zip(&c.uncalibrated_db)
                .filter(|(f, _)| **f >= MID_BAND_HZ.0 && **f <= MID_BAND_HZ.1)
                .map(|(_, v)| *v)
                .collect();
            let mid = mid.iter().sum::<f64>() / mid.len() as f64;
            // Step 6 (bass-measure): the treble slope read in-room (frequency-dependent
            // window) and room-free (gated), dB/octave over 1–10 kHz.
            if let Some(ir) = m
                .curves
                .iter()
                .find(|x| x.label == label)
                .and_then(|x| x.ir.as_deref())
            {
                let slope = |k: &flatfield_app::plot::MeasuredCurve| {
                    let pts: Vec<(f64, f64)> = k
                        .freqs_hz
                        .iter()
                        .zip(&k.uncalibrated_db)
                        .filter(|(f, d)| (1_000.0..=10_000.0).contains(*f) && d.is_finite())
                        .map(|(f, d)| (f.log2(), *d))
                        .collect();
                    let n = pts.len() as f64;
                    let (mx, my) = pts
                        .iter()
                        .fold((0.0, 0.0), |a, p| (a.0 + p.0 / n, a.1 + p.1 / n));
                    let sxy: f64 = pts.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
                    let sxx: f64 = pts.iter().map(|p| (p.0 - mx).powi(2)).sum();
                    sxy / sxx
                };
                let in_room = flatfield_app::plot::MeasuredCurve::from_ir_band(ir, None, 20.0);
                let free = flatfield_app::plot::MeasuredCurve::from_ir_room_free(ir, None, 20.0);
                println!(
                    "spot {} {label}: treble slope 1-10 kHz in-room {:+.2} dB/oct, room-free {:+.2} dB/oct",
                    i + 1,
                    slope(&in_room),
                    slope(&free)
                );
            }
            let quiet = (0..c.freqs_hz.len()).filter(|&k| c.is_quiet(k)).count();
            let drawn = c.points.iter().filter(|p| p.y.is_finite()).count();
            println!(
                "spot {} {label}: mid-band {mid:.2} dB, {quiet} of {} points too quiet to measure (below {:.0} Hz), {drawn} drawn",
                i + 1,
                c.freqs_hz.len(),
                (0..c.freqs_hz.len())
                    .filter(|&k| c.is_quiet(k) && c.freqs_hz[k] < 1_000.0)
                    .map(|k| c.freqs_hz[k])
                    .fold(0.0f64, f64::max)
            );
            // The plain sweeps (not those played through a correction), the middle one.
            let mut held: Vec<f64> = session
                .captures
                .iter()
                .filter(|c| {
                    c.entry.spot_index == Some(i + 1)
                        && c.entry.target_label == label
                        && c.entry.played_through.is_none()
                        && !c.entry.spoiled
                })
                .map(recorded_mid_db)
                .collect();
            held.sort_by(f64::total_cmp);
            let want = held[held.len() / 2];
            println!("spot {} {label}: its recording holds {want:.2} dB", i + 1);
            if (mid - want).abs() > RECORDED_TOL_DB {
                misread.push(format!(
                    "spot {} {label}: mid-band {mid:.2} dB, the recording holds {want:.2}",
                    i + 1
                ));
            }
        }
    }
    assert!(used >= 4, "both speakers at both ear spots: {used} curves");
    assert!(misread.is_empty(), "{}", misread.join("; "));

    let corr = &solved.primary.correction;
    check_pair_offsets(solved);
    println!(
        "{:>22} {}",
        "band Hz",
        BANDS.map(|b| format!("{b:6.0}")).join(" ")
    );
    let mut gate_failures = Vec::new();
    let mut held_back = 0;
    let mut held_by_pair = 0;
    for (ci, reg) in solved.regions.iter().enumerate() {
        let trim = corr.channels[ci].gain_db;
        let off = corr.preamp_db + trim;
        let curve: Vec<f64> = corr
            .response_db(ci, fs, freqs)
            .iter()
            .map(|x| x - off)
            .collect();
        let zero = vec![0.0; freqs.len()];
        // Fault 51's reach: no point too quiet to measure is used as speaker data.
        let used_quiet = (0..freqs.len())
            .filter(|&i| reg.quiet[i] && (reg.in_range[i] || reg.weight[i] > 0.0))
            .count();
        println!(
            "{}: {} grid point(s) too quiet to measure, {used_quiet} of them used",
            reg.name,
            reg.quiet.iter().filter(|q| **q).count()
        );
        assert_eq!(used_quiet, 0, "{}: too-quiet points used", reg.name);
        println!(
            "== {}: anchor {:.2} dB, trim {:.2} dB, preamp {:.2} dB, weighted error {:.2} -> {:.2} dB",
            reg.name,
            reg.anchor_db,
            trim,
            corr.preamp_db,
            reg.rms_error_db(&zero),
            solved.primary.channels[ci].error_vs_target_db,
        );
        row("per-spot error before", &per_spot_error(freqs, reg, &zero));
        row("per-spot error after", &per_spot_error(freqs, reg, &curve));
        assert!(
            reg.rms_error_db(&curve) < reg.rms_error_db(&zero),
            "{}: no improvement against the house curve",
            reg.name
        );
        let n = reg.deviation_db.len() as f64;
        let mean_dev: Vec<f64> = (0..freqs.len())
            .map(|i| reg.deviation_db.iter().map(|d| d[i]).sum::<f64>() / n)
            .collect();
        let dev = band_means(freqs, reg, &mean_dev);
        let cor = band_means(freqs, reg, &curve);
        row("measured minus target", &dev);
        row("correction", &cor);
        let (lo, hi) = curve
            .iter()
            .zip(&reg.in_range)
            .filter(|(_, r)| **r)
            .fold((f64::MAX, f64::MIN), |(lo, hi), (c, _)| {
                (lo.min(*c), hi.max(*c))
            });
        println!("correction spread in range: {lo:.2} .. {hi:.2} dB");
        for (name, a, b) in [
            ("<200 Hz", 0.0, 200.0),
            ("200 Hz-2 kHz", 200.0, 2_000.0),
            ("2-8 kHz", 2_000.0, 8_000.0),
            (">8 kHz", 8_000.0, f64::MAX),
        ] {
            let (lo, hi) = curve
                .iter()
                .zip(freqs)
                .zip(&reg.in_range)
                .filter(|((_, f), r)| **r && **f >= a && **f < b)
                .fold((f64::MAX, f64::MIN), |(lo, hi), ((c, _), _)| {
                    (lo.min(*c), hi.max(*c))
                });
            if lo <= hi {
                println!("  {name:>13}: biggest cut {lo:.2} dB, biggest boost {hi:.2} dB");
            } else {
                println!("  {name:>13}: outside the correction range");
            }
        }
        // Per grid point detail for gate analysis: FLATFIELD_OWNER_DUMP=<file prefix>.
        if let Ok(prefix) = std::env::var("FLATFIELD_OWNER_DUMP") {
            use std::fmt::Write as _;
            let mut out =
                String::from("hz\tspots_dev...\tmean_dev\tweight\tmin_db\tmax_db\tcorr\tideal\n");
            for i in 0..freqs.len() {
                if !reg.in_range[i] {
                    continue;
                }
                let spots: Vec<String> = reg
                    .deviation_db
                    .iter()
                    .map(|d| format!("{:.2}", d[i]))
                    .collect();
                let _ = writeln!(
                    out,
                    "{:.1}\t{}\t{:.2}\t{:.3}\t{:.2}\t{:.2}\t{:.2}\t{:.2}",
                    freqs[i],
                    spots.join("\t"),
                    mean_dev[i],
                    reg.weight[i],
                    reg.min_db[i],
                    reg.max_db[i],
                    curve[i],
                    solved.ideal.curves_db[ci][i]
                );
            }
            std::fs::write(format!("{prefix}-{}.tsv", reg.name), out).unwrap();
        }
        for &f in &[7_500.0, 8_000.0, 9_000.0, 10_000.0] {
            let i = freqs.partition_point(|&g| g < f);
            println!(
                "  {:>6.0} Hz: off target {:6.2} dB (spots {}), correction {:5.2} dB, own limit {:5.2} dB, weight {:.2}",
                freqs[i],
                mean_dev[i],
                reg.deviation_db
                    .iter()
                    .map(|d| format!("{:.2}", d[i]))
                    .collect::<Vec<_>>()
                    .join(" / "),
                curve[i],
                reg.max_db[i],
                reg.weight[i]
            );
        }
        let found = gate(freqs, reg, &curve, &solved.ideal.curves_db[ci]);
        for g in &found.failures {
            println!("FLAG {} {g}", reg.name);
        }
        for g in &found.held_back {
            println!("HELD BACK BY A POSITION-DEPENDENT DIP {} {g}", reg.name);
        }
        for g in &found.held_by_pair {
            println!("HELD BY PAIR {} {g}", reg.name);
        }
        held_by_pair += found.held_by_pair.len();
        gate_failures.extend(
            found
                .failures
                .into_iter()
                .map(|g| format!("{} {g}", reg.name)),
        );
        held_back += found.held_back.len();
    }
    println!(
        "gate: {} point(s) flagged; {held_by_pair} held by pair; {held_back} held back by a position-dependent dip",
        gate_failures.len()
    );

    // The trim levels the louder speaker down to the quieter by what they read.
    let quietest = solved
        .regions
        .iter()
        .fold(f64::MAX, |m, r| m.min(r.anchor_db));
    for (ci, reg) in solved.regions.iter().enumerate() {
        let (trim, want) = (corr.channels[ci].gain_db, quietest - reg.anchor_db);
        println!(
            "{}: trim {trim:.2} dB, the readings call for {want:.2}",
            reg.name
        );
        assert!(
            (trim - want).abs() <= 0.3,
            "{} trim {trim:.2} dB, the readings call for {want:.2}",
            reg.name
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        gate_failures.is_empty(),
        "correction gate: {}",
        gate_failures.join("; ")
    );
}

/// Largest difference allowed between a full format's file and Review's correction, dB.
const SAVED_TOL_DB: f64 = 0.05;

/// Step the app until `done`, or give up after 15 minutes.
fn wait(h: &mut Harness<'_, FlatfieldApp>, what: &str, done: impl Fn(&FlatfieldApp) -> bool) {
    let started = std::time::Instant::now();
    while !done(h.state()) {
        h.step();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(started.elapsed().as_secs() < 900, "{what} did not finish");
    }
    h.step();
}

/// Click the control named `label`; with `button`, only a button of that name.
fn click(h: &mut Harness<'_, FlatfieldApp>, label: &str, button: bool) {
    h.get_all_by_label(label)
        .find(|n| !button || n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no {label}"))
        .click();
    h.step();
    h.step();
}

#[test]
#[ignore = "needs a copy of the owner's session (FLATFIELD_OWNER_SESSION)"]
fn owner_session_export() {
    let path = std::env::var("FLATFIELD_OWNER_SESSION").expect("set FLATFIELD_OWNER_SESSION");
    let dir = std::env::temp_dir().join(format!("flatfield-owner-export-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let kept = std::env::var_os("FLATFIELD_OWNER_EXPORT").map(PathBuf::from);
    let target = kept.clone().unwrap_or_else(|| dir.join("Owner export"));
    assert!(
        std::fs::symlink_metadata(&target).is_err(),
        "{} already exists: refusing to write into it",
        target.display()
    );
    let (sessions, recents) = (
        dir.join("sessions"),
        RecentSessions::at(dir.join("recent.json")),
    );
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, synthetic_laptop_backend(), true);
            a.set_session_store(Some(sessions), Some(recents));
            a
        });
    while h.state().devices_loading() {
        h.step();
    }
    h.state_mut().open_session(&path);
    assert_eq!(h.state().error_message(), None);
    wait(&mut h, "solve", |a| {
        !a.is_solving() && a.solved_review().is_some()
    });
    click(&mut h, "Export", false);
    assert_eq!(h.state().screen(), Screen::Export);
    wait(&mut h, "fitting each app", |a| {
        a.solved_review()
            .is_some_and(|r| a.export_state().is_ready_for(r))
    });
    let ex = h.state_mut().export_state_mut();
    ex.set_parent_folder(target.parent().expect("parent folder"));
    let typed = target
        .file_name()
        .expect("folder name")
        .to_string_lossy()
        .into_owned();
    ex.set_name(&typed);
    // The device every file is named for.
    let device = flatfield_export::device_name(&typed);
    assert_eq!(h.state().export_state().folder(), target);
    h.step();
    click(&mut h, "Save all formats", true);
    assert!(!h.state().export_state().is_asking_to_overwrite());
    wait(&mut h, "save", |a| {
        !a.export_state().is_saving() && a.export_state().last_save_duration().is_some()
    });

    let app = h.state();
    let ex = app.export_state();
    for r in ex.results() {
        if let Err(e) = &r.outcome {
            println!("NOT SAVED {}: {e}", r.profile_id);
        }
    }
    assert!(ex.all_saved_cleanly(), "something was not saved cleanly");
    let solved = app.solved_review().expect("solved");
    let freqs = log_grid_48ppo(20.0, 20_000.0);
    let fs = 48_000.0;
    let curves = [solved.curve()];
    println!(
        "shown curve {}, {} spots in the correction; {}",
        solved.curve().name(),
        solved.spot_count,
        solved.summary_sentence
    );
    let names: Vec<String> = solved
        .primary
        .correction
        .channels
        .iter()
        .map(|c| c.name.clone())
        .collect();
    let review = &solved.primary.correction;
    for (ci, name) in names.iter().enumerate() {
        let r = review.response_db(ci, fs, &freqs);
        // Level change of pink noise (equal power per grid step), 100 Hz-19 kHz.
        let band: Vec<f64> = r
            .iter()
            .zip(&freqs)
            .filter(|(_, f)| **f >= 100.0 && **f <= 19_000.0)
            .map(|(v, _)| 10f64.powf(v / 10.0))
            .collect();
        println!(
            "{name}: preamp {:.2} dB, trim {:.2} dB, peak {:.3} dB, pink-noise level change {:.2} dB",
            review.preamp_db,
            review.channels[ci].gain_db,
            r.iter().copied().fold(f64::MIN, f64::max),
            10.0 * (band.iter().sum::<f64>() / band.len() as f64).log10()
        );
    }
    let mut failures = Vec::new();
    for res in ex.results() {
        let saved = res.outcome.as_ref().expect("saved");
        let profile = ex
            .profiles()
            .iter()
            .find(|p| p.id == res.profile_id)
            .expect("profile");
        let full = matches!(
            profile.format,
            FormatId::Pipewire | FormatId::EqualizerApo | FormatId::Camilladsp
        );
        let mut read = 0;
        for &curve in &curves {
            let mut want = solved
                .for_curve(curve)
                .expect("curve solved")
                .primary
                .correction;
            // Saved at the sound's output gain for this app, in place of the preamp.
            if let Some((_, gain)) = saved
                .output_gains_db
                .iter()
                .find(|(c, _)| c == curve.name())
            {
                println!(
                    "OUTPUT GAIN {} / {}: {gain:+.2} dB (the solver's preamp was {:+.2} dB)",
                    profile.id,
                    curve.name(),
                    want.preamp_db
                );
                want.preamp_db = *gain;
            }
            // The file names this app gives this curve.
            let name = flatfield_export::export_name(&device, curve.name());
            let probe = dir.join("names").join(&profile.id).join(curve.file_stem());
            let mine: Vec<PathBuf> = export_named(&want, profile, &probe, Some(&name))
                .map(|w| {
                    w.iter()
                        .map(|f| res.dir.join(Path::new(f.file_name().expect("file name"))))
                        .collect()
                })
                .unwrap_or_else(|_| {
                    // Fewer filters than Review's bank: the names of an empty one.
                    let mut empty = want.clone();
                    empty.shared.clear();
                    empty.channels.iter_mut().for_each(|c| c.filters.clear());
                    export_named(&empty, profile, &probe, Some(&name))
                        .expect("file names")
                        .iter()
                        .map(|f| res.dir.join(Path::new(f.file_name().expect("file name"))))
                        .collect()
                });
            for f in &mine {
                assert!(saved.written_files.contains(f), "missing {}", f.display());
            }
            read += mine.len();
            // Beside them, where the speakers differ, one EQ for both: named as this
            // app names its one-EQ file for the curve.
            let one = one_eq(&want);
            let probe = dir
                .join("one-eq-names")
                .join(&profile.id)
                .join(curve.file_stem());
            let one_files: Vec<PathBuf> = if !flatfield_export::has_one_eq_file(profile.format) {
                Vec::new()
            } else {
                export_one_eq(&one, profile, &probe, Some(&name))
                    .or_else(|_| {
                        // As above: only the names matter here.
                        let mut empty = one.clone();
                        empty.shared.clear();
                        export_one_eq(&empty, profile, &probe, Some(&name))
                    })
                    .expect("one-EQ file names")
                    .iter()
                    .map(|f| res.dir.join(Path::new(f.file_name().expect("file name"))))
                    .filter(|f| saved.written_files.contains(f))
                    .collect()
            };
            if names.len() > 1
                && !is_one_eq(&want)
                && flatfield_export::has_one_eq_file(profile.format)
            {
                assert!(
                    !one_files.is_empty(),
                    "{} / {}: no one-EQ file",
                    profile.id,
                    curve.name()
                );
            }
            for f in &one_files {
                read += 1;
                let got = read_back_response_db(profile, std::slice::from_ref(f), &names, &freqs)
                    .expect("read back one EQ");
                let peak = got.iter().flatten().copied().fold(f64::MIN, f64::max);
                let apart = got
                    .iter()
                    .flat_map(|g| g.iter().zip(&got[0]).map(|(a, b)| (a - b).abs()))
                    .fold(0.0, f64::max);
                println!(
                    "READ BACK {} / {} one EQ: peak {peak:.3} dB, speakers {apart:.3} dB apart",
                    profile.id,
                    curve.name()
                );
                if peak > 0.0 {
                    failures.push(format!(
                        "{} / {} one EQ: +{peak:.3} dB, over full scale",
                        profile.id,
                        curve.name()
                    ));
                }
                if apart > 1e-9 {
                    failures.push(format!(
                        "{} / {} one EQ: speakers differ by {apart:.3} dB",
                        profile.id,
                        curve.name()
                    ));
                }
            }
            // The one EasyEffects preset per sound (the equalizer's, and the convolver
            // files'): a limiter after the correction, nothing added to the level.
            let mut written_hp: Option<f64> = None;
            for f in mine.iter().filter(|f| {
                matches!(profile.format, FormatId::Easyeffects | FormatId::Convolver)
                    && f.extension().is_some_and(|e| e == "json")
            }) {
                let v = flatfield_export::read_limiting(f)
                    .expect("read the preset")
                    .expect("a limiter after the correction");
                println!(
                    "{} / {}: high-pass {:?}, limiter input gain {:+.2} dB",
                    profile.id,
                    curve.name(),
                    v.high_pass_hz,
                    v.input_gain_db
                );
                if app.close_mic_curves().is_empty() {
                    // Owner 2026-12-05: no close-mic data and bass buried in room noise, so
                    // nothing shows the speaker needs protecting: no high-pass.
                    assert!(v.high_pass_hz.is_none(), "high-pass from noise: {v:?}");
                }
                written_hp = written_hp.or(v.high_pass_hz);
                if profile.format == FormatId::Easyeffects {
                    assert_eq!(v.input_gain_db, 0.0, "the preamp is the one knob: {v:?}");
                } else {
                    assert!(v.input_gain_db >= 0.0, "{v:?}");
                }
            }
            if let Some(hp) = written_hp.or_else(|| {
                let lows: Vec<f64> = solved
                    .for_curve(curve)
                    .map(|s| s.regions.iter().map(|r| r.playable_low_hz).collect())
                    .unwrap_or_default();
                (!app.close_mic_curves().is_empty())
                    .then(|| flatfield_export::high_pass_for(&lows))
                    .flatten()
            }) {
                want.shared.extend(flatfield_export::high_pass_specs(hp));
            }
            let got = read_back_response_db(profile, &mine, &names, &freqs).expect("read back");
            let (mut worst, mut at, mut mid, mut peak) = (0.0f64, String::new(), 0.0f64, f64::MIN);
            for (ci, g) in got.iter().enumerate() {
                let w = want.response_db(ci, fs, &freqs);
                for i in 0..freqs.len() {
                    let e = (g[i] - w[i]).abs();
                    if e > worst {
                        worst = e;
                        at = format!("{} at {:.0} Hz", names[ci], freqs[i]);
                    }
                    if freqs[i] >= 50.0 && freqs[i] <= 10_000.0 {
                        mid = mid.max(e);
                    }
                    peak = peak.max(g[i]);
                }
            }
            println!(
                "READ BACK {} / {}: worst {worst:.3} dB ({at}), 50 Hz-10 kHz {mid:.3} dB, peak {peak:.3} dB",
                profile.id,
                curve.name()
            );
            if full && worst > SAVED_TOL_DB {
                failures.push(format!(
                    "{} / {}: {worst:.3} dB from Review's correction",
                    profile.id,
                    curve.name()
                ));
            }
            if profile.format == FormatId::Easyeffects {
                // EasyEffects optimizes for its own APO (DR) f32 engine rather than holding
                // PipeWire's exact bank, so check Laptop matches Review within 0.5 dB
                // (never dropping bands by 3-4 dB) and every curve stays within 1.0 dB.
                let tol = if curve.name() == "Laptop" { 0.5 } else { 1.0 };
                if worst > tol {
                    failures.push(format!(
                        "{} / {}: {worst:.3} dB from Review's correction (limit {tol:.2} dB)",
                        profile.id,
                        curve.name()
                    ));
                }
                // The peak above is the preset's response before its limiter; what plays
                // is after it: each test program's true peak there, at the written gain.
                let s = solved.for_curve(curve).expect("curve solved");
                let speaker = flatfield_app::export_step::measured_speaker(&s.freqs, &s.regions)
                    .expect("measured spots");
                let corr = flatfield_dsp::correction::Correction {
                    preamp_db: 0.0,
                    ..ex.realization(&profile.id)
                        .expect("realized")
                        .correction
                        .clone()
                };
                let fq = flatfield_dsp::response::log_grid(10.0, 21_600.0, 48);
                let eq = flatfield_dsp::volume::Eq {
                    gain_db: (0..corr.channels.len())
                        .map(|c| corr.response_db(c, 48_000.0, &fq))
                        .collect(),
                    freqs_hz: fq,
                };
                let g = flatfield_dsp::volume::output_gain(
                    &eq,
                    written_hp,
                    &speaker,
                    flatfield_export::LIMITER_THRESHOLD_DB,
                    48_000.0,
                );
                let after = g
                    .programs
                    .iter()
                    .map(|p| p.true_peak_db)
                    .fold(f64::MIN, f64::max);
                let busy = g
                    .programs
                    .iter()
                    .map(|p| p.work.active_share)
                    .fold(0.0, f64::max);
                println!(
                    "AFTER LIMITER {} / {}: gain {:+.2} dB, before the limiter {peak:+.3} dB, \
                     after it {after:+.3} dBTP, limiting at most {:.3}% of samples",
                    profile.id,
                    curve.name(),
                    g.limited_db,
                    100.0 * busy
                );
                if after > 0.0 {
                    failures.push(format!(
                        "{} / {}: {after:+.3} dBTP after the limiter",
                        profile.id,
                        curve.name()
                    ));
                }
            }
            if !flatfield_export::has_limiter(profile.format) && peak > 0.0 {
                failures.push(format!(
                    "{} / {}: +{peak:.3} dB, over full scale",
                    profile.id,
                    curve.name()
                ));
            }
        }
        assert_eq!(
            read,
            saved.written_files.len(),
            "{}: unread files",
            profile.id
        );
    }
    println!("saved to {}", target.display());
    let _ = std::fs::remove_dir_all(&dir);
    assert!(failures.is_empty(), "{}", failures.join("; "));
}

/// The owner's session's output gain per sound, as a report (a smoke run: the session is
/// not a reference, nothing is asserted on its numbers): the gain with and without the
/// limiter, what stops it, ΔV through the measured speakers, and the limiter's work and
/// true peak per test program.
#[test]
#[ignore = "needs a copy of the owner's session (FLATFIELD_OWNER_SESSION)"]
fn owner_session_volume() {
    let path = std::env::var("FLATFIELD_OWNER_SESSION").expect("set FLATFIELD_OWNER_SESSION");
    let dir = std::env::temp_dir().join(format!("flatfield-owner-volume-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (sessions, recents) = (
        dir.join("sessions"),
        RecentSessions::at(dir.join("recent.json")),
    );
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, synthetic_laptop_backend(), true);
            a.set_session_store(Some(sessions), Some(recents));
            a
        });
    while h.state().devices_loading() {
        h.step();
    }
    h.state_mut().open_session(&path);
    assert_eq!(h.state().error_message(), None);
    wait(&mut h, "solve", |a| {
        !a.is_solving() && a.solved_review().is_some()
    });
    let solved = h.state().solved_review().expect("solved");
    for curve in [solved.curve()] {
        let Some(s) = solved.for_curve(curve) else {
            continue;
        };
        let correction = &s.primary.correction;
        let speaker = flatfield_app::export_step::measured_speaker(&s.freqs, &s.regions)
            .expect("measured spots");
        let t0 = std::time::Instant::now();
        let g = flatfield_export::output_gain(correction, &[], Some(&speaker));
        let took = t0.elapsed().as_secs_f64();
        println!(
            "VOLUME {}: {} spots; solver's preamp {:.2} dB; output gain {:+.2} dB with the \
             limiter (stopped by {}), {:+.2} dB without; ΔV {:+.2} LU (per speaker {:.2?}) / \
             {:+.2} LU; computed in {took:.2} s",
            curve.name(),
            s.spot_count,
            correction.preamp_db,
            g.limited_db,
            g.limited_by,
            g.unlimited_db,
            g.delta_v.sound_lu,
            g.delta_v.per_speaker_lu,
            g.unlimited_delta_v.sound_lu
        );
        for p in &g.programs {
            println!(
                "    {}: limited {:.3}% of samples, at most {:.2} dB, out {:+.2} dBTP, ΔV \
                 {:+.2} LU | no limiter: {:+.2} dBTP, ΔV {:+.2} LU",
                p.work.signal,
                100.0 * p.work.active_share,
                p.work.max_reduction_db,
                p.true_peak_db,
                p.delta_v.sound_lu,
                p.unlimited_true_peak_db,
                p.unlimited_delta_v.sound_lu
            );
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
