//! The whole-chain volume search (`flatfield_dsp::volume`) on a fixture: a small laptop
//! speaker pair with a correction that lifts the low mids. The chosen settings and ΔV are
//! asserted literally (golden), so a change to the model, the test programs or the limits
//! shows up here and is made on purpose.

use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::response::log_grid;
use flatfield_dsp::volume::{Eq, STEP_DB, Speaker, Spot, output_gain, work};

const FS: f64 = 48_000.0;
const HIGH_PASS_HZ: f64 = 69.2;
const THRESHOLD_DB: f64 = -1.0;

fn response(specs: &[FilterSpec], freqs: &[f64]) -> Vec<f64> {
    let c = Cascade::from_specs(specs, FS);
    freqs
        .iter()
        .map(|&f| 20.0 * c.response(f).norm().log10())
        .collect()
}

/// The fixture's equalizer: per speaker a 6 dB lift (250 / 280 Hz), a 4 dB cut at 3 kHz
/// and a 3 dB treble shelf; preamp −6.5 dB.
fn eq() -> Eq {
    let freqs = log_grid(10.0, 21_600.0, 48);
    let ch = |f0: f64| {
        response(
            &[
                FilterSpec::Peaking {
                    f0,
                    q: 1.5,
                    gain_db: 6.0,
                },
                FilterSpec::Peaking {
                    f0: 3_000.0,
                    q: 1.0,
                    gain_db: -4.0,
                },
                FilterSpec::HighShelf {
                    f0: 9_000.0,
                    q: 0.7,
                    gain_db: 3.0,
                },
            ],
            &freqs,
        )
    };
    Eq {
        gain_db: vec![ch(250.0), ch(280.0)],
        freqs_hz: freqs,
    }
}

/// The fixture's measured speakers: nothing under 200 Hz (12 dB/octave), a dip where the
/// equalizer lifts and a peak where it cuts; three spots (weights 1, 1, 0.5), the third
/// with less treble.
fn speaker() -> Speaker {
    let freqs = log_grid(20.0, 20_000.0, 24);
    let spot = |weight: f64, shelf_db: f64| Spot {
        weight,
        response_db: [250.0, 280.0]
            .map(|f0| {
                response(
                    &[
                        FilterSpec::Highpass {
                            f0: 200.0,
                            q: 0.707,
                        },
                        FilterSpec::Peaking {
                            f0,
                            q: 1.5,
                            gain_db: -6.0,
                        },
                        FilterSpec::Peaking {
                            f0: 3_000.0,
                            q: 1.0,
                            gain_db: 4.0,
                        },
                        FilterSpec::HighShelf {
                            f0: 6_000.0,
                            q: 0.7,
                            gain_db: shelf_db,
                        },
                    ],
                    &freqs,
                )
            })
            .to_vec(),
    };
    Speaker {
        spots: vec![spot(1.0, -3.0), spot(1.0, -3.5), spot(0.5, -8.0)],
        freqs_hz: freqs,
    }
}

/// The fixture's gain: the largest that keeps the rule (one step of 0.1 dB more breaks
/// it on some program), nothing clips with or without the limiter, and what it costs in
/// loudness. The numbers are asserted literally (golden), so a change to the model, the
/// test programs or the rule shows up here and is made on purpose.
#[test]
fn the_gain_is_the_largest_that_keeps_the_rule() {
    let (eq, speaker) = (eq(), speaker());
    // The test programs are built once per process; the time is one sound's.
    flatfield_dsp::volume::programs(FS);
    let started = std::time::Instant::now();
    let g = output_gain(&eq, Some(HIGH_PASS_HZ), &speaker, THRESHOLD_DB, FS);
    println!(
        "TIME to compute the gain for one sound: {:.3} s",
        started.elapsed().as_secs_f64()
    );
    println!(
        "gain {:+.2} dB with the limiter (stopped by {}), {:+.2} dB without; ΔV {:+.2} LU \
         (per speaker {:.2?}) / {:+.2} LU",
        g.limited_db,
        g.limited_by,
        g.unlimited_db,
        g.delta_v.sound_lu,
        g.delta_v.per_speaker_lu,
        g.unlimited_delta_v.sound_lu
    );
    for p in &g.programs {
        println!(
            "  {:<26} in {:+.2} dBTP, limited {:.3}% of samples, deepest {:.2} dB, out \
             {:+.2} dBTP, ΔV {:+.2} LU | no limiter: {:+.2} dBTP, ΔV {:+.2} LU",
            p.work.signal,
            p.work.input_peak_db,
            100.0 * p.work.active_share,
            p.work.max_reduction_db,
            p.true_peak_db,
            p.delta_v.sound_lu,
            p.unlimited_true_peak_db,
            p.unlimited_delta_v.sound_lu
        );
        assert!(p.work.within_rule(), "{:?}", p.work);
        assert!(
            p.true_peak_db < 0.0,
            "{}: {}",
            p.work.signal,
            p.true_peak_db
        );
        assert!(
            p.unlimited_true_peak_db < 0.0,
            "{}: {} dBTP with no limiter",
            p.work.signal,
            p.unlimited_true_peak_db
        );
    }
    // The largest: the rule holds at the gain and breaks 0.05 and 0.1 dB above it.
    let at = |gain: f64| work(&eq, Some(HIGH_PASS_HZ), gain, THRESHOLD_DB, FS);
    assert!(at(g.limited_db).iter().all(|w| w.within_rule()));
    for more in [STEP_DB, 0.1] {
        let over = at(g.limited_db + more);
        assert!(
            over.iter().any(|w| !w.within_rule()),
            "+{more} dB still keeps the rule: {over:?}"
        );
    }
    assert!(g.unlimited_db <= g.limited_db);
    // What ΔV = −0.5 LU would ask of the limiter (reported, not asserted).
    let wanted = g.limited_db + (-0.5 - g.delta_v.sound_lu);
    for w in at(wanted) {
        println!(
            "  for ΔV −0.5 LU (gain {wanted:+.2} dB): {:<26} limited {:.1}% of samples, deepest {:.2} dB",
            w.signal,
            100.0 * w.active_share,
            w.max_reduction_db
        );
    }
    // Asked again, the answer is the stored one.
    let again = output_gain(&eq, Some(HIGH_PASS_HZ), &speaker, THRESHOLD_DB, FS);
    assert!(std::sync::Arc::ptr_eq(&g, &again));
    assert!(
        (g.limited_db - GOLDEN.0).abs() < 1e-9 && (g.unlimited_db - GOLDEN.1).abs() < 1e-9,
        "the fixture's gains changed: {} / {}",
        g.limited_db,
        g.unlimited_db
    );
}

/// (with the limiter, without), dB (updated for the 4th-order Butterworth high-pass in 7d540e39
/// and the shaped pink-6 calibration in 3bc69e9).
const GOLDEN: (f64, f64) = (-7.55, -7.55);

/// More gain never gives the limiter less to do: the search's bisection rests on it.
#[test]
fn limiter_work_grows_with_the_gain() {
    let eq = eq();
    let mut last: Option<Vec<(f64, f64)>> = None;
    for k in -24..=0 {
        let now: Vec<(f64, f64)> = work(&eq, None, f64::from(k) * 0.5, THRESHOLD_DB, FS)
            .iter()
            .map(|w| (w.active_share, w.max_reduction_db))
            .collect();
        if let Some(last) = &last {
            for (a, b) in last.iter().zip(&now) {
                assert!(b.0 >= a.0 && b.1 >= a.1 - 1e-9, "{a:?} then {b:?} at {k}");
            }
        }
        last = Some(now);
    }
}
