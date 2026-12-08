//! The correction must do something: every 1/3-octave band from 240 Hz to 10 kHz that
//! measures more than 3 dB off the house curve is moved at least 1 dB toward it, unless
//! the measurements give a physical reason (below the speaker's low end, or a dip that
//! moves between the spots), and a treble droop is lifted.
//!
//! Owner 2026-12-07 (Framework 13, UMIK-2, three spots, Laptop curve): the correction was
//! one −2.9 dB cut and one +1.0 dB lift per speaker, with the treble 10–20 dB under the
//! curve from 5 kHz left alone. The Level step had ended 1 dB under the output ceiling,
//! and that 1 dB of room to play *louder* had become every band's limit on a *lift*
//! (`decisions.json`: `clean_db: 1.0` in every band).
//!
//! `a_session_saved_with_one_db_of_room_is_still_corrected` runs always, on a made-up
//! speaker with the owner's saved limits. The real recording is never committed:
//! `FLATFIELD_OWNER_SESSION=<a copy of the .flatfield> cargo test -p flatfield-app
//! --test owner_weak -- --ignored --nocapture`.

use egui::Vec2;
use egui_kittest::Harness;
use flatfield_app::review::{SolvedReview, compute_solve};
use flatfield_app::{Decisions, FlatfieldApp, RecentSessions, synthetic_laptop_backend};
use flatfield_dsp::push;
use flatfield_dsp::target::{ChannelMeasurements, grid};
use flatfield_export::{FormatId, export_named, read_back_response_db};

/// A band this far off the curve, dB...
const OFF_DB: f64 = 3.0;
/// ...is moved at least this far toward it, dB.
const MOVE_DB: f64 = 1.0;
/// Mean weight under which a band's dip moves between the spots (the solve leaves it).
const POSITION_WEIGHT: f64 = 0.5;
/// The saved EasyEffects preset, applied to the measured curve, lands this close to
/// Review's after-correction curve in every band, dB.
const PRESET_DB: f64 = 0.5;

struct Band {
    hz: f64,
    /// Measured minus target, mean over the band (the spots' weighted mean), dB.
    off: f64,
    /// The correction's shape (preamp and trim left out), mean over the band, dB.
    corr: f64,
    /// The ideal correction under the same limits, dB.
    ideal: f64,
    /// The boost limit, mean over the band, dB.
    limit: f64,
    weight: f64,
    /// Highest minus lowest spot, mean over the band, dB.
    spots_apart: f64,
    /// Each spot's measured minus target, mean over the band, dB.
    spots: Vec<f64>,
    below_low_end: bool,
}

impl Band {
    fn moved(&self) -> f64 {
        if self.off < 0.0 {
            self.corr
        } else {
            -self.corr
        }
    }
}

/// Speaker `ci`'s correction shape on the solve's grid (preamp and trim left out).
fn shape(s: &SolvedReview, ci: usize) -> Vec<f64> {
    let c = &s.primary.correction;
    let off = c.preamp_db + c.channels[ci].gain_db;
    c.response_db(ci, 48_000.0, &s.freqs)
        .iter()
        .map(|v| v - off)
        .collect()
}

/// Speaker `ci`'s bands from `from` to `to` Hz.
fn bands(s: &SolvedReview, ci: usize, from: f64, to: f64) -> Vec<Band> {
    let r = &s.regions[ci];
    let corr = shape(s, ci);
    let edge = 2f64.powf(1.0 / 6.0);
    push::centres()
        .into_iter()
        .filter(|c| (from..=to).contains(c))
        .filter_map(|hz| {
            let idx: Vec<usize> = (0..s.freqs.len())
                .filter(|&i| r.in_range[i] && s.freqs[i] >= hz / edge && s.freqs[i] < hz * edge)
                .collect();
            if idx.is_empty() {
                return None;
            }
            let mean = |f: &dyn Fn(usize) -> f64| {
                idx.iter().map(|&i| f(i)).sum::<f64>() / idx.len() as f64
            };
            let used = || {
                r.deviation_db
                    .iter()
                    .zip(&r.position_weights)
                    .filter(|(_, w)| **w > 0.0)
            };
            Some(Band {
                hz,
                off: mean(&|i| used().map(|(d, w)| w * d[i]).sum()),
                corr: mean(&|i| corr[i]),
                ideal: mean(&|i| s.ideal.curves_db[ci][i]),
                limit: mean(&|i| r.max_db[i]),
                weight: mean(&|i| r.weight[i]),
                spots_apart: mean(&|i| {
                    let (lo, hi) = used().fold((f64::MAX, f64::MIN), |(lo, hi), (d, _)| {
                        (lo.min(d[i]), hi.max(d[i]))
                    });
                    hi - lo
                }),
                spots: used()
                    .map(|(d, _)| idx.iter().map(|&i| d[i]).sum::<f64>() / idx.len() as f64)
                    .collect(),
                below_low_end: hz <= r.lf_cutoff_hz,
            })
        })
        .collect()
}

