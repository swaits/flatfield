use super::*;
use crate::biquad::{Cascade, FilterSpec};
use crate::deconv::Ir;
use crate::fdw::fdw_response_with_params;
use crate::target::grid;

const FS: f64 = 48_000.0;
/// Time zero inside each impulse response, samples.
const T0: usize = 2_000;

/// A speaker's impulse response: `specs` at `level_db`, long enough for the 1 s bass
/// window.
fn speaker_ir(specs: &[FilterSpec], level_db: f64) -> Ir {
    let mut samples = vec![0.0; T0 + 48_000];
    samples[T0] = 10f64.powf(level_db / 20.0);
    Cascade::from_specs(specs, FS).process(&mut samples);
    Ir {
        samples,
        fs: FS,
        t0: T0 as f64,
    }
}

/// `ir` read as a measurement is (window, smoothing), dB on `freqs`.
fn read(inp: &RefineInput, ir: &Ir) -> Vec<f64> {
    let r = fdw_response_with_params(&ir.samples, ir.fs, ir.t0, &inp.freqs, &inp.fdw);
    smoothed_db(&inp.freqs, &r)
}

fn pk(f0: f64, gain_db: f64, q: f64) -> FilterSpec {
    FilterSpec::Peaking { f0, q, gain_db }
}

/// A laptop-like pair: a broad 2.5 dB dip around 150 Hz the correction will boost, a few
/// mid/high features, small differences between spots.
fn input() -> RefineInput {
    let plain_irs: Vec<Vec<Ir>> = (0..2)
        .map(|ch| {
            (0..4)
                .map(|p| {
                    speaker_ir(
                        &[
                            FilterSpec::Highpass { f0: 50.0, q: 0.7 },
                            pk(150.0, -2.5, 1.4),
                            pk(1_200.0, 4.0, 3.0),
                            pk(4_000.0, -3.0, 2.0),
                            pk(if ch == 0 { 600.0 } else { 700.0 }, 3.0, 4.0),
                            pk(5_000.0 + 700.0 * p as f64, -2.0, 5.0),
                        ],
                        -30.0 + 0.3 * p as f64,
                    )
                })
                .collect()
        })
        .collect();
    let mut inp = RefineInput {
        freqs: grid(),
        measured: Vec::new(),
        plain_irs,
        fdw: FdwParams::nearfield(),
        target: Target::nearfield(),
        rules: Rules::nearfield(),
        constraints: Constraints {
            max_filters: 10,
            shelves: true,
            q_min: 0.3,
            q_max: 10.0,
            gain_min_db: -15.0,
            gain_max_db: 6.0,
            freq_min_hz: 20.0,
            freq_max_hz: 20_000.0,
            freq_decimals: Some(0),
            gain_decimals: Some(1),
            q_decimals: Some(2),
            sample_rate: 48_000.0,
            per_channel: true,
            delay: true,
        },
        mode: ChannelMode::LinkedHf { link_hz: 500.0 },
    };
    inp.measured = inp
        .plain_irs
        .iter()
        .enumerate()
        .map(|(ch, irs)| ChannelMeasurements {
            name: ["Left", "Right"][ch].into(),
            positions: irs.iter().map(|ir| read(&inp, ir)).collect(),
            weights: vec![1.0; irs.len()],
        })
        .collect();
    inp
}

/// Measure every spot through `corr` with a speaker model: the plain impulse response
/// played through the correction's filters and gain and read as a measurement is, plus
/// `extra(f, C(f))` dB; each spot's mic also sits 0.7 dB louder (moved).
fn measure(
    inp: &RefineInput,
    corr: &Correction,
    extra: &dyn Fn(f64, f64) -> f64,
) -> Vec<Vec<Vec<f64>>> {
    inp.plain_irs
        .iter()
        .enumerate()
        .map(|(ch, irs)| {
            let c = inp.filter_curve(corr, ch);
            let gain = corr.preamp_db + corr.channels[ch].gain_db;
            irs.iter()
                .enumerate()
                .map(|(p, ir)| {
                    let mut through = ir.clone();
                    Cascade::from_specs(&corr.filters_for(ch), ir.fs).process(&mut through.samples);
                    let m = read(inp, &through);
                    (0..inp.freqs.len())
                        .map(|i| {
                            // Tiny deterministic noise, like a real re-measurement.
                            let noise = 0.02 * ((i * 7 + p * 13) as f64).sin();
                            m[i] + gain + extra(inp.freqs[i], c[i]) + 0.7 + noise
                        })
                        .collect()
                })
                .collect()
        })
        .collect()
}

