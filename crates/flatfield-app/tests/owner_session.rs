//! A real recorded laptop session, reopened and solved through the app's own path
//! (`FlatfieldApp::open_session` → Review's solve), checked against what the raw
//! recordings hold.
//!
//! The session (`2026-12-03 16-10 Laptop`) was recorded with 0.62–0.66 s of sound-server
//! latency. The timing search stopped at 0.5 s then, locked onto noise, and the solve
//! came out with a −3.75 dB Right trim from mid-band readings near −60 dB. Read at the
//! real arrival the mid band is about −28 dB (Left) / −27 dB (Right) and the trim
//! −1.2 dB.
//!
//! The recording is the owner's and is never committed:
//! `FLATFIELD_OWNER_SESSION=<a copy of the .flatfield> cargo test -p flatfield-app
//! --test owner_session -- --ignored --nocapture`.

use egui::Vec2;
use egui_kittest::Harness;
use flatfield_app::{FlatfieldApp, RecentSessions, synthetic_laptop_backend};
use flatfield_dsp::target::{ChannelRegion, MID_BAND_HZ};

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

    // Mid-band level each spot's recordings hold, per speaker (before calibration,
    // which moves this band by under 0.1 dB).
    let expect_mid = [("Left", -28.0), ("Right", -27.0)];
    let mut used = 0;
    for i in 0..app.spot_count() {
        let Some(m) = app.spot_measurement(i) else {
            println!("spot {}: no usable sweeps", i + 1);
            continue;
        };
        for (label, want) in expect_mid {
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
            println!("spot {} {label}: mid-band {mid:.2} dB", i + 1);
            assert!(
                (mid - want).abs() <= 1.5,
                "spot {} {label}: mid-band {mid:.2} dB, expected about {want}",
                i + 1
            );
        }
    }
    assert!(used >= 4, "both speakers at both ear spots: {used} curves");

    let corr = &solved.primary.correction;
    println!(
        "{:>22} {}",
        "band Hz",
        BANDS.map(|b| format!("{b:6.0}")).join(" ")
    );
    for (ci, reg) in solved.regions.iter().enumerate() {
        let trim = corr.channels[ci].gain_db;
        let off = corr.preamp_db + trim;
        let curve: Vec<f64> = corr
            .response_db(ci, fs, freqs)
            .iter()
            .map(|x| x - off)
            .collect();
        let zero = vec![0.0; freqs.len()];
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
                String::from("hz\tspots_dev...\tmean_dev\tweight\tmin_db\tmax_db\tcorr\n");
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
                    "{:.1}\t{}\t{:.2}\t{:.3}\t{:.2}\t{:.2}\t{:.2}",
                    freqs[i],
                    spots.join("\t"),
                    mean_dev[i],
                    reg.weight[i],
                    reg.min_db[i],
                    reg.max_db[i],
                    curve[i]
                );
            }
            std::fs::write(format!("{prefix}-{}.tsv", reg.name), out).unwrap();
        }
        for (b, (d, c)) in dev.iter().zip(&cor).enumerate() {
            if d.abs() > 3.0 && c.abs() < 1.0 {
                println!(
                    "FLAG {} {:.0} Hz band: {d:.2} dB off target, correction {c:.2} dB",
                    reg.name, BANDS[b]
                );
            }
        }
    }

    let right = solved
        .regions
        .iter()
        .position(|r| r.name == "Right")
        .expect("Right channel");
    let trim = corr.channels[right].gain_db;
    assert!(
        (trim - -1.21).abs() <= 0.3,
        "Right trim {trim:.2} dB, expected about -1.21"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