/// `x` (dB on the solve's grid) as a running mean over a sixth of an octave.
fn sixth_octave(freqs: &[f64], x: &[f64]) -> Vec<f64> {
    let half = 2f64.powf(1.0 / 12.0);
    freqs
        .iter()
        .map(|&f| {
            let a = freqs.partition_point(|&g| g < f / half);
            let b = freqs.partition_point(|&g| g <= f * half);
            x[a..b].iter().sum::<f64>() / (b - a) as f64
        })
        .collect()
}

/// Print each speaker's table and return the bands that fail the check.
fn check(s: &SolvedReview) -> Vec<String> {
    let mut failures = Vec::new();
    println!("{}", s.summary_sentence);
    for (ci, r) in s.regions.iter().enumerate() {
        let corr = shape(s, ci);
        let inside = || (0..s.freqs.len()).filter(|&i| r.in_range[i]);
        let most = |sign: f64| {
            inside().fold((0.0f64, 0.0), |m, i| {
                if sign * corr[i] > sign * m.0 {
                    (corr[i], s.freqs[i])
                } else {
                    m
                }
            })
        };
        let ((lift, lift_hz), (cut, cut_hz)) = (most(1.0), most(-1.0));
        let sp = &s.speaker_plots[ci];
        println!(
            "== {}: {:.1} dB from target, was {:.1}; largest lift {lift:+.1} dB at {lift_hz:.0} Hz, \
             largest cut {cut:+.1} dB at {cut_hz:.0} Hz; preamp {:.1} dB; low end {:.0} Hz",
            r.name,
            sp.miss_after_db,
            sp.miss_before_db,
            s.primary.correction.preamp_db,
            r.lf_cutoff_hz
        );
        for g in &sp.gaps {
            println!("   note: {g}");
        }
        // The spots' weighted mean off the curve, before and after, a sixth of an octave
        // smoothed.
        let off: Vec<f64> = (0..s.freqs.len())
            .map(|i| {
                r.deviation_db
                    .iter()
                    .zip(&r.position_weights)
                    .map(|(d, w)| w * d[i])
                    .sum()
            })
            .collect();
        let after: Vec<f64> = off.iter().zip(&corr).map(|(d, c)| d + c).collect();
        let (off6, after6) = (sixth_octave(&s.freqs, &off), sixth_octave(&s.freqs, &after));
        println!(
            "     Hz    off  limit   corr  ideal  after  1/6-oct: was  now  weight  apart [each spot off]"
        );
        let (mut within, mut count) = (0, 0);
        for b in bands(s, ci, 240.0, 10_100.0) {
            let k = s.freqs.partition_point(|&g| g < b.hz);
            let checked = b.hz > 300.0 && !b.below_low_end;
            let moved = b.moved();
            let held = b.limit < b.off.abs().min(MOVE_DB) + 0.25 && b.off < 0.0;
            let why = if b.below_low_end {
                Some("below the speaker's low end".to_string())
            } else if b.weight < POSITION_WEIGHT {
                Some(format!(
                    "a narrow feature that moves with the head (weight {:.2})",
                    b.weight
                ))
            } else if held {
                Some(format!("its lift limit here is {:.1} dB", b.limit))
            } else {
                None
            };
            let mut verdict = String::new();
            if checked {
                count += 1;
                within += usize::from(after6[k].abs() <= 1.0);
                // More than 1 dB off: moved toward the curve; more than 3 dB: by 1 dB.
                let short =
                    (b.off.abs() > 1.0 && moved < 0.1) || (b.off.abs() > OFF_DB && moved < MOVE_DB);
                match (short, &why) {
                    (false, _) => {}
                    (true, Some(why)) => verdict = format!("  LEFT: {why}"),
                    (true, None) => {
                        failures.push(format!(
                            "{} {:.0} Hz: {:.1} dB off, moved {moved:.1} dB (limit {:.1} dB)",
                            r.name, b.hz, b.off, b.limit
                        ));
                        verdict = "  FAIL".to_string();
                    }
                }
                if after6[k].abs() > 1.0 && verdict.is_empty() {
                    verdict = match &why {
                        Some(why) => format!("  over 1 dB: {why}"),
                        None if b.limit < -b.off - 0.5 => {
                            format!("  over 1 dB: its lift limit here is {:.1} dB", b.limit)
                        }
                        None => "  over 1 dB: the filters do not follow it closer".to_string(),
                    };
                }
            }
            // Whatever the reason a band is left, it is never pushed further from the
            // curve.
            if b.off.abs() > 1.0 && moved < -0.3 {
                failures.push(format!(
                    "{} {:.0} Hz: {:.1} dB off and moved {:.1} dB further away",
                    r.name, b.hz, b.off, -moved
                ));
                verdict.push_str("  FAIL: pushed away");
            }
            // The treble: what is short from 5 kHz up gets at least half the lift the
            // ideal under the same limits gives it.
            if b.hz > 4_900.0 && b.off < -OFF_DB && b.corr < 0.5 * b.ideal {
                failures.push(format!(
                    "{} {:.0} Hz: treble {:.1} dB short, lifted {:.1} dB; the ideal under the \
                     same limits lifts {:.1} dB",
                    r.name, b.hz, -b.off, b.corr, b.ideal
                ));
            }
            println!(
                "{:7.0} {:6.1} {:6.1} {:6.1} {:6.1} {:6.1} {:12.1} {:4.1} {:7.2} {:6.1} [{}]{verdict}",
                b.hz,
                b.off,
                b.limit,
                b.corr,
                b.ideal,
                b.off + b.corr,
                off6[k],
                after6[k],
                b.weight,
                b.spots_apart,
                b.spots
                    .iter()
                    .map(|x| format!("{x:.1}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
        }
        let span: Vec<usize> = inside()
            .filter(|&i| s.freqs[i] >= 300.0 && s.freqs[i] > r.lf_cutoff_hz)
            .collect();
        let rms = |x: &[f64]| {
            (span.iter().map(|&i| x[i] * x[i]).sum::<f64>() / span.len().max(1) as f64).sqrt()
        };
        let mean =
            |x: &[f64]| span.iter().map(|&i| x[i].abs()).sum::<f64>() / span.len().max(1) as f64;
        println!(
            "   {within} of {count} bands 315 Hz-10 kHz within 1 dB of the curve (1/6 octave); \
             300 Hz to the top of the corrected range: average error {:.2} -> {:.2} dB, RMS \
             {:.2} -> {:.2} dB",
            mean(&off6),
            mean(&after6),
            rms(&off6),
            rms(&after6)
        );
        for f in s.primary.correction.filters_for(ci) {
            if f.gain_db().abs() >= 1.0 {
                println!("   filter {f:?}");
            }
        }
    }
    failures
}

/// 1/6-octave band centres above `lo` up to `hi`, Hz.
fn sixth_centres(lo: f64, hi: f64) -> Vec<f64> {
    (-40..=30)
        .map(|k| 1000.0 * 2f64.powf(f64::from(k) / 6.0))
        .filter(|f| *f > lo && *f <= hi)
        .collect()
}

/// One speaker's repeated sweeps: per spot and correction state, each take's response
/// on the solve's grid, dB.
type Takes = Vec<Vec<Vec<f64>>>;

/// Each speaker's stored sweeps grouped so that only like is compared with like: the
/// same spot and the same played correction; close-mic and spoiled takes left out.
fn repeated_takes(
    captures: &[flatfield_session::SessionCapture],
) -> std::collections::BTreeMap<String, Takes> {
    use flatfield_dsp::sweep::{Sweep, SweepParams};
    use flatfield_dsp::timing::{self, RefParams, StimulusPlan, TimingConfig};
    let mut takes: std::collections::BTreeMap<(String, Option<usize>, String), Vec<Vec<f64>>> =
        std::collections::BTreeMap::new();
    for cap in captures {
        let e = &cap.entry;
        if e.kind != flatfield_session::CaptureKind::ChannelSweep || e.close_mic || e.spoiled {
            continue;
        }
        let Some(stim) = e.stimulus else {
            continue;
        };
        let sweep = Sweep::new(SweepParams::from(stim.sweep));
        let rp = RefParams::from(stim.timing_ref);
        let plan = StimulusPlan::new(1, 0, 0, &sweep, &rp, stim.tail_s);
        let start = e.playback_start_sample.min(cap.samples.len());
        let x: Vec<f64> = cap.samples[start..].iter().map(|&v| f64::from(v)).collect();
        let Ok(a) = timing::analyze(&x, &plan, &sweep, &rp.signal(), &TimingConfig::default())
        else {
            continue;
        };
        let db =
            flatfield_dsp::target::position_db(&a.ir, &flatfield_dsp::fdw::FdwParams::default());
        let state = format!("{:?}", e.played_through);
        takes
            .entry((e.target_label.clone(), e.spot_index, state))
            .or_default()
            .push(db);
    }
    let mut per: std::collections::BTreeMap<String, Takes> = std::collections::BTreeMap::new();
    for ((label, spot, state), t) in takes {
        println!(
            "{label} spot {spot:?}: {} takes through {}",
            t.len(),
            if state == "None" {
                "no correction"
            } else {
                "a correction"
            }
        );
        if t.len() >= 2 {
            per.entry(label).or_default().push(t);
        }
    }
    per
}

/// The repeatability of the band over grid points `idx`: per group of like takes, the
/// highest minus the lowest of the takes' band means; the median over the groups, and
/// each group's value.
fn band_repeat(groups: &Takes, idx: &[usize]) -> (f64, Vec<f64>) {
    let mut spreads: Vec<f64> = groups
        .iter()
        .map(|takes| {
            let means = takes
                .iter()
                .map(|t| idx.iter().map(|&i| t[i]).sum::<f64>() / idx.len() as f64);
            let (lo, hi) = means.fold((f64::MAX, f64::MIN), |(lo, hi), m| (lo.min(m), hi.max(m)));
            hi - lo
        })
        .collect();
    let each = spreads.clone();
    spreads.sort_by(f64::total_cmp);
    (spreads.get(spreads.len() / 2).copied().unwrap_or(0.0), each)
}

/// A band is on the curve within this, dB, or within its measured repeatability if that
/// is larger.
const WITHIN_DB: f64 = 0.5;
/// A band's lift this close under its limit, dB (mean over the band), is at the limit;
/// further under while the band is short of the curve is performance left unused.
const AT_LIMIT_DB: f64 = 0.2;

/// The check (owner 2026-12-07): every 1/6-octave band inside the range the speaker
/// plays ends within [`WITHIN_DB`] (or its repeatability) of the curve, or its lift is at
/// a limit a measurement set, which is printed. Returns the bands that are neither.
fn strict_check(
    s: &SolvedReview,
    repeat: &std::collections::BTreeMap<String, Takes>,
) -> Vec<String> {
    let mut failures = Vec::new();
    let half = 2f64.powf(1.0 / 12.0);
    for (ci, r) in s.regions.iter().enumerate() {
        let corr = shape(s, ci);
        let off: Vec<f64> = (0..s.freqs.len())
            .map(|i| {
                r.deviation_db
                    .iter()
                    .zip(&r.position_weights)
                    .map(|(d, w)| w * d[i])
                    .sum()
            })
            .collect();
        let ideal = &s.ideal.curves_db[ci];
        let rep = repeat.get(&r.name);
        println!(
            "== {}: plays {:.0} Hz to {:.0} Hz (top edge: {} dB under the mid band); preamp {:.2} dB",
            r.name,
            r.lf_cutoff_hz,
            r.hf_cutoff_hz,
            flatfield_dsp::target::OUT_OF_BOUNDS_DB,
            s.primary.correction.preamp_db
        );
        // The low end by the out-of-bounds rule, for comparison with the one in use.
        let level: Vec<f64> = (0..s.freqs.len())
            .map(|i| {
                if r.quiet[i] {
                    r.anchor_db - 100.0
                } else {
                    off[i] + r.target_db[i]
                }
            })
            .collect();
        println!(
            "   low end in use {:.0} Hz; where the output is {} dB under the mid band: {:.0} Hz",
            r.lf_cutoff_hz,
            flatfield_dsp::target::OUT_OF_BOUNDS_DB,
            flatfield_dsp::target::low_end_hz(
                &s.freqs,
                &level,
                r.anchor_db,
                flatfield_dsp::target::OUT_OF_BOUNDS_DB
            )
        );
        println!("     Hz    off repeat    tol   lift  limit  ideal  after ideal-after");
        let (mut worst, mut sq, mut sq_ideal, mut count) = (0.0f64, 0.0, 0.0, 0usize);
        for hz in sixth_centres(r.lf_cutoff_hz, r.hf_cutoff_hz) {
            let idx: Vec<usize> = (0..s.freqs.len())
                .filter(|&i| r.in_range[i] && s.freqs[i] >= hz / half && s.freqs[i] < hz * half)
                .collect();
            if idx.is_empty() {
                continue;
            }
            let mean = |x: &[f64]| idx.iter().map(|&i| x[i]).sum::<f64>() / idx.len() as f64;
            let (off_b, corr_b, ideal_b) = (mean(&off), mean(&corr), mean(ideal));
            let after = off_b + corr_b;
            let (rep_b, rep_each) = rep.map_or((0.0, Vec::new()), |g| band_repeat(g, &idx));
            let tol = WITHIN_DB.max(rep_b);
            let limit = mean(&r.max_db);
            let floor = idx.iter().map(|&i| r.min_db[i]).fold(f64::MIN, f64::max);
            let lift = corr_b;
            let cut = idx.iter().map(|&i| corr[i]).fold(f64::MAX, f64::min);
            let weight = mean(&r.weight);
            let guard = flatfield_dsp::target::EXCURSION_DB_PER_OCT
                * ((hz / half) / r.lf_cutoff_hz).log2().max(0.0);
            let verdict = if after.abs() <= tol {
                String::new()
            } else if after < 0.0 && lift >= limit - AT_LIMIT_DB {
                let why = if limit >= guard - 0.5 {
                    "the excursion guard".to_string()
                } else if weight < 0.95 {
                    format!("a narrow feature the spots disagree on (weight {weight:.2})")
                } else if limit >= push::CEILING_DB - 0.1 {
                    "the +12 dB ceiling".to_string()
                } else {
                    "its proven drive limit".to_string()
                };
                format!("  at its lift limit {limit:.1} dB: {why}")
            } else if after > 0.0 && cut <= floor + AT_LIMIT_DB {
                format!("  at its cut limit {floor:.1} dB")
            } else {
                failures.push(format!(
                    "{} {hz:.0} Hz: {after:+.2} dB from the curve (allowed {tol:.2}); lift \
                     {lift:.1} dB of a limit of {limit:.1} dB, ideal {ideal_b:.1} dB",
                    r.name
                ));
                "  MISS: short of its limit".to_string()
            };
            let verdict = if rep_b > 1.5 {
                let each: Vec<String> = rep_each.iter().map(|x| format!("{x:.1}")).collect();
                format!("{verdict}  [takes apart per spot: {}]", each.join(" "))
            } else {
                verdict
            };
            worst = worst.max(after.abs());
            sq += after * after;
            sq_ideal += (off_b + ideal_b).powi(2);
            count += 1;
            println!(
                "{hz:7.0} {off_b:6.1} {rep_b:6.2} {tol:6.2} {corr_b:6.1} {limit:6.1} {ideal_b:6.1} \
                 {after:6.2} {:6.2}{verdict}",
                off_b + ideal_b
            );
        }
        let sp = &s.speaker_plots[ci];
        println!(
            "   {} bands: worst {worst:.2} dB, RMSE {:.2} dB (the ideal: {:.2} dB); Review's \
             number: {:.2} dB from target, was {:.2}",
            count,
            (sq / count.max(1) as f64).sqrt(),
            (sq_ideal / count.max(1) as f64).sqrt(),
            sp.miss_after_db,
            sp.miss_before_db
        );
    }
    failures
}

/// The EasyEffects preset as saved for `s`, read back and applied to each speaker's
/// measured curve, against Review's after-correction curve: the worst band, dB.
fn preset_vs_review(s: &SolvedReview, dir: &std::path::Path) -> f64 {
    let profile = flatfield_export::list_profiles()
        .unwrap_or_else(|_| flatfield_export::builtin_profiles())
        .into_iter()
        .find(|p| p.format == FormatId::Easyeffects)
        .expect("an EasyEffects profile");
    let c = &s.primary.correction;
    std::fs::create_dir_all(dir).unwrap();
    let files = export_named(c, &profile, dir, Some(s.curve().name())).expect("export");
    let exact: Vec<_> = files
        .iter()
        .filter(|f| f.extension().is_some_and(|e| e == "json"))
        .cloned()
        .collect();
    println!(
        "EasyEffects preset: {}",
        exact
            .iter()
            .map(|f| f.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    let lim_gain_db = if flatfield_export::has_limiter(profile.format) {
        let lim = flatfield_export::read_limiting(&exact[0])
            .ok()
            .flatten()
            .expect("EasyEffects preset must carry a limiter");
        lim.input_gain_db
    } else {
        0.0
    };
    let names: Vec<String> = c.channels.iter().map(|x| x.name.clone()).collect();
    let got = read_back_response_db(&profile, &exact, &names, &s.freqs).expect("read back");
    let edge = 2f64.powf(1.0 / 6.0);
    let mut worst = 0.0f64;
    for (ci, sp) in s.speaker_plots.iter().enumerate() {
        let off = c.preamp_db + lim_gain_db + c.channels[ci].gain_db;
        let peak = got[ci].iter().copied().fold(f64::MIN, f64::max);
        if !flatfield_export::has_limiter(profile.format) {
            assert!(peak <= 0.0, "{}: preset peaks at {peak:+.2} dB", sp.name);
        }
        // The lines start where the sweep did, this far up the grid.
        let skip = s.freqs.len() - sp.predicted_curve.len();
        let mut speaker = 0.0f64;
        for hz in push::centres() {
            let d: Vec<f64> = (skip..s.freqs.len())
                .filter(|&i| s.freqs[i] >= hz / edge && s.freqs[i] < hz * edge)
                .map(|i| {
                    let measured = sp.overall_measured[i - skip].y;
                    measured + got[ci][i] - off - sp.predicted_curve[i - skip].y
                })
                .filter(|d| d.is_finite())
                .collect();
            if !d.is_empty() {
                speaker = speaker.max((d.iter().sum::<f64>() / d.len() as f64).abs());
            }
        }
        println!(
            "{}: saved preset applied to the measured curve is within {speaker:.3} dB of Review's \
             after curve in every band (preset peak {peak:+.2} dB)",
            sp.name
        );
        worst = worst.max(speaker);
    }
    worst
}

#[test]
#[ignore = "needs a copy of the owner's session (FLATFIELD_OWNER_SESSION)"]
fn owner_session_is_corrected_where_it_is_off() {
    let path = std::env::var("FLATFIELD_OWNER_SESSION").expect("set FLATFIELD_OWNER_SESSION");
    let dir = std::env::temp_dir().join(format!("flatfield-owner-weak-{}", std::process::id()));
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
    let s = h.state().solved_review().expect("solved").clone();
    // What the stored sweeps themselves measured of distortion: per band, the boost at
    // which it would reach the limit (12: none measurable above the noise).
    let opened = flatfield_session::Session::open(&path).expect("open");
    for p in flatfield_app::review::predict_proven(&opened.session.captures) {
        let held: Vec<String> = p
            .bands
            .iter()
            .filter(|b| (240.0..=10_100.0).contains(&b.hz) && b.clean_db < push::CEILING_DB)
            .map(|b| format!("{:.0} Hz: {:.1} dB", b.hz, b.clean_db))
            .collect();
        println!(
            "{}: bands 240 Hz-10 kHz where the stored sweeps measured distortion that would \
             reach the limit under +12 dB: {}",
            p.label,
            if held.is_empty() {
                "none".to_string()
            } else {
                held.join(", ")
            }
        );
    }
    check(&s);
    let failures = strict_check(&s, &repeated_takes(&opened.session.captures));
    let preset = preset_vs_review(&s, &dir.join("preset"));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        failures.is_empty(),
        "bands neither on the curve nor at a measured limit:\n{}",
        failures.join("\n")
    );
    assert!(
        preset <= PRESET_DB,
        "saved preset {preset:.2} dB from Review"
    );
}

/// A small speaker on the solve's grid: level with the curve through the mids, falling
/// away above 4 kHz to 14 dB short at 10 kHz, the same at every spot.
fn drooping_speaker(name: &str) -> ChannelMeasurements {
    let freqs = grid();
    let target = Decisions::default().to_target();
    let curve: Vec<f64> = freqs
        .iter()
        .map(|&f| {
            let droop = if f > 4_000.0 {
                -14.0 * (f / 4_000.0).log2() / (10_000.0f64 / 4_000.0).log2()
            } else {
                0.0
            };
            let bass = if f < 200.0 {
                -24.0 * (200.0 / f).log2()
            } else {
                0.0
            };
            -30.0 + target.shape_db(f) + droop + bass
        })
        .collect();
    ChannelMeasurements {
        name: name.to_string(),
        positions: vec![curve.clone(), curve],
        weights: vec![1.0, 1.0],
    }
}

/// The owner's saved limits of 2026-12-07: every band "clean to +1.0 dB", written when
/// the Level step left 1 dB of room under the output ceiling.
fn one_db_of_room() -> Decisions {
    let bands: Vec<String> = push::centres()
        .into_iter()
        .map(|hz| format!(r#"{{"hz":{hz},"clean_db":1.0,"bad_db":null,"why":"open"}}"#))
        .collect();
    let speakers: Vec<String> = ["Left", "Right"]
        .iter()
        .map(|l| format!(r#"{{"label":"{l}","bands":[{}]}}"#, bands.join(",")))
        .collect();
    serde_json::from_str(&format!(
        r#"{{"target":"laptop","bass_db":0.0,"treble_tilt_db_per_oct":0.0,"max_boost_db":12.0,
            "correct_up_to_hz":10000.0,"channel_mode":"linked","proven":[{}]}}"#,
        speakers.join(",")
    ))
    .expect("decisions")
}

#[test]
fn a_session_saved_with_one_db_of_room_is_still_corrected() {
    let channels = [drooping_speaker("Left"), drooping_speaker("Right")];
    let s = compute_solve(&one_db_of_room(), &channels);
    let failures = check(&s);
    let dir = std::env::temp_dir().join(format!("flatfield-weak-fixture-{}", std::process::id()));
    let preset = preset_vs_review(&s, &dir);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(failures.is_empty(), "left alone:\n{}", failures.join("\n"));
    assert!(
        preset <= PRESET_DB,
        "saved preset {preset:.2} dB from Review"
    );
    // The same speaker with nothing saved at all gets the same correction: neither is
    // held under the +12 dB a lift may reach by a number no measurement gave.
    let fresh = compute_solve(&Decisions::default(), &channels);
    for ci in 0..2 {
        let (a, b) = (shape(&s, ci), shape(&fresh, ci));
        let apart = a
            .iter()
            .zip(&b)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0, f64::max);
        assert!(apart < 0.01, "saved and fresh differ by {apart:.2} dB");
        let lift = a.iter().copied().fold(0.0, f64::max);
        assert!(lift > 9.0, "largest lift only {lift:.1} dB");
    }
}
