//! Deterministic instruction-count benchmarks for the evaluator pipeline:
//!
//! 1. **Predictor**: evaluating biquad / correction / EasyEffects filter chains across
//!    the 480-point frequency grid.
//! 2. **Predictor tuning**: `Evaluator::cost`, `optimize::ideal`, full `optimize::realize`
//!    solve, and `volume` limiter / output-gain search.
//! 3. **Compare-to-measured**: `loop_model::Model` (`observe`, `judge`, `plan`, `predict`,
//!    `rmse`) across 8 refinement rounds.
//!
//! Run with:
//! `prlimit --core=1:1 -- cargo bench -p flatfield-dsp --bench evaluator`

use std::hint::black_box;
use std::sync::Arc;

use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::correction::{ChannelCorrection, ChannelMode, Constraints, Correction};
use flatfield_dsp::engine_model::{EasyEffectsPreset, Side};
use flatfield_dsp::loop_model::{self, Model};
use flatfield_dsp::optimize::fit::Evaluator;
use flatfield_dsp::optimize::{self, Ideal, LINK_HZ, Realized};
use flatfield_dsp::target::{self, ChannelMeasurements, ChannelRegion, Rules, Target};
use flatfield_dsp::volume::{self, Eq, Limiter, OutputGain, Speaker, Spot};
use flatfield_dsp::{Complex64, response};
use gungraun::prelude::*;
use gungraun::{Callgrind, EventKind, LibraryBenchmarkConfig, OutputFormat};

const FS: f64 = 48_000.0;

fn grid() -> Vec<f64> {
    response::log_grid(20.0, 20_000.0, 48)
}

fn bank32_specs() -> Vec<FilterSpec> {
    let mut specs = Vec::with_capacity(32);
    specs.push(FilterSpec::LowShelf {
        f0: 55.0,
        q: 0.707,
        gain_db: 2.5,
    });
    for k in 0..30 {
        let f0 = 60.0 * (16_000.0 / 60.0f64).powf(k as f64 / 29.0);
        let gain_db = match k % 5 {
            0 => 3.5,
            1 => -4.2,
            2 => 2.1,
            3 => -2.8,
            _ => 1.4,
        };
        let q = 1.2 + (k % 4) as f64 * 1.1;
        specs.push(FilterSpec::Peaking { f0, q, gain_db });
    }
    specs.push(FilterSpec::HighShelf {
        f0: 12_000.0,
        q: 0.707,
        gain_db: 1.8,
    });
    specs
}

fn correction_32() -> (Correction, Vec<f64>) {
    let filters = bank32_specs();
    let corr = Correction {
        mode: ChannelMode::PerChannel,
        preamp_db: -4.5,
        shared: Vec::new(),
        channels: vec![ChannelCorrection {
            name: "Left".into(),
            gain_db: -0.5,
            delay_ms: 0.0,
            filters,
        }],
    };
    (corr, grid())
}

fn ee_preset_32() -> (EasyEffectsPreset, Vec<f64>) {
    let bands = bank32_specs();
    let preset = EasyEffectsPreset {
        input_gain_db: -4.5,
        output_gain_db: 0.0,
        balance: 0.0,
        left: bands.clone(),
        right: bands,
        high_pass_hz: Some(45.0),
    };
    (preset, grid())
}

fn cascade_32() -> (Cascade, Vec<f64>) {
    (Cascade::from_specs(&bank32_specs(), FS), grid())
}

// --- 1. Predictor -----------------------------------------------------------------

#[library_benchmark]
#[bench::grid480_32filters(cascade_32())]
fn bench_cascade_response(input: (Cascade, Vec<f64>)) -> Vec<Complex64> {
    let (cascade, freqs) = input;
    let mut out = Vec::with_capacity(freqs.len());
    for &f in &freqs {
        out.push(cascade.response(black_box(f)));
    }
    black_box(out)
}

