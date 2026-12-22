//! Item 2.4 replay: every take of the owner's recorded sessions, in the order played,
//! through the sweep guard, as the Measure loop would have checked it. Zero false stops.
//!
//! The sessions are the owner's and are never committed:
//! `FLATFIELD_OWNER_SESSIONS=<a folder of copies> cargo test -p flatfield-app --test
//! sweep_replay -- --ignored --nocapture`.

use flatfield_app::safe_level::LevelReading;
use flatfield_app::sweep_guard::Guard;
use flatfield_cal::Calibration;
use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::refine::remove;
use flatfield_dsp::sweep::{Sweep, SweepParams};
use flatfield_dsp::timing::{self, RefParams, StimulusPlan, TimingConfig};
use flatfield_session::{CaptureKind, Session};

#[test]
#[ignore = "needs copies of the owner's sessions"]
fn owner_sessions_never_stop() {
    let dir = std::env::var("FLATFIELD_OWNER_SESSIONS").expect("FLATFIELD_OWNER_SESSIONS");
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "flatfield"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty());
    let mut stops = Vec::new();
    for path in paths {
        let s = Session::open(&path).unwrap().session;
        let cal = s.calibration.as_ref().and_then(|c| {
            let f = c.zero_deg.as_ref().or(c.ninety_deg.as_ref())?;
            Calibration::parse_bytes(f.raw_text.as_bytes()).ok()
        });
        let trusted = cal
            .as_ref()
            .and_then(Calibration::sensitivity_dbfs_at_94)
            .is_some();
        let level = s.manifest.level.clone().expect("a Level record");
        let spl = level.measured_spl.expect("a Level reading");
        let reading = LevelReading {
            bands: [250.0, 500.0, 1_000.0, 2_000.0, 4_000.0]
                .map(|f| (f, spl))
                .to_vec(),
            calibrated: trusted,
        };
        let speakers = s.manifest.channel_layout.channels.len().max(1);
        println!(
            "{}: Level {spl:.1} dB at {} dBFS, {} mic, {speakers} speakers, {} history",
            path.file_name().unwrap().to_string_lossy(),
            level.digital_dbfs,
            if trusted {
                "calibrated"
            } else {
                "uncalibrated"
            },
            s.manifest.level_history.len()
        );
        let mut spots: Vec<usize> = s
            .captures
            .iter()
            .filter_map(|c| c.entry.spot_index)
            .collect();
        spots.sort_unstable();
        spots.dedup();
        // Level read the room where the first sweep played (the spot probed).
        let level_spot = s
            .captures
            .iter()
            .filter(|c| c.entry.spot_index.is_some() && c.entry.recorded_at.is_some())
            .min_by_key(|c| c.entry.recorded_at.clone())
            .and_then(|c| c.entry.spot_index);
        for spot in spots {
            let mut takes: Vec<_> = s
                .captures
                .iter()
                .filter(|c| {
                    c.entry.spot_index == Some(spot)
                        && !c.entry.close_mic
                        && matches!(
                            c.entry.kind,
                            CaptureKind::ChannelSweep | CaptureKind::TogetherSweep
                        )
                })
                .collect();
            // As played: round by round (take), each speaker then all together.
            takes.sort_by_key(|c| (c.entry.take, c.entry.kind == CaptureKind::TogetherSweep));
            let mut guard = Guard::new(Some(&reading), cal.as_ref(), level.digital_dbfs, speakers);
            if Some(spot) != level_spot {
                guard = guard.moved();
                println!("  spot {spot}: moved since Level");
            }
            let (mut loudest, mut rise, mut fall) =
                (f64::NEG_INFINITY, f64::NEG_INFINITY, f64::INFINITY);
            for c in takes {
                let Some(stim) = c.entry.stimulus else {
                    continue;
                };
                let sweep = Sweep::new(SweepParams::from(stim.sweep));
                let rp = RefParams::from(stim.timing_ref);
                let plan = StimulusPlan::new(1, 0, 0, &sweep, &rp, stim.tail_s);
                let start = c.entry.playback_start_sample.min(c.samples.len());
                let x: Vec<f64> = c.samples[start..].iter().map(|&v| f64::from(v)).collect();
                let Ok(a) =
                    timing::analyze(&x, &plan, &sweep, &rp.signal(), &TimingConfig::default())
                else {
                    continue;
                };
                // Analysed against the plain sweep at the level played: the correction
                // (and its clip-safety scale) is in the response.
                let raw = match &c.entry.played_through {
                    Some(p) => {
                        let f: Vec<FilterSpec> =
                            p.filters.iter().map(|&x| FilterSpec::from(x)).collect();
                        remove(&a.ir, &f, p.gain_db)
                    }
                    None => a.ir.clone(),
                };
                let label = &c.entry.target_label;
                if c.entry.take == 1 && std::env::var("REPLAY_BANDS").is_ok() {
                    let n = raw.samples.len().next_power_of_two();
                    let sp = flatfield_dsp::fft::rfft(&raw.samples, n);
                    let bin = raw.fs / n as f64;
                    let oct: Vec<String> = [125.0, 250.0, 500.0, 1e3, 2e3, 4e3, 8e3, 16e3]
                        .iter()
                        .map(|fc: &f64| {
                            let (lo, hi) =
                                ((fc / 1.414 / bin) as usize, (fc * 1.414 / bin) as usize);
                            let p = sp[lo..hi].iter().map(|c| c.norm_sqr()).sum::<f64>()
                                / (hi - lo) as f64;
                            format!("{:.1}", 10.0 * p.log10())
                        })
                        .collect();
                    println!(
                        "  BANDS spot {spot} {label} at {:?}: {}",
                        c.entry.recorded_at,
                        oct.join(" ")
                    );
                }
                if c.entry.take == 1 {
                    println!(
                        "  spot {spot} {label} first take: {:?}",
                        guard
                            .clone()
                            .check_irs(label, &a.ir, &raw, stim.effective_level_dbfs)
                    );
                }
                match guard.check_irs(label, &a.ir, &raw, stim.effective_level_dbfs) {
                    Ok(seen) => {
                        loudest = loudest.max(seen.at_ear);
                        rise = rise.max(seen.change_db.unwrap_or(f64::NEG_INFINITY));
                        fall = fall.min(seen.change_db.unwrap_or(f64::INFINITY));
                    }
                    Err((why, seen)) => {
                        println!(
                            "  STOP spot {spot} {label} take {}: {seen:?}: {why:?}",
                            c.entry.take
                        );
                        // A true stop: at this one spot Left, Right and both together all
                        // came in 9 to 11 dB over Level; every other spot is within 3 dB.
                        let turned_up = path.to_string_lossy().contains("2026-12-07 16-19");
                        if !(turned_up && spot == 3) {
                            stops.push((path.clone(), spot, label.clone(), c.entry.take));
                        }
                    }
                }
            }
            println!(
                "  spot {spot}: loudest at the ear {loudest:.1} dB, largest rise {rise:+.1} dB, largest drop {fall:+.1} dB"
            );
        }
    }
    assert!(stops.is_empty(), "false stops: {stops:?}");
}
