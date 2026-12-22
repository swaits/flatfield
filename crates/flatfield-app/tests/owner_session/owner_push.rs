//! The measure loop's per-band limits on the owner's recorded laptop session, as a
//! PREDICTION: a stored session cannot play new sweeps, so each band's limit is
//! predicted from the distortion its stored sweeps measured
//! (`review::predict_proven`). Before/after error vs the house curve per speaker and
//! spot, fitted on all spots, and with each spot held out of the fit in turn.
//!
//! `FLATFIELD_OWNER_SESSION=<a scratch copy of the .flatfield> cargo test -p flatfield-app
//! --test owner_session owner_push:: -- --ignored --nocapture`. The recording is never committed.

use flatfield_app::review::{
    ProvenSpeaker, build_channel_measurements, compute_solve_until, predict_proven, swept_from_hz,
};
use flatfield_app::{Decisions, SpotMeasurement};
use flatfield_dsp::target::ChannelRegion;
use flatfield_session::Session;

/// Each spot's distance from the curve with the correction, per grid point.
fn per_spot(r: &ChannelRegion, corr: &[f64]) -> Vec<Vec<f64>> {
    r.deviation_db
        .iter()
        .map(|d| d.iter().zip(corr).map(|(a, b)| a + b).collect())
        .collect()
}

struct Row {
    label: String,
    low_end: f64,
    freqs: Vec<f64>,
    in_range: Vec<bool>,
    spots: Vec<Vec<f64>>,
}

impl Row {
    /// Plain RMS per spot from `low` Hz over the corrected range (10 kHz; broad above).
    fn from(&self, low: f64) -> Vec<f64> {
        self.spots
            .iter()
            .map(|d| {
                let (mut s, mut n) = (0.0, 0.0);
                for ((&f, &inside), &x) in self.freqs.iter().zip(&self.in_range).zip(d) {
                    if inside && f > low {
                        s += x * x;
                        n += 1.0;
                    }
                }
                (s / n).sqrt()
            })
            .collect()
    }
}

fn solve(
    spots: &[Option<SpotMeasurement>],
    weights: &[f64],
    proven: &[ProvenSpeaker],
) -> (Vec<Row>, f64) {
    let decisions = Decisions {
        proven: proven.to_vec(),
        swept_from_hz: swept_from_hz(spots),
        ..Decisions::default()
    };
    let channels = build_channel_measurements(spots, weights, None);
    let s = compute_solve_until(&decisions, &channels, &|| false).expect("solve");
    let fs = 48_000.0;
    let rows = s
        .regions
        .iter()
        .enumerate()
        .map(|(ci, r)| {
            let corr: Vec<f64> = {
                let c = &s.primary.correction;
                let full = c.response_db(ci, fs, &s.freqs);
                let off = c.preamp_db + c.channels[ci].gain_db;
                full.iter().map(|v| v - off).collect()
            };
            Row {
                label: r.name.clone(),
                low_end: r.lf_cutoff_hz,
                freqs: s.freqs.clone(),
                in_range: r.in_range.clone(),
                spots: per_spot(r, &corr),
            }
        })
        .collect();
    (rows, -s.primary.correction.preamp_db)
}

fn before(spots: &[Option<SpotMeasurement>], weights: &[f64]) -> Vec<Row> {
    let channels = build_channel_measurements(spots, weights, None);
    let decisions = Decisions {
        swept_from_hz: swept_from_hz(spots),
        ..Decisions::default()
    };
    let s = compute_solve_until(&decisions, &channels, &|| false).expect("solve");
    s.regions
        .iter()
        .map(|r| Row {
            label: r.name.clone(),
            low_end: r.lf_cutoff_hz,
            freqs: s.freqs.clone(),
            in_range: r.in_range.clone(),
            spots: per_spot(r, &vec![0.0; s.freqs.len()]),
        })
        .collect()
}