#[library_benchmark]
#[bench::grid480_32filters(correction_32())]
fn bench_correction_response_db(input: (Correction, Vec<f64>)) -> Vec<f64> {
    let (corr, freqs) = input;
    black_box(corr.response_db(black_box(0), black_box(FS), black_box(&freqs)))
}

#[library_benchmark]
#[bench::grid480_32filters_hp(ee_preset_32())]
fn bench_engine_model_response_db(input: (EasyEffectsPreset, Vec<f64>)) -> Vec<f64> {
    let (preset, freqs) = input;
    black_box(
        preset
            .response_db(black_box(Side::Left), black_box(FS), black_box(&freqs))
            .expect("valid preset"),
    )
}

// --- 2. Predictor tuning ----------------------------------------------------------

fn synthetic_evaluator() -> (Evaluator, Vec<f64>) {
    Evaluator::synthetic(32, 480)
}

#[library_benchmark]
#[bench::filters32_grid480(synthetic_evaluator())]
fn bench_evaluator_cost(input: (Evaluator, Vec<f64>)) -> f64 {
    let (ev, x) = input;
    let mut scratch = Vec::with_capacity(32);
    black_box(ev.cost(black_box(&x), black_box(1e2), &mut scratch))
}

fn curve_db(specs: &[FilterSpec], freqs: &[f64]) -> Vec<f64> {
    let c = Cascade::from_specs(specs, 192_000.0);
    freqs.iter().map(|&f| response::db(c.response(f))).collect()
}

fn pk(f0: f64, gain_db: f64, q: f64) -> FilterSpec {
    FilterSpec::Peaking { f0, q, gain_db }
}

fn laptop_regions() -> (Vec<f64>, Vec<ChannelRegion>) {
    let freqs = target::grid();
    let mut seed = 0x2545_F491_4F6C_DD1Du64;
    let mut unit = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as f64 / (1u64 << 53) as f64
    };
    let chans: Vec<ChannelMeasurements> = (0..2)
        .map(|ch| {
            let mut specs = vec![
                FilterSpec::Highpass { f0: 180.0, q: 0.8 },
                pk(900.0, 5.0, 3.0),
                pk(2_500.0, -4.0, 2.0),
                pk(5_000.0, 6.0, 4.0),
                FilterSpec::HighShelf {
                    f0: 8_000.0,
                    q: 0.7,
                    gain_db: -3.0,
                },
            ];
            specs.push(if ch == 0 {
                pk(250.0, 4.0, 5.0)
            } else {
                pk(320.0, 5.0, 4.0)
            });
            let base = curve_db(&specs, &freqs);
            let mut positions = Vec::new();
            for _ in 0..8 {
                let f = 3_000.0 * 2f64.powf(unit());
                let (tilt, level) = (unit() - 0.5, 2.0 * unit());
                let d = curve_db(&[pk(f, -8.0, 6.0)], &freqs);
                let mut p = Vec::with_capacity(freqs.len());
                for i in 0..freqs.len() {
                    p.push(base[i] + d[i] + tilt * (freqs[i] / 1_000.0).log2() + level - 30.0);
                }
                positions.push(p);
            }
            ChannelMeasurements {
                name: ["Left", "Right"][ch].into(),
                positions,
                weights: vec![1.0; 8],
            }
        })
        .collect();
    let regions = target::prepare(&freqs, &chans, &Target::nearfield(), &Rules::nearfield());
    (freqs, regions)
}

fn peq10() -> Constraints {
    Constraints {
        max_filters: 10,
        shelves: true,
        q_min: 0.5,
        q_max: 10.0,
        gain_min_db: -15.0,
        gain_max_db: 6.0,
        freq_min_hz: 20.0,
        freq_max_hz: 20_000.0,
        freq_decimals: Some(0),
        gain_decimals: Some(1),
        q_decimals: Some(2),
        sample_rate: 44_100.0,
        per_channel: true,
        delay: true,
    }
}

fn threaded() -> LibraryBenchmarkConfig {
    LibraryBenchmarkConfig::default()
        .tool(
            Callgrind::with_args(["--toggle-collect=*::Thread>::new::thread_start"]).format([
                EventKind::Ir,
                EventKind::L1hits,
                EventKind::EstimatedCycles,
            ]),
        )
        .output_format(OutputFormat::default().show_intermediate(true))
        .clone()
}

