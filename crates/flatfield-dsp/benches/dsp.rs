//! Deterministic instruction-count benchmarks for the DSP hot paths (SPEC §9).
//!
//! Run with `just bench` (gungraun/Callgrind; needs `gungraun-runner` 0.20.1 and
//! Valgrind). Setup (sweep generation, synthetic capture) runs outside the measured
//! region. Sizes are the real ones: 48 kHz, laptop sweep 50 Hz–20 kHz of 2^18 samples,
//! a capture laid out by the timing-reference plan with 100 ppm mic drift, and a
//! 480-point log grid (20 Hz–20 kHz, 48 points/octave). See `docs/performance.md`.

use std::hint::black_box;

use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::correction::{ChannelMode, Constraints};
use flatfield_dsp::deconv::{self, FullIr, Ir, Method};
use flatfield_dsp::fdw::{self, FdwParams};
use flatfield_dsp::optimize::{self, Ideal, LINK_HZ, Realized};
use flatfield_dsp::sim::{SimRig, SimSystem};
use flatfield_dsp::sweep::{Sweep, SweepParams};
use flatfield_dsp::target::{self, ChannelMeasurements, ChannelRegion, Rules, Target};
use flatfield_dsp::timing::{self, RefParams, StimulusPlan, TimingConfig};
use flatfield_dsp::{Complex64, repeats, resample, response, smoothing, sweep};
use gungraun::prelude::*;
use gungraun::{Callgrind, EventKind, LibraryBenchmarkConfig, OutputFormat};

const FS: f64 = 48_000.0;

/// The analysis grid: 20 Hz–20 kHz at 48 points/octave = 480 points.
fn grid() -> Vec<f64> {
    response::log_grid(20.0, 20_000.0, 48)
}

fn laptop_sweep() -> Sweep {
    Sweep::new(SweepParams::laptop(FS))
}

/// One realistic capture: the laptop sweep plus both timing references, played through
/// the synthetic laptop rig (reference channel flat, measured channel = laptop speaker
/// + room), 23.4 ms OS latency, 100 ppm mic clock drift, 60 dB SNR, 0.5 s tail.
struct Capture {
    sweep: Sweep,
    plan: StimulusPlan,
    reference: Vec<f64>,
    samples: Vec<f64>,
}

fn capture() -> Capture {
    capture_seeded(1)
}

fn capture_seeded(seed: u64) -> Capture {
    let sweep = laptop_sweep();
    let r = RefParams::default_at(FS);
    let reference = r.signal();
    let plan = StimulusPlan::new(2, 0, 1, &sweep, &r, 0.5);
    let playback = plan.render(&sweep, &reference);
    let rig = SimRig {
        channels: vec![SimSystem::flat(FS), SimSystem::laptop(FS)],
        os_latency_s: 23.4e-3,
        drift_ppm: 100.0,
        snr_db: Some(60.0),
        seed,
    };
    let samples = rig.run(&playback, FS as usize);
    Capture {
        sweep,
        plan,
        reference,
        samples,
    }
}

/// The capture deconvolved with the default (regularized) inverse.
fn full_ir() -> (Sweep, FullIr) {
    let cap = capture();
    let full = deconv::deconvolve(&cap.samples, &cap.sweep);
    (cap.sweep, full)
}

/// A ~1 s linear IR (0.1 s lead-in, 0.9 s decay) centred on the measured arrival.
fn ir_1s() -> (Vec<f64>, f64, Vec<f64>) {
    let (sweep, full) = full_ir();
    let arrival = deconv::linear_arrival(&full, &sweep);
    let ir = deconv::slice_window(&full, arrival, 4_800, 48_000);
    (ir.samples, ir.t0, grid())
}

/// THD fixture: linear IR (the standard 12000/65536 window), harmonic IRs k = 2..=5,
/// and the 480-point grid.
fn thd_fixture() -> (Sweep, Ir, Vec<Ir>, Vec<f64>) {
    let (sweep, full) = full_ir();
    let linear = deconv::linear_ir(&full, 12_000, 1 << 16);
    let harmonics = deconv::harmonic_irs(&full, &sweep, 5, 512);
    (sweep, linear, harmonics, grid())
}

