//! Fault 50: in the owner's laptop session every centre-spot sweep failed to load on
//! reopen ("capture too short for the plan"). Measured on the real files: the latency
//! there was 0.658 s against 0.629 s at spot 1, so the end timing reference arrived
//! about 400 samples past the 0.6 s the stored file keeps after the plan; the drift
//! could not be measured and the whole take was dropped. Reopening now takes such a
//! sweep's drift from the spot's other takes (same clocks).
//!
//! Here the mic's clock runs +600 ppm fast (past the old 500 ppm end-reference search),
//! two takes keep their end reference and one loses it to a longer latency.

use flatfield_app::SpotMeasurement;
use flatfield_dsp::sim::SimSystem;
use flatfield_dsp::sweep::{Sweep, SweepParams};
use flatfield_dsp::timing::{RefParams, StimulusPlan};
use flatfield_session::{CaptureEntry, SessionCapture, StimulusParams};

const FS: f64 = 48_000.0;
const PRE_ROLL: usize = 12_288;
/// What the owner's files keep after the plan, s.
const KEPT_TAIL_S: f64 = 0.6;

fn take(take: usize, latency_s: f64, drift_ppm: f64) -> SessionCapture {
    let mut sp = SweepParams::laptop(FS);
    sp.amplitude = 0.28;
    let sweep = Sweep::new(sp);
    let mut rp = RefParams::default_at(FS);
    rp.amplitude = 0.28;
    let reference = rp.signal();
    let tail_s = 1.25;
    let plan = StimulusPlan::new(1, 0, 0, &sweep, &rp, tail_s);
    let stim = plan.render(&sweep, &reference).remove(0);
    let mut sys = SimSystem::laptop(FS);
    sys.latency_s = latency_s;
    sys.drift_ppm = drift_ppm;
    sys.snr_db = Some(70.0);
    sys.seed = take as u64;
    let kept = plan.len + (KEPT_TAIL_S * FS) as usize;
    let mut y = sys.run(&stim, kept);
    y.truncate(kept);
    let mut samples = vec![0.0f32; PRE_ROLL];
    samples.extend(y.iter().map(|&v| v as f32));
    let mut entry = CaptureEntry::sweep(
        1,
        "Left",
        vec![0],
        take,
        48_000,
        StimulusParams::standard(sp, rp, tail_s, -11.0, -10.0),
    );
    entry.playback_start_sample = PRE_ROLL;
    SessionCapture::new(entry, samples)
}

#[test]
fn sweep_whose_end_reference_was_cut_off_still_loads() {
    // 0.60 s: the end reference is kept whole. 0.66 s: it arrives past the file's end.
    let caps = vec![
        take(1, 0.60, 600.0),
        take(2, 0.60, 600.0),
        take(3, 0.66, 600.0),
    ];
    let m = SpotMeasurement::from_captures(1, &caps, None).expect("the spot loads");
    let dots = &m.targets[0].dots;
    assert_eq!(dots.len(), 3, "every take loads, the cut one too: {dots:?}");

    // The cut take alone, with its siblings' drift, reads the same speaker.
    let whole = SpotMeasurement::from_captures(1, &caps[..2], None).unwrap();
    let a = &m.curves[0].curve;
    let b = &whole.curves[0].curve;
    let worst = a
        .freqs_hz
        .iter()
        .zip(a.uncalibrated_db.iter().zip(&b.uncalibrated_db))
        .filter(|(f, _)| (300.0..=16_000.0).contains(*f))
        .map(|(_, (x, y))| (x - y).abs())
        .fold(0.0f64, f64::max);
    assert!(
        worst < 0.5,
        "3 takes vs the 2 whole ones: {worst:.2} dB apart"
    );
}