#[library_benchmark(config = threaded())]
#[bench::laptop_2ch_8pos(laptop_regions())]
fn bench_optimize_ideal(input: (Vec<f64>, Vec<ChannelRegion>)) -> Ideal {
    let (freqs, regions) = input;
    black_box(optimize::ideal(black_box(&freqs), black_box(&regions)))
}

#[library_benchmark(config = threaded())]
#[bench::linked_hf_peq10(laptop_regions())]
fn bench_optimize_solve(input: (Vec<f64>, Vec<ChannelRegion>)) -> Realized {
    let (freqs, regions) = input;
    let ideal = optimize::ideal(black_box(&freqs), black_box(&regions));
    black_box(optimize::realize(
        black_box(&freqs),
        black_box(&regions),
        &ideal,
        black_box(&peq10()),
        black_box(ChannelMode::LinkedHf { link_hz: LINK_HZ }),
    ))
}

fn limiter_fixture() -> (Vec<f64>, f64, Limiter) {
    let progs = volume::programs(FS);
    // Pink noise crest 6 dB magnitude envelope: realistic side-chain with ~0.8% limited
    // samples at gain +0.5 dB into a -1 dB ceiling.
    let side: Vec<f64> = progs.programs[0].samples.iter().map(|v| v.abs()).collect();
    let lim = Limiter {
        threshold_db: -1.0,
        attack_ms: volume::ATTACK_MS,
        release_ms: volume::RELEASE_MS,
        lookahead_ms: volume::ATTACK_MS,
        makeup_db: 0.0,
    };
    let scale = 10f64.powf(0.4 / 20.0);
    (side, scale, lim)
}

#[library_benchmark]
#[bench::pink6_131k(limiter_fixture())]
fn bench_volume_limiter(input: (Vec<f64>, f64, Limiter)) -> Option<Vec<f64>> {
    let (side, scale, lim) = input;
    black_box(volume::limiter_gain(
        black_box(&side),
        black_box(scale),
        black_box(&lim),
        black_box(FS),
    ))
}