/// Realistic power spectrum on the grid: |DTFT|² of the measured 1 s IR.
fn power_spectrum() -> (Vec<f64>, Vec<f64>) {
    let (ir, t0, freqs) = ir_1s();
    let r = response::response(&ir, FS, t0, &freqs);
    let power = r.iter().map(|c| c.norm_sqr()).collect();
    (freqs, power)
}

/// A 10-section correction cascade: rumble HP, bass shelf, 7 peaking cuts/boosts,
/// treble shelf — the shape the PEQ optimizer will search over.
fn eq_cascade() -> Cascade {
    Cascade::from_specs(
        &[
            FilterSpec::Highpass { f0: 35.0, q: 0.7 },
            FilterSpec::LowShelf {
                f0: 90.0,
                q: 0.8,
                gain_db: 3.0,
            },
            FilterSpec::Peaking {
                f0: 150.0,
                q: 2.5,
                gain_db: -4.0,
            },
            FilterSpec::Peaking {
                f0: 320.0,
                q: 3.0,
                gain_db: 2.5,
            },
            FilterSpec::Peaking {
                f0: 650.0,
                q: 2.0,
                gain_db: -3.0,
            },
            FilterSpec::Peaking {
                f0: 1_100.0,
                q: 4.0,
                gain_db: 3.5,
            },
            FilterSpec::Peaking {
                f0: 2_300.0,
                q: 3.0,
                gain_db: -2.5,
            },
            FilterSpec::Peaking {
                f0: 4_200.0,
                q: 5.0,
                gain_db: 2.0,
            },
            FilterSpec::Peaking {
                f0: 8_500.0,
                q: 2.0,
                gain_db: -2.0,
            },
            FilterSpec::HighShelf {
                f0: 12_000.0,
                q: 0.7,
                gain_db: 1.5,
            },
        ],
        FS,
    )
}

/// One second of realistic broadband audio: the middle of the laptop sweep.
fn audio_1s() -> (Cascade, Vec<f64>) {
    let sweep = laptop_sweep();
    let x = sweep.signal[FS as usize..2 * FS as usize].to_vec();
    (eq_cascade(), x)
}

// --- 1. Sweep + inverse generation -----------------------------------------------

#[library_benchmark]
#[bench::laptop(SweepParams::laptop(FS))]
fn bench_sweep_new(p: SweepParams) -> Sweep {
    black_box(Sweep::new(black_box(p)))
}

fn sweep_signal() -> (SweepParams, Vec<f64>) {
    let s = laptop_sweep();
    (s.params, s.signal)
}

#[library_benchmark]
#[bench::laptop(sweep_signal())]
fn bench_regularized_inverse(input: (SweepParams, Vec<f64>)) -> (Vec<f64>, usize) {
    let (p, signal) = input;
    black_box(sweep::regularized_inverse(
        black_box(&p),
        black_box(&signal),
    ))
}

// --- 2. Deconvolution -------------------------------------------------------------

#[library_benchmark]
#[bench::regularized(args = (capture(), Method::Regularized))]
#[bench::farina(args = (capture(), Method::Farina))]
fn bench_deconvolve(cap: Capture, method: Method) -> FullIr {
    black_box(deconv::deconvolve_with(
        black_box(&cap.samples),
        black_box(&cap.sweep),
        black_box(method),
    ))
}

// --- 3. Timing: reference detection, drift estimate, resample ---------------------

#[library_benchmark]
#[bench::drift_100ppm(capture())]
fn bench_ref_detect_drift(cap: Capture) -> (f64, f64, f64) {
    let cfg = TimingConfig::default();
    let max_lat = (cfg.max_latency_s * FS).ceil() as usize;
    let a0 = timing::find_ref(
        black_box(&cap.samples),
        black_box(&cap.reference),
        cap.plan.ref_pos,
        cap.plan.ref_pos + max_lat,
    )
    .unwrap();
    let spacing = cap.plan.ref_spacing();
    let slack = (spacing as f64 * cfg.max_drift_ppm * 1e-6).ceil() as usize + 16;
    let expect1 = (a0 + spacing as f64).round() as usize;
    let a1 = timing::find_ref(
        black_box(&cap.samples),
        black_box(&cap.reference),
        expect1 - slack,
        expect1 + slack,
    )
    .unwrap();
    black_box((a0, a1, timing::drift_ppm(a0, a1, spacing)))
}

