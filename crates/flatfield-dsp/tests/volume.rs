//! The whole-chain volume search (`flatfield_dsp::volume`) on a fixture: a small laptop
//! speaker pair with a correction that lifts the low mids. The chosen settings and ΔV are
//! asserted literally (golden), so a change to the model, the test programs or the limits
//! shows up here and is made on purpose.

use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::response::log_grid;
use flatfield_dsp::volume::{
    Chain, Choice, Eq, LEVELS_DB, Limiter, Limits, Row, Speaker, Spot, evaluate, high_pass_cut_db,
    mean_delta_v, optimize,
};

const FS: f64 = 48_000.0;
const PREAMP_DB: f64 = -6.5;
const PLAYABLE: (f64, f64) = (180.0, 20_000.0);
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

fn choose(max_makeup_db: f64) -> Choice {
    optimize(
        &eq(),
        PREAMP_DB,
        Some(HIGH_PASS_HZ),
        PLAYABLE,
        &speaker(),
        THRESHOLD_DB,
        max_makeup_db,
        &Limits::default(),
        FS,
    )
}

fn table(title: &str, rows: &[Row]) {
    println!("{title}");
    println!(
        "  program                    level  limited   max GR   shape   modulation  true peak   ΔV"
    );
    for r in rows {
        println!(
            "  {:<25} {:>4.0} dB {:>7.3}% {:>6.2} dB {:>5.3} dB {:>8.1} dB {:>7.2} dBTP {:>+6.2} LU",
            r.signal,
            r.level_db,
            100.0 * r.active_share,
            r.max_reduction_db,
            r.shape_change_db,
            r.modulation_db,
            r.true_peak_db,
            r.delta_v.sound_lu
        );
    }
}

/// The golden: the fixture's chosen limiter settings, makeup and ΔV.
#[test]
fn golden_fixture_choice() {
    let c = choose(-PREAMP_DB);
    table("fixture, chosen settings", &c.rows);
    println!(
        "chosen {:?}, high-pass {:?}, ΔV {:?}, limited by {}",
        c.limiter, c.high_pass_hz, c.delta_v, c.limited_by
    );
    assert_eq!(
        c.limiter,
        Limiter {
            threshold_db: -1.0,
            attack_ms: 1.0,
            release_ms: 20.0,
            lookahead_ms: 1.0,
            makeup_db: 1.3
        }
    );
    assert_eq!(c.high_pass_hz, Some(HIGH_PASS_HZ));
    assert!(c.within_limits);
    assert_eq!(c.limited_by, "limiter activity");
    let r2 = |x: f64| (x * 100.0).round() / 100.0;
    assert_eq!(r2(c.delta_v.sound_lu), -5.18);
    assert_eq!(
        c.delta_v
            .per_speaker_lu
            .iter()
            .map(|v| r2(*v))
            .collect::<Vec<_>>(),
        [-5.17, -5.19]
    );
    // Every limit holds against the no-makeup baseline on every program at every level.
    assert_eq!(c.rows.len(), 4 * LEVELS_DB.len());
    let limits = Limits::default();
    for (r, b) in c.rows.iter().zip(&c.baseline) {
        assert_eq!(limits.broken_against(r, b), None, "{r:?}");
        assert!(r.active_share - b.active_share <= 0.01 && r.max_reduction_db <= 3.0);
    }
    // Under full scale the limiter is idle: nothing changes but the level.
    for r in c.rows.iter().filter(|r| r.level_db <= -12.0) {
        assert_eq!(
            (r.active_share, r.max_reduction_db, r.shape_change_db),
            (0.0, 0.0, 0.0)
        );
    }
}

/// Without a limiter ΔV is the linear chain's and the same at every level; a chain that
/// only turns down by 6.5 dB reads −6.50 LU.
#[test]
fn delta_v_of_the_exact_chain() {
    let flat = Eq {
        freqs_hz: vec![20.0, 20_000.0],
        gain_db: vec![vec![0.0; 2]; 2],
    };
    let chain = Chain {
        eq: flat,
        preamp_db: PREAMP_DB,
        high_pass_hz: None,
        limiter: None,
    };
    for r in evaluate(&chain, PLAYABLE, &speaker(), FS) {
        assert!((r.delta_v.sound_lu - PREAMP_DB).abs() < 0.005, "{r:?}");
        assert!(
            r.delta_v
                .per_speaker_lu
                .iter()
                .all(|v| (v - PREAMP_DB).abs() < 0.005)
        );
        assert_eq!(r.active_share, 0.0);
    }
}

/// What the search protects against: the whole preamp given back as makeup (the old
/// habit) drives full-scale programs into the limiter far past the limits, and the
/// model shows it; the same makeup on quiet programs is harmless.
#[test]
fn full_makeup_breaks_the_limits() {
    let limiter = Limiter {
        threshold_db: -1.0,
        attack_ms: 5.0,
        release_ms: 20.0,
        lookahead_ms: 5.0,
        makeup_db: -PREAMP_DB,
    };
    let chain = Chain {
        eq: eq(),
        preamp_db: PREAMP_DB,
        high_pass_hz: Some(HIGH_PASS_HZ),
        limiter: Some(limiter),
    };
    let rows = evaluate(&chain, PLAYABLE, &speaker(), FS);
    table("fixture, whole preamp as makeup", &rows);
    let limits = Limits::default();
    let top: Vec<&Row> = rows.iter().filter(|r| r.level_db == 0.0).collect();
    assert!(
        top.iter().any(|r| limits.broken(r).is_some()),
        "full scale must break a limit"
    );
    assert!(top.iter().any(|r| r.active_share > 0.01));
    assert!(
        rows.iter()
            .filter(|r| r.level_db <= -18.0)
            .all(|r| limits.broken(r).is_none())
    );
    // Louder than the chosen settings, but bought with limiting: the search refuses it.
    assert!(mean_delta_v(&rows).sound_lu > choose(-PREAMP_DB).delta_v.sound_lu);
}

/// The makeup limit is kept, and a high-pass that would cut the playable range is left out.
#[test]
fn makeup_limit_and_high_pass_rule() {
    let c = choose(0.3);
    assert!(c.limiter.makeup_db <= 0.3 + 1e-9, "{:?}", c.limiter);
    assert!(high_pass_cut_db(HIGH_PASS_HZ, PLAYABLE.0) <= 0.1);
    let cutting = optimize(
        &eq(),
        PREAMP_DB,
        Some(150.0),
        PLAYABLE,
        &speaker(),
        THRESHOLD_DB,
        0.0,
        &Limits::default(),
        FS,
    );
    assert_eq!(cutting.high_pass_hz, None);
}