/// The measured error of `corr` on the speaker model (what the person would hear).
fn heard_error(inp: &RefineInput, corr: &Correction, extra: &dyn Fn(f64, f64) -> f64) -> f64 {
    let got = measure(inp, corr, extra);
    refine_pass(inp, corr, &got, MAX_PASSES).measured_error_db
}

#[test]
fn linear_speaker_matches_and_correction_stays() {
    let inp = input();
    let c0 = inp.solve();
    let got = measure(&inp, &c0, &|_, _| 0.0);
    let r = refine_pass(&inp, &c0, &got, 1);
    for ch in &r.channels {
        eprintln!(
            "{}: mismatch {:.3} dB; {}",
            ch.name,
            ch.mismatch_db,
            result_line(ch)
        );
        assert!(ch.matched(), "{} mismatch {} dB", ch.name, ch.mismatch_db);
        assert!(behaviour_line(ch, r.changed).starts_with("Matched the prediction within 0.3 dB"));
        assert!(
            (ch.measured_error_db - ch.predicted_error_db).abs() < 0.1,
            "{ch:?}"
        );
    }
    let change = (0..2)
        .flat_map(|ch| {
            let a = c0.response_db(ch, 48_000.0, &inp.freqs);
            let b = r.correction.response_db(ch, 48_000.0, &inp.freqs);
            a.into_iter().zip(b).map(|(x, y)| (x - y).abs())
        })
        .fold(0.0, f64::max);
    eprintln!(
        "largest change {change:.4} dB, max_change_db {}",
        r.max_change_db
    );
    assert!(change < 0.05, "changed by {change} dB");
    assert!(!r.another_pass);
}

/// A band that loses 2 dB wherever it is boosted (compression): the measurement
/// departs from the prediction there, refining makes what is heard better, and it
/// stops within three passes.
#[test]
fn compressing_band_is_found_and_refined() {
    let inp = input();
    let compress = |f: f64, c: f64| {
        if (90.0..=260.0).contains(&f) {
            -2.0 * (c.max(0.0) / 2.0).min(1.0)
        } else {
            0.0
        }
    };
    let c0 = inp.solve();
    let boost = |c: &Correction| {
        let k = inp.filter_curve(c, 0);
        inp.freqs
            .iter()
            .zip(&k)
            .filter(|(f, _)| (110.0..=200.0).contains(*f))
            .map(|(_, v)| *v)
            .fold(f64::MIN, f64::max)
    };
    eprintln!("unrefined boost near 150 Hz: {:.2} dB", boost(&c0));
    let before = heard_error(&inp, &c0, &compress);
    let mut corr = c0.clone();
    let mut passes = 0;
    let mut first: Option<PassResult> = None;
    loop {
        passes += 1;
        let got = measure(&inp, &corr, &compress);
        let r = refine_pass(&inp, &corr, &got, passes);
        eprintln!(
            "pass {passes}: measured ±{:.3} dB, expected ±{:.3} dB, changed {}, change {:.2} dB",
            r.measured_error_db, r.expected_error_db, r.changed, r.max_change_db
        );
        corr = r.correction.clone();
        let more = r.another_pass;
        first.get_or_insert(r);
        if !more {
            break;
        }
    }
    let first = first.unwrap();
    for ch in &first.channels {
        eprintln!(
            "{}: mismatch {:.2} dB, worst {:.2} dB at {:.0} Hz; {}",
            ch.name,
            ch.mismatch_db,
            ch.worst_db,
            ch.worst_hz,
            behaviour_line(ch, first.changed)
        );
        assert!(!ch.matched(), "{} should differ", ch.name);
        assert!(
            (100.0..=250.0).contains(&ch.worst_hz),
            "worst at {}",
            ch.worst_hz
        );
        assert!(ch.worst_db < -1.0, "{}", ch.worst_db);
        assert!(
            behaviour_line(ch, true).contains("react differently when corrected around"),
            "{}",
            behaviour_line(ch, true)
        );
    }
    assert!(first.changed, "the first pass adjusts");
    eprintln!("refined boost near 150 Hz: {:.2} dB", boost(&corr));
    let after = heard_error(&inp, &corr, &compress);
    eprintln!("heard: unrefined ±{before:.3} dB, refined ±{after:.3} dB in {passes} passes");
    assert!(
        after < before - 0.1,
        "refined {after} vs unrefined {before}"
    );
    assert!(passes <= MAX_PASSES);
}

#[test]
fn plain_frequencies() {
    assert_eq!(hz(152.0), "150 Hz");
    assert_eq!(hz(2_480.0), "2.5 kHz");
    assert_eq!(hz(60.0), "60 Hz");
}