#[library_benchmark]
#[bench::drift_100ppm(capture())]
fn bench_remove_drift(cap: Capture) -> Vec<f64> {
    black_box(resample::remove_drift(
        black_box(&cap.samples),
        black_box(100.0),
    ))
}

#[library_benchmark]
#[bench::drift_100ppm(capture())]
fn bench_timing_analyze(cap: Capture) -> timing::ChannelMeasurement {
    timing::analyze(
        black_box(&cap.samples),
        black_box(&cap.plan),
        black_box(&cap.sweep),
        black_box(&cap.reference),
        black_box(&TimingConfig::default()),
    )
    .unwrap()
}

// --- 4. Harmonic IR extraction + THD ----------------------------------------------

#[library_benchmark]
#[bench::kmax5(full_ir())]
fn bench_harmonic_irs(input: (Sweep, FullIr)) -> Vec<Ir> {
    let (sweep, full) = input;
    black_box(deconv::harmonic_irs(
        black_box(&full),
        black_box(&sweep),
        black_box(5),
        black_box(512),
    ))
}

#[library_benchmark]
#[bench::grid480(thd_fixture())]
fn bench_thd_vs_freq(input: (Sweep, Ir, Vec<Ir>, Vec<f64>)) -> Vec<deconv::ThdPoint> {
    let (sweep, linear, harmonics, freqs) = input;
    black_box(deconv::thd_vs_freq(
        black_box(&linear),
        black_box(&harmonics),
        black_box(&sweep),
        black_box(&freqs),
    ))
}

// --- 5. Frequency-dependent windowing ---------------------------------------------

#[library_benchmark]
#[bench::nearfield(args = (ir_1s(), FdwParams::nearfield()))]
#[bench::rooms(args = (ir_1s(), FdwParams::rooms()))]
fn bench_fdw(input: (Vec<f64>, f64, Vec<f64>), params: FdwParams) -> Vec<Complex64> {
    let (ir, t0, freqs) = input;
    black_box(fdw::fdw_response_with_params(
        black_box(&ir),
        black_box(FS),
        black_box(t0),
        black_box(&freqs),
        black_box(&params),
    ))
}

// --- 6. Smoothing ------------------------------------------------------------------

#[library_benchmark]
#[bench::grid480(power_spectrum())]
fn bench_smoothing_variable(input: (Vec<f64>, Vec<f64>)) -> Vec<f64> {
    let (freqs, power) = input;
    black_box(smoothing::variable(black_box(&freqs), black_box(&power)))
}

#[library_benchmark]
#[bench::grid480(power_spectrum())]
fn bench_smoothing_third_octave(input: (Vec<f64>, Vec<f64>)) -> Vec<f64> {
    let (freqs, power) = input;
    black_box(smoothing::fractional_octave(
        black_box(&freqs),
        black_box(&power),
        black_box(3.0),
    ))
}

// --- 7. Biquad cascade: the optimizer's inner loop + time-domain processing --------

#[library_benchmark]
#[bench::grid480_10filters((eq_cascade(), grid()))]
fn bench_cascade_response(input: (Cascade, Vec<f64>)) -> Vec<Complex64> {
    let (cascade, freqs) = input;
    // Explicit loop, not iterator collect: a generic collect instantiated with a closure
    // from this wrapper module matches gungraun's toggle-collect glob and would switch
    // collection off for the whole computation.
    let mut out = Vec::with_capacity(freqs.len());
    for &f in &freqs {
        out.push(cascade.response(black_box(f)));
    }
    black_box(out)
}

#[library_benchmark]
#[bench::one_second(audio_1s())]
fn bench_cascade_process(input: (Cascade, Vec<f64>)) -> Vec<f64> {
    let (cascade, mut x) = input;
    cascade.process(black_box(&mut x));
    black_box(x)
}

// --- 8. Repeated sweeps at one spot ----------------------------------------------