fn rms(v: &[f64]) -> f64 {
    (v.iter().map(|x| x * x).sum::<f64>() / v.len() as f64).sqrt()
}

#[test]
#[ignore = "needs a copy of the owner's session (FLATFIELD_OWNER_SESSION)"]
fn owner_session_pushed_toward_the_curve() {
    let path = std::env::var("FLATFIELD_OWNER_SESSION").expect("set FLATFIELD_OWNER_SESSION");
    let opened = Session::open(&path).expect("open");
    let caps = &opened.session.captures;
    let n = caps
        .iter()
        .filter_map(|c| c.entry.spot_index)
        .max()
        .unwrap_or(0);
    let spots: Vec<Option<SpotMeasurement>> = (1..=n)
        .map(|i| SpotMeasurement::from_captures(i, caps, None))
        .collect();
    let all = vec![1.0; spots.len()];
    let predicted = predict_proven(caps);
    for p in &predicted {
        let l = p.limits();
        let words: Vec<String> = l
            .bands
            .iter()
            .filter(|b| (60.0..=10_000.0).contains(&b.hz))
            .map(|b| format!("{:.0}:{:.1}", b.hz, b.clean_db))
            .collect();
        println!("PREDICTED limits {} (Hz:dB): {}", p.label, words.join(" "));
    }
    println!(
        "spots with sweeps: {} of {n}",
        spots.iter().flatten().count()
    );

    let b = before(&spots, &all);
    let (fixed, fixed_quiet) = solve(&spots, &all, &[]);
    let (pushed, pushed_quiet) = solve(&spots, &all, &predicted);
    println!(
        "error vs house curve (Laptop), plain RMS per spot, dB, over the same range for all three: from the predicted low end to 10 kHz"
    );
    for ((b, f), p) in b.iter().zip(&fixed).zip(&pushed) {
        let low = p.low_end;
        println!(
            "{}: uncorrected {:.2} (spots {:.2?}) | fixed 6 dB limit {:.2} (spots {:.2?}, its low end {:.0} Hz, {fixed_quiet:.1} dB quieter) | PREDICTED per-band limits {:.2} (spots {:.2?}, low end {:.0} Hz, {pushed_quiet:.1} dB quieter)",
            b.label,
            rms(&b.from(low)),
            b.from(low),
            rms(&f.from(low)),
            f.from(low),
            f.low_end,
            rms(&p.from(low)),
            p.from(low),
            low,
        );
        println!(
            "{}: over the fixed solve's own range (from {:.0} Hz): fixed {:.2}, PREDICTED {:.2}",
            b.label,
            f.low_end,
            rms(&f.from(f.low_end)),
            rms(&p.from(f.low_end))
        );
    }
    // Held out: each spot left out of the fit, measured against the correction fitted on
    // the others.
    for h in 0..spots.len() {
        if spots[h].is_none() {
            continue;
        }
        let mut w = all.clone();
        w[h] = 0.0;
        let (f, _) = solve(&spots, &w, &[]);
        let (p, _) = solve(&spots, &w, &predicted);
        for (f, p) in f.iter().zip(&p) {
            let low = p.low_end;
            // A spot the fit does not weigh at all (the laptop's centre) has no row.
            let (Some(a), Some(b)) = (f.from(low).get(h).copied(), p.from(low).get(h).copied())
            else {
                println!(
                    "held out spot {}: {} not among the fitted spots",
                    h + 1,
                    f.label
                );
                continue;
            };
            println!(
                "held out spot {}: {} fixed {a:.2} dB → PREDICTED per-band {b:.2} dB (from {low:.0} Hz)",
                h + 1,
                f.label,
            );
        }
    }
    for (f, p) in fixed.iter().zip(&pushed) {
        assert!(
            rms(&p.from(f.low_end)) <= rms(&f.from(f.low_end)) + 0.25,
            "{}: per-band limits made the fit worse",
            f.label
        );
    }
}