/// Acceptance check for 3.1 (DSP-2) and 3.4 (DSP-8) on copies of the three owner sessions.
/// Set `FLATFIELD_OWNER_SESSIONS_DIR` to a temp directory holding copies of the sessions
/// (never the originals in `~/.local/share/flatfield/sessions`).
#[test]
#[ignore = "needs copies of owner sessions in FLATFIELD_OWNER_SESSIONS_DIR"]
fn owner_sessions_shared_clock_and_plain_before() {
    use flatfield_app::plot::MeasuredCurve;
    use flatfield_app::review::{Decisions, build_channel_measurements, compute_solve};
    use flatfield_audio::spot::TOGETHER_LABEL;
    use flatfield_dsp::biquad::FilterSpec;
    use flatfield_dsp::refine::remove;
    use flatfield_dsp::repeats::{CombineConfig, Verdict, combine_played, played_level_db};
    use flatfield_dsp::timing::{self, TimingConfig};
    use flatfield_session::{CaptureKind, ScenarioKind, Session};

    let dir = std::env::var("FLATFIELD_OWNER_SESSIONS_DIR")
        .expect("set FLATFIELD_OWNER_SESSIONS_DIR to a temp copy dir");
    let mut paths: Vec<_> = std::fs::read_dir(&dir)
        .expect("read dir")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("flatfield"))
        .collect();
    paths.sort();
    assert_eq!(paths.len(), 3, "expected 3 owner sessions in {dir}");

    let at = |c: &MeasuredCurve, f: f64| {
        let i = c
            .freqs_hz
            .iter()
            .enumerate()
            .min_by(|a, b| (a.1 / f).ln().abs().total_cmp(&(b.1 / f).ln().abs()))
            .unwrap()
            .0;
        c.uncalibrated_db[i]
    };

    let mut worst_speaker = 0.0f64;
    let mut worst_all = 0.0f64;
    let mut worst_verify_a = 0.0f64;
    let mut drift_outliers = 0usize;
    let mut total_takes = 0usize;
    for path in &paths {
        let opened = Session::open(path).expect("open session");
        let s = &opened.session;
        let name = path.file_name().unwrap().to_string_lossy();
        println!("=== {name} ===");

        let drifts: Vec<f64> = s
            .captures
            .iter()
            .filter(|c| {
                !c.entry.close_mic
                    && matches!(
                        c.entry.kind,
                        CaptureKind::ChannelSweep | CaptureKind::TogetherSweep
                    )
            })
            .filter_map(|c| {
                let st = c.entry.stimulus?;
                let sw = Sweep::new(SweepParams::from(st.sweep));
                let rp = RefParams::from(st.timing_ref);
                let plan = StimulusPlan::new(1, 0, 0, &sw, &rp, st.tail_s);
                let i0 = c.entry.playback_start_sample.min(c.samples.len());
                let x: Vec<f64> = c.samples[i0..].iter().map(|&v| f64::from(v)).collect();
                timing::estimate_drift(
                    &x,
                    &plan,
                    &rp.signal(),
                    sw.params.fs,
                    &TimingConfig::default(),
                )
                .ok()
            })
            .collect();
        let session_ppm = timing::median_drift(drifts.iter().copied());
        let d_min = drifts.iter().copied().fold(f64::INFINITY, f64::min);
        let d_max = drifts.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let outliers = drifts
            .iter()
            .filter(|&&d| (d - session_ppm).abs() > 2.0)
            .count();
        drift_outliers += outliers;
        total_takes += drifts.len();
        println!(
            "  session median drift = {session_ppm:+.3} ppm (n={}, range [{d_min:+.2}, {d_max:+.2}], >2ppm outliers={outliers})",
            drifts.len()
        );

        // Check every spot via SpotMeasurement::from_captures (reused for DSP-8 check below)
        let mut loaded_spots: Vec<Option<SpotMeasurement>> = Vec::new();
        for spot in 1..=3 {
            let m = SpotMeasurement::from_captures(spot, &s.captures, None)
                .expect("spot loads")
                .for_scenario(ScenarioKind::Laptop, &[], None);
            for sc in &m.curves {
                let mut caps: Vec<_> = s
                    .captures
                    .iter()
                    .filter(|c| {
                        c.entry.spot_index == Some(spot)
                            && c.entry.target_label == sc.label
                            && !c.entry.close_mic
                            && matches!(
                                c.entry.kind,
                                CaptureKind::ChannelSweep | CaptureKind::TogetherSweep
                            )
                    })
                    .collect();
                caps.sort_by_key(|c| c.entry.take);
                let mut single_irs = Vec::new();
                let mut single_levels = Vec::new();
                for c in &caps {
                    let Some(st) = c.entry.stimulus else {
                        continue;
                    };
                    let sw = Sweep::new(SweepParams::from(st.sweep));
                    let rp = RefParams::from(st.timing_ref);
                    let reference = rp.signal();
                    let plan = StimulusPlan::new(1, 0, 0, &sw, &rp, st.tail_s);
                    let i0 = c.entry.playback_start_sample.min(c.samples.len());
                    let x: Vec<f64> = c.samples[i0..].iter().map(|&v| f64::from(v)).collect();
                    let Ok(a) = timing::analyze_with_drift(
                        &x,
                        &plan,
                        &sw,
                        &reference,
                        &TimingConfig::default(),
                        session_ppm,
                    ) else {
                        continue;
                    };
                    let (ir, lv) = match &c.entry.played_through {
                        Some(p) => {
                            let f: Vec<FilterSpec> =
                                p.filters.iter().map(|&z| FilterSpec::from(z)).collect();
                            (
                                remove(&a.ir, &f, p.gain_db),
                                played_level_db(
                                    &f,
                                    p.gain_db,
                                    a.ir.fs,
                                    CombineConfig::default().band_hz,
                                ),
                            )
                        }
                        None => (a.ir, 0.0),
                    };
                    single_irs.push(ir);
                    single_levels.push(lv);
                }
                let comb_self =
                    combine_played(&single_irs, &single_levels, &CombineConfig::default());
                let kept_irs: Vec<&flatfield_dsp::deconv::Ir> = single_irs
                    .iter()
                    .zip(&comb_self.takes)
                    .filter(|(_, r)| r.verdict == Verdict::Kept)
                    .map(|(ir, _)| ir)
                    .collect();
                let kept_curves: Vec<MeasuredCurve> = kept_irs
                    .iter()
                    .map(|ir| MeasuredCurve::from_ir_room_free(ir, None, 20.0))
                    .collect();
                if kept_curves.is_empty() {
                    continue;
                }
                // Noise-subtracted power (dB) and SNR (dB) at frequency f using the exact
                // room-free gate energy and tail noise PSD from `MeasuredCurve::from_ir_room_free`.
                let noise_floor_db = |ir: &flatfield_dsp::deconv::Ir,
                                      curve: &MeasuredCurve,
                                      f: f64|
                 -> Option<f64> {
                    let g = flatfield_dsp::gate::choose(ir);
                    let e = flatfield_dsp::gate::energy(ir, &g);
                    let psd = flatfield_dsp::noise::NoisePsd::of_ir_tail(ir)?;
                    let npow: Vec<f64> = curve.freqs_hz.iter().map(|&hz| psd.at(hz) * e).collect();
                    let sm = flatfield_dsp::smoothing::variable(&curve.freqs_hz, &npow);
                    let i = curve
                        .freqs_hz
                        .iter()
                        .enumerate()
                        .min_by(|a, b| (a.1 / f).ln().abs().total_cmp(&(b.1 / f).ln().abs()))
                        .unwrap()
                        .0;
                    Some(10.0 * sm[i].max(1e-24).log10())
                };
                let sig_only_db = |tot_db: f64, n_db: Option<f64>| -> f64 {
                    let p_tot = 10f64.powf(tot_db / 10.0);
                    let p_n = n_db.map_or(0.0, |d| 10f64.powf(d / 10.0));
                    10.0 * (p_tot - p_n).max(1e-24).log10()
                };
                let mean_at = |f: f64| {
                    kept_curves.iter().map(|c| at(c, f)).sum::<f64>() / kept_curves.len() as f64
                };
                let med_at = |f: f64| {
                    let mut v: Vec<f64> = kept_curves.iter().map(|c| at(c, f)).collect();
                    v.sort_by(f64::total_cmp);
                    let k = v.len();
                    if k % 2 == 1 {
                        v[k / 2]
                    } else {
                        0.5 * (v[k / 2 - 1] + v[k / 2])
                    }
                };
                let comb_ir = sc.ir.as_ref().expect("ir");
                let combined_plain = MeasuredCurve::from_ir_room_free(comb_ir, None, 20.0);
                let diffs: Vec<(f64, f64)> = [5_000.0, 10_000.0, 12_500.0, 16_000.0, 19_000.0]
                    .into_iter()
                    .map(|f| (f, at(&combined_plain, f) - mean_at(f)))
                    .collect();
                let med_diffs: Vec<f64> = [10_000.0, 12_500.0, 16_000.0, 19_000.0]
                    .into_iter()
                    .map(|f| at(&combined_plain, f) - med_at(f))
                    .collect();
                let max_hi = diffs
                    .iter()
                    .filter(|(f, _)| *f >= 10_000.0)
                    .map(|(_, d)| d.abs())
                    .fold(0.0f64, f64::max);
                worst_all = worst_all.max(max_hi);
                if sc.label != TOGETHER_LABEL {
                    worst_speaker = worst_speaker.max(max_hi);
                }
                if name.contains("16-04")
                    && ((spot == 1 && sc.label == "Left") || (spot == 2 && sc.label == "Right"))
                {
                    worst_verify_a = worst_verify_a.max(max_hi);
                }
                let adj_10k = at(&sc.curve, 10_000.0) - at(&combined_plain, 10_000.0);
                println!(
                    "  spot {spot} {:12} (k={}) comb-mean: 5k {:+.2} 10k {:+.2} 12k5 {:+.2} 16k {:+.2} 19k {:+.2} | comb-med(16k/19k): {:+.2}/{:+.2} | curve-plain@10k={:+.2}",
                    sc.label,
                    kept_curves.len(),
                    diffs[0].1,
                    diffs[1].1,
                    diffs[2].1,
                    diffs[3].1,
                    diffs[4].1,
                    med_diffs[2],
                    med_diffs[3],
                    adj_10k,
                );
                if max_hi > 0.05 {
                    let (wf, wd) = diffs
                        .iter()
                        .copied()
                        .filter(|(f, _)| *f >= 10_000.0)
                        .max_by(|a, b| a.1.abs().total_cmp(&b.1.abs()))
                        .unwrap();
                    let cn = noise_floor_db(comb_ir, &combined_plain, wf);
                    let comb_sig = sig_only_db(at(&combined_plain, wf), cn);
                    let take_ns: Vec<Option<f64>> = kept_irs
                        .iter()
                        .zip(&kept_curves)
                        .map(|(ir, c)| noise_floor_db(ir, c, wf))
                        .collect();
                    let mean_take_sig = kept_curves
                        .iter()
                        .zip(&take_ns)
                        .map(|(c, &n)| sig_only_db(at(c, wf), n))
                        .sum::<f64>()
                        / kept_curves.len() as f64;
                    let mean_snr = kept_curves
                        .iter()
                        .zip(&take_ns)
                        .filter_map(|(c, &n)| Some(at(c, wf) - n?))
                        .sum::<f64>()
                        / kept_curves.len() as f64;
                    let comb_snr = cn.map_or(f64::NAN, |n| at(&combined_plain, wf) - n);
                    let per_w: Vec<String> = kept_curves
                        .iter()
                        .map(|c| format!("{:+.2}", at(c, wf)))
                        .collect();
                    let arrs: Vec<String> = comb_self
                        .takes
                        .iter()
                        .filter(|r| r.verdict == Verdict::Kept)
                        .map(|r| format!("{:+.2}", r.arrival))
                        .collect();
                    println!(
                        "    @{:.0}Hz raw={wd:+.2}dB | sig_only(comb-mean)={:+.2}dB | SNR(take/comb)={mean_snr:.1}/{comb_snr:.1}dB | takes=[{}] arrivals=[{}]",
                        wf,
                        comb_sig - mean_take_sig,
                        per_w.join(", "),
                        arrs.join(", "),
                    );
                }
            }
            loaded_spots.push(Some(m));
        }

        // Check Review before curve vs plain measurement on 12-08 16-04 spot 3 Left
        if name.contains("16-04") {
            let spots = loaded_spots;
            let s3_left = spots[2]
                .as_ref()
                .unwrap()
                .curves
                .iter()
                .find(|c| c.label == "Left")
                .unwrap();
            let plain_10k = at(
                &MeasuredCurve::from_ir_room_free(s3_left.ir.as_ref().unwrap(), None, 20.0),
                10_000.0,
            );
            let shown_10k = at(&s3_left.curve, 10_000.0);
            println!(
                "  DSP-8 check 16-04 spot 3 Left @10k: shown={shown_10k:.3} plain={plain_10k:.3} diff={:+.3}",
                shown_10k - plain_10k
            );
            let ch = build_channel_measurements(&spots, &[1.0, 1.0, 0.5], None);
            let solver_ch = flatfield_app::review::build_solver_channel_measurements(
                &spots,
                &[1.0, 1.0, 0.5],
                None,
            );
            let solved_with_model = flatfield_app::review::compute_solve_with_solver_until(
                &Decisions::for_scenario(ScenarioKind::Laptop),
                &ch,
                &solver_ch,
                None,
                flatfield_dsp::optimize::REPEAT_FLOOR_DB,
                &|| false,
            )
            .expect("solved with model");
            let solved_plain = compute_solve(&Decisions::for_scenario(ScenarioKind::Laptop), &ch);
            let left_before_model = solved_with_model
                .speaker_plots
                .iter()
                .find(|p| p.name == "Left")
                .unwrap();
            let left_before_plain = solved_plain
                .speaker_plots
                .iter()
                .find(|p| p.name == "Left")
                .unwrap();
            let before_diff = left_before_model
                .overall_measured
                .iter()
                .zip(&left_before_plain.overall_measured)
                .map(|(a, b)| (a.y - b.y).abs())
                .fold(0.0f64, f64::max);
            let freqs = flatfield_dsp::target::grid();
            let i10k = freqs.partition_point(|&f| f < 10_000.0);
            let corr_model = solved_with_model
                .primary
                .correction
                .response_db(0, 48_000.0, &freqs)[i10k]
                - solved_with_model.primary.correction.preamp_db;
            let corr_plain = solved_plain
                .primary
                .correction
                .response_db(0, 48_000.0, &freqs)[i10k]
                - solved_plain.primary.correction.preamp_db;
            println!(
                "  Review Left before@10k={:.3} (max |with_model - plain| = {before_diff:.6} dB); corr@10k with_model={corr_model:+.2} vs plain={corr_plain:+.2}",
                left_before_model
                    .overall_measured
                    .iter()
                    .min_by(|a, b| (a.x - 4.0).abs().total_cmp(&(b.x - 4.0).abs()))
                    .unwrap()
                    .y
            );
            assert!(
                (shown_10k - plain_10k).abs() < 1e-6,
                "DSP-8: spot 3 Left @10k differs from plain by {:+.3} dB",
                shown_10k - plain_10k
            );
            assert!(
                before_diff < 1e-9,
                "DSP-8: Review before curve changed by {before_diff:.6} dB under model_adjust_db"
            );
        }
    }
    println!(
        "SUMMARY: drift_outliers={drift_outliers}/{total_takes}, verify_a_table_worst(10-19k)={worst_verify_a:.3} dB, worst_speaker_mean(10-19k)={worst_speaker:.3} dB, worst_all_mean(10-19k)={worst_all:.3} dB"
    );
    assert_eq!(
        drift_outliers, 0,
        "DSP-2: found {drift_outliers} >2 ppm cycle-slip drift outliers across {total_takes} takes"
    );
    assert!(
        worst_verify_a <= 0.05,
        "DSP-2: verify-a table worst combined-minus-mean 10-19k = {worst_verify_a:.3} dB > 0.05"
    );
}