fn volume_fixture() -> (Eq, Speaker) {
    // Warm test programs outside the measured region (spawns no threads).
    volume::programs(FS);
    let freqs = response::log_grid(10.0, 21_600.0, 48);
    let resp = |specs: &[FilterSpec], f: &[f64]| {
        let c = Cascade::from_specs(specs, FS);
        f.iter().map(|&hz| response::db(c.response(hz))).collect()
    };
    let ch = |f0: f64| {
        resp(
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
    let eq = Eq {
        gain_db: vec![ch(250.0), ch(280.0)],
        freqs_hz: freqs,
    };
    let sfreqs = response::log_grid(20.0, 20_000.0, 24);
    let spot = |weight: f64, shelf_db: f64| Spot {
        weight,
        response_db: [250.0, 280.0]
            .map(|f0| {
                resp(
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
                    &sfreqs,
                )
            })
            .to_vec(),
    };
    let speaker = Speaker {
        spots: vec![spot(1.0, -3.0), spot(1.0, -3.5), spot(0.5, -8.0)],
        freqs_hz: sfreqs,
    };
    (eq, speaker)
}

#[library_benchmark(config = threaded())]
#[bench::laptop_2ch_3spot(volume_fixture())]
fn bench_volume_output_gain(input: (Eq, Speaker)) -> Arc<OutputGain> {
    let (eq, speaker) = input;
    black_box(volume::output_gain(
        black_box(&eq),
        black_box(Some(69.2)),
        black_box(&speaker),
        black_box(-1.0),
        black_box(FS),
    ))
}

// --- 3. Compare-to-measured -------------------------------------------------------

struct LoopFixture {
    raw: Vec<f64>,
    level: Vec<bool>,
    chased: Vec<bool>,
    hi: Vec<f64>,
    predicted: Vec<f64>,
    repeat: Vec<f64>,
    rounds_c: Vec<Vec<f64>>,
    rounds_y: Vec<Vec<f64>>,
}

fn loop_fixture(n: usize, rounds: usize) -> LoopFixture {
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next_noise = || {
        let mut s = 0.0;
        for _ in 0..4 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            s += (seed >> 11) as f64 / (1u64 << 53) as f64 - 0.5;
        }
        s * 0.25
    };
    let shape: Vec<f64> = (0..n)
        .map(|i| {
            let t = i as f64 / n.max(1) as f64;
            -5.0 * (t * 9.0).sin() + 3.0 * (t * 21.0).cos()
        })
        .collect();
    let raw: Vec<f64> = shape.iter().map(|s| s + next_noise()).collect();
    let level: Vec<bool> = (0..n).map(|i| i >= n / 5 && i < n * 4 / 5).collect();
    let chased = vec![true; n];
    let hi = vec![12.0; n];
    let predicted = vec![0.0; n];
    let repeat = vec![0.35; n];
    let mut rounds_c = Vec::with_capacity(rounds);
    let mut rounds_y = Vec::with_capacity(rounds);
    for r in 0..rounds {
        let frac = (r + 1) as f64 / rounds as f64;
        let c: Vec<f64> = shape.iter().map(|s| -s * frac).collect();
        let y: Vec<f64> = (0..n)
            .map(|i| {
                let lift = c[i];
                let got = if lift > 3.0 {
                    3.0 + 0.75 * (lift - 3.0)
                } else {
                    lift
                };
                shape[i] + got + 0.4 + next_noise()
            })
            .collect();
        rounds_c.push(c);
        rounds_y.push(y);
    }
    LoopFixture {
        raw,
        level,
        chased,
        hi,
        predicted,
        repeat,
        rounds_c,
        rounds_y,
    }
}

#[library_benchmark]
#[bench::bands31_8rounds(loop_fixture(31, 8))]
#[bench::grid480_8rounds(loop_fixture(480, 8))]
fn bench_loop_model_compare(fix: LoopFixture) -> (f64, Vec<f64>) {
    let n = fix.raw.len();
    let mut m = Model::new(&fix.raw);
    let mut scratch = vec![0.0; n];
    let mut err = vec![0.0; n];
    let mut pred = vec![0.0; n];
    let mut plan = vec![0.0; n];
    let mut last_rmse = 0.0;
    for r in 0..fix.rounds_c.len() {
        let c = &fix.rounds_c[r];
        let y = &fix.rounds_y[r];
        loop_model::predict(&m.raw, &m.r, &m.e, c, &mut pred);
        m.observe(black_box(c), black_box(y), black_box(&fix.level));
        let mid = loop_model::median_of(y, &fix.level, &mut scratch);
        for i in 0..n {
            err[i] = y[i] - mid;
        }
        last_rmse = loop_model::rmse(&err, &fix.chased);
        let _ = m.judge(&err, &fix.predicted, c, &fix.hi, &fix.chased, &fix.repeat);
        m.plan(&err, &mut plan);
    }
    black_box((last_rmse, plan))
}

// --- Groups -----------------------------------------------------------------------

library_benchmark_group!(
    name = predictor,
    benchmarks = [
        bench_cascade_response,
        bench_correction_response_db,
        bench_engine_model_response_db
    ]
);
library_benchmark_group!(
    name = predictor_tuning,
    benchmarks = [
        bench_evaluator_cost,
        bench_optimize_ideal,
        bench_optimize_solve,
        bench_volume_limiter,
        bench_volume_output_gain
    ]
);
library_benchmark_group!(
    name = compare_to_measured,
    benchmarks = [bench_loop_model_compare]
);

main!(
    config = LibraryBenchmarkConfig::default().tool(Callgrind::default().format([
        EventKind::Ir,
        EventKind::L1hits,
        EventKind::EstimatedCycles,
    ])),
    library_benchmark_groups = [predictor, predictor_tuning, compare_to_measured]
);