/// Three takes of the laptop rig (linear IRs, the standard 12000/65536 window), each
/// with its own noise seed: the combiner's real input for one channel at one spot.
fn three_takes() -> Vec<Ir> {
    (1..=3)
        .map(|seed| {
            let cap = capture_seeded(seed);
            let full = deconv::deconvolve(&cap.samples, &cap.sweep);
            deconv::linear_ir(&full, 12_000, 1 << 16)
        })
        .collect()
}

#[library_benchmark]
#[bench::three_takes(three_takes())]
fn bench_combine_repeats(takes: Vec<Ir>) -> repeats::Combined {
    black_box(repeats::combine(
        black_box(&takes),
        black_box(&repeats::CombineConfig::default()),
    ))
}

// --- 9. Correction optimizer ----------------------------------------------------

/// dB response of a cascade on the grid at 192 kHz.
fn curve_db(specs: &[FilterSpec], freqs: &[f64]) -> Vec<f64> {
    let c = Cascade::from_specs(specs, 192_000.0);
    freqs.iter().map(|&f| response::db(c.response(f))).collect()
}

fn pk(f0: f64, gain_db: f64, q: f64) -> FilterSpec {
    FilterSpec::Peaking { f0, q, gain_db }
}

/// The laptop-size optimizer input: 2 channels × 8 positions on the 48 points/octave
/// grid (laptop roll-off, resonances, channel differences below 500 Hz, a dip that moves
/// with position, per-position tilt and level). Same shape as the optimizer's tests.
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

/// The optimizer runs on scoped threads. Gungraun counts spawned threads only through
/// an extra toggle, so these benchmarks also collect every thread from its std entry
/// point. Setup (`laptop_regions`) spawns no threads, so nothing outside the measured
/// call is counted.
fn threaded() -> LibraryBenchmarkConfig {
    LibraryBenchmarkConfig::default()
        .tool(Callgrind::with_args([
            "--toggle-collect=*::Thread>::new::thread_start",
        ]))
        .output_format(OutputFormat::default().show_intermediate(true))
        .clone()
}

#[library_benchmark(config = threaded())]
#[bench::laptop_2ch_8pos(laptop_regions())]
fn bench_ideal(input: (Vec<f64>, Vec<ChannelRegion>)) -> Ideal {
    let (freqs, regions) = input;
    black_box(optimize::ideal(black_box(&freqs), black_box(&regions)))
}

// The whole solve for one output: the ideal, then its realization as 10 quantized PEQ
// filters in LinkedHf mode. Realization alone is this minus `bench_ideal`.
#[library_benchmark(config = threaded())]
#[bench::linked_hf_peq10(laptop_regions())]
fn bench_solve(input: (Vec<f64>, Vec<ChannelRegion>)) -> Realized {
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

// --- Groups ------------------------------------------------------------------------

library_benchmark_group!(
    name = sweep_generation,
    benchmarks = [bench_sweep_new, bench_regularized_inverse]
);
library_benchmark_group!(name = deconvolution, benchmarks = [bench_deconvolve]);
library_benchmark_group!(
    name = timing_drift,
    benchmarks = [
        bench_ref_detect_drift,
        bench_remove_drift,
        bench_timing_analyze
    ]
);
library_benchmark_group!(
    name = harmonics_thd,
    benchmarks = [bench_harmonic_irs, bench_thd_vs_freq]
);
library_benchmark_group!(name = fdw_response, benchmarks = [bench_fdw]);
library_benchmark_group!(
    name = power_smoothing,
    benchmarks = [bench_smoothing_variable, bench_smoothing_third_octave]
);
library_benchmark_group!(name = repeat_combine, benchmarks = [bench_combine_repeats]);
library_benchmark_group!(name = optimizer, benchmarks = [bench_ideal, bench_solve]);
library_benchmark_group!(
    name = biquad,
    benchmarks = [bench_cascade_response, bench_cascade_process]
);

main!(
    config = LibraryBenchmarkConfig::default().tool(
        // --cache-sim=yes is gungraun's default; print instructions and estimated cycles.
        Callgrind::default().format([EventKind::Ir, EventKind::EstimatedCycles])
    ),
    library_benchmark_groups = [
        sweep_generation,
        deconvolution,
        timing_drift,
        harmonics_thd,
        fdw_response,
        power_smoothing,
        biquad,
        repeat_combine,
        optimizer
    ]
);