#[test]
#[ignore = "needs owner sessions"]
fn owner_sessions_verdicts_and_close_mic_match_baseline() {
    use flatfield_app::close_mic_agrees;
    use flatfield_app::plot::MeasuredCurve;
    use flatfield_dsp::biquad::FilterSpec;
    use flatfield_dsp::repeats::{self, CombineConfig};
    use flatfield_dsp::timing::{self, TimingConfig};
    use flatfield_session::{CaptureKind, Session};

    let Ok(dir) = std::env::var("FLATFIELD_OWNER_SESSIONS_DIR") else {
        return;
    };
    let mut paths: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("flatfield"))
        .collect();
    paths.sort();
    assert!(!paths.is_empty());

    let mut total_takes = 0usize;
    let mut flips = 0usize;
    let mut close_ok = 0usize;
    let mut close_refused = 0usize;
    let base_cfg = CombineConfig {
        guard_s: 0.05,
        ..CombineConfig::default()
    };
    let new_cfg = CombineConfig::default();

    for path in &paths {
        let opened = Session::open(path).unwrap();
        let s = &opened.session;
        let name = path.file_name().unwrap().to_string_lossy();
        let n_spots = s.manifest.spots.len().max(1);
        let ppm = timing::median_drift(
            s.captures
                .iter()
                .filter(|c| {
                    !c.entry.close_mic
                        && matches!(
                            c.entry.kind,
                            CaptureKind::ChannelSweep | CaptureKind::TogetherSweep
                        )
                })
                .filter_map(|c| {
                    let st = c.entry.stimulus?;
                    let sw = Sweep::new(SweepParams::from(st.sweep));
                    let rp = RefParams::from(st.timing_ref);
                    let plan = StimulusPlan::new(1, 0, 0, &sw, &rp, st.tail_s);
                    let i0 = c.entry.playback_start_sample.min(c.samples.len());
                    let x: Vec<f64> = c.samples[i0..].iter().map(|&v| f64::from(v)).collect();
                    timing::estimate_drift(
                        &x,
                        &plan,
                        &rp.signal(),
                        sw.params.fs,
                        &TimingConfig::default(),
                    )
                    .ok()
                }),
        );
        for sp in 1..=n_spots {
            let mut by_label: std::collections::BTreeMap<&str, Vec<_>> =
                std::collections::BTreeMap::new();
            for c in s.captures.iter().filter(|c| {
                !c.entry.close_mic && c.entry.spot_index == Some(sp) && !c.entry.spoiled
            }) {
                by_label.entry(&c.entry.target_label).or_default().push(c);
            }
            for (label, caps) in by_label {
                let mut irs = Vec::new();
                let mut levels = Vec::new();
                let base_lvl = caps
                    .first()
                    .and_then(|c| c.entry.stimulus)
                    .map(|s| s.effective_level_dbfs);
                for c in caps {
                    let Some(st) = c.entry.stimulus else { continue };
                    let sw = Sweep::new(SweepParams::from(st.sweep));
                    let rp = RefParams::from(st.timing_ref);
                    let plan = StimulusPlan::new(1, 0, 0, &sw, &rp, st.tail_s);
                    let i0 = c.entry.playback_start_sample.min(c.samples.len());
                    let x: Vec<f64> = c.samples[i0..].iter().map(|&v| f64::from(v)).collect();
                    let a = timing::analyze_with_drift(
                        &x,
                        &plan,
                        &sw,
                        &rp.signal(),
                        &TimingConfig::default(),
                        ppm,
                    )
                    .unwrap_or_else(|e| panic!("{name} sp={sp} {label} t={}: {e}", c.entry.take));
                    let lift = base_lvl.map_or(0.0, |b| st.effective_level_dbfs - b);
                    let (ir, lvl) = match &c.entry.played_through {
                        Some(p) => {
                            let f: Vec<FilterSpec> =
                                p.filters.iter().map(|&x| FilterSpec::from(x)).collect();
                            let l =
                                repeats::played_level_db(&f, p.gain_db, a.ir.fs, new_cfg.band_hz);
                            (
                                flatfield_dsp::refine::remove(&a.ir, &f, p.gain_db),
                                l + lift,
                            )
                        }
                        None => (a.ir, lift),
                    };
                    irs.push(ir);
                    levels.push(lvl);
                }
                if irs.is_empty() {
                    continue;
                }
                let old_c = repeats::combine_played(&irs, &levels, &base_cfg);
                let new_c = repeats::combine_played(&irs, &levels, &new_cfg);
                for (i, (o, n)) in old_c.takes.iter().zip(&new_c.takes).enumerate() {
                    total_takes += 1;
                    if (o.verdict == repeats::Verdict::Kept)
                        != (n.verdict == repeats::Verdict::Kept)
                    {
                        flips += 1;
                        println!(
                            "  FLIP {name} sp={sp} {label} i={i}: {:?} -> {:?}",
                            o.verdict, n.verdict
                        );
                    }
                }
            }
        }
        let spots: Vec<_> = (1..=n_spots)
            .map(|sp| {
                SpotMeasurement::from_captures(sp, &s.captures, None)
                    .unwrap()
                    .for_setup(true, &[], None)
            })
            .collect();
        for c in s
            .captures
            .iter()
            .filter(|c| c.entry.close_mic && !c.entry.spoiled)
        {
            let st = c.entry.stimulus.unwrap();
            let sw = Sweep::new(SweepParams::from(st.sweep));
            let rp = RefParams::from(st.timing_ref);
            let plan = StimulusPlan::new(1, 0, 0, &sw, &rp, st.tail_s);
            let i0 = c.entry.playback_start_sample.min(c.samples.len());
            let x: Vec<f64> = c.samples[i0..].iter().map(|&v| f64::from(v)).collect();
            let a = timing::analyze_with_drift(
                &x,
                &plan,
                &sw,
                &rp.signal(),
                &TimingConfig::default(),
                ppm,
            )
            .unwrap_or_else(|e| panic!("{name} close-mic {} failed: {e}", c.entry.target_label));
            let curve = MeasuredCurve::from_ir_band(&a.ir, None, sw.params.f1.max(20.0));
            let ears: Vec<&MeasuredCurve> = spots
                .iter()
                .filter_map(|m| m.curves.iter().find(|sc| sc.label == c.entry.target_label))
                .map(|sc| &sc.curve)
                .collect();
            if close_mic_agrees(&ears, &curve) {
                close_ok += 1;
            } else {
                close_refused += 1;
                println!("  FALSE REFUSAL {name} close-mic {}", c.entry.target_label);
            }
        }
    }
    println!(
        "OWNER REGRESSION: takes={total_takes}, flips={flips}, close_ok={close_ok}, close_false_refusals={close_refused}"
    );
    assert_eq!(
        flips, 0,
        "owner session take verdict flips under guard_s=0.15"
    );
    assert_eq!(close_refused, 0, "false refusal on owner close-mic takes");
}
