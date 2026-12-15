# Performance profiling

SPEC §9: every milestone profiles and optimizes its hot paths with **gungraun**
(deterministic, Valgrind/Callgrind-based instruction counts), not wall-clock
benchmarks. This document describes the DSP benchmark suite, how to run it, the
current baseline, and where the time goes.

## Setup

- Valgrind (Callgrind). Developed against valgrind 3.25.1.
- The runner binary, at the **exact same version** as the `gungraun` crate
  (currently 0.20.1, license Apache-2.0 OR MIT):

  ```sh
  cargo install --locked gungraun-runner --version 0.20.1
  ```

`gungraun` is a dev-dependency of `flatfield-dsp`; the suite is the `dsp` bench
target (`crates/flatfield-dsp/benches/dsp.rs`, `harness = false`).

## Running

```sh
just bench                     # all 9 groups, 18 benchmarks
```

which runs `prlimit --core=1:1 -- nice -n 19 cargo bench -p flatfield-dsp`.
Each benchmark executes **once** under Callgrind; setup (sweep generation,
synthetic capture, fixture IRs) runs outside the measured region. A full run
takes several minutes because everything, including setup, executes under
Valgrind instrumentation.

Useful variants (filters are wildcard patterns on `file::group::function::id`):

```sh
cargo bench -p flatfield-dsp -- --list                  # list all benchmark ids
cargo bench -p flatfield-dsp -- 'dsp::fdw_response::*'  # one group
cargo bench -p flatfield-dsp -- '*::bench_thd_vs_freq*' # one function
```

The runner prints instructions (Ir) and estimated cycles per benchmark and
compares against the previous run's baseline, which is stored under
`target/gungraun/`. Instruction counts are deterministic for a given binary:
they change only when the code, compiler, or optimization flags change — not
with machine load. Estimated cycles come from Callgrind's cache simulation
(`--cache-sim=yes`, gungraun's default) and are a model, not real CPU cycles.

A full run is slow: everything, including setup, executes under Valgrind
instrumentation. On the baseline machine the suite takes roughly an hour,
dominated by the drift resampler (~5 G instructions per call) and the FDW
group; use the filters above to iterate on one area.

## What is measured

Realistic sizes throughout: 48 kHz, the laptop sweep preset (50 Hz–20 kHz,
2^18 samples ≈ 5.5 s), a capture laid out by `timing::StimulusPlan` (both timing
references, 0.5 s tail) played through the synthetic laptop rig with 23.4 ms OS
latency, **100 ppm** mic drift and 60 dB SNR, and a 480-point log grid
(20 Hz–20 kHz, 48 points/octave).

| Group | Benchmarks |
| --- | --- |
| `sweep_generation` | `Sweep::new` (signal + both inverses); `regularized_inverse` alone |
| `deconvolution` | one capture → full IR, `Method::Regularized` (default) and `Method::Farina` |
| `timing_drift` | both-ref detection + drift estimate; `remove_drift` resample; `timing::analyze` end-to-end |
| `harmonics_thd` | harmonic IR extraction (k = 2..=5); `thd_vs_freq` on the 480-point grid |
| `fdw_response` | FDW on a ~1 s IR, nearfield and rooms params |
| `power_smoothing` | variable and 1/3-octave smoothing of a measured power spectrum |
| `biquad` | 10-section cascade response on the grid (the future optimizer's inner loop); cascade processing of 1 s of audio |
| `repeat_combine` | `repeats::combine` on 3 takes (65,536-sample linear IRs): noise scores, onsets, alignment, per-bin median, smoothed deviations |
| `optimizer` | correction solve on a laptop-size input (2 channels × 8 positions, 480-point grid, nearfield target and rules): `optimize::ideal`; the whole solve for one output, ideal then `optimize::realize` as 10 quantized PEQ filters at 44.1 kHz in LinkedHf mode |

## Baseline

Measured on the benchmark author's machine (x86-64, valgrind 3.25.1, rustc
1.100.1, `bench` profile). Instructions are exact; estimated cycles are
Callgrind's cache-model estimate. The FDW and smoothing groups were still
running when the task time limit was reached and are marked **not run
(timeout)**; the run was then terminated externally (SIGTERM) during
`bench_fdw::nearfield`, so no partial FDW counts are recorded. Re-run
`just bench` (or just those groups) to fill them in.

| Benchmark | Instructions | Est. cycles |
| --- | ---: | ---: |
| `sweep_generation::bench_sweep_new::laptop` | 742,044,221 | 1,155,616,286 |
| `sweep_generation::bench_regularized_inverse::laptop` | 516,311,534 | 809,060,282 |
| `deconvolution::bench_deconvolve::regularized` | 893,246,562 | 1,553,843,581 |
| `deconvolution::bench_deconvolve::farina` | 444,284,883 | 765,715,766 |
| `timing_drift::bench_ref_detect_drift::drift_100ppm` | 17,125,846 | 25,799,431 |
| `timing_drift::bench_remove_drift::drift_100ppm` | 4,993,383,628 | 6,217,477,104 |
| `timing_drift::bench_timing_analyze::drift_100ppm` | 5,905,517,816 | 7,800,869,618 |
| `harmonics_thd::bench_harmonic_irs::kmax5` | 7,394,286 | 12,702,338 |
| `harmonics_thd::bench_thd_vs_freq::grid480` | 1,120,959,230 | 1,207,966,435 |
| `fdw_response::bench_fdw::nearfield` | not run (timeout) | — |
| `fdw_response::bench_fdw::rooms` | not run (timeout) | — |
| `power_smoothing::bench_smoothing_variable::grid480` | not run (timeout) | — |
| `power_smoothing::bench_smoothing_third_octave::grid480` | not run (timeout) | — |
| `biquad::bench_cascade_response::grid480_10filters` * | 864,569 | 1,120,326 |
| `biquad::bench_cascade_process::one_second` * | 7,920,259 | 9,120,839 |
| `repeat_combine::bench_combine_repeats::three_takes` † | 71,215,304 | 105,481,126 |
| `optimizer::bench_ideal::laptop_2ch_8pos` ‡ | 1,054,298,766 | 1,521,250,813 |
| `optimizer::bench_solve::linked_hf_peq10` ‡ | 1,586,547,055 | 2,321,638,172 |

\* Measured in a separate filtered run (`dsp::biquad::*`) of the same binary;
Callgrind counts are deterministic, so the full suite reproduces them exactly.

† Measured 2026-12-01 in a filtered run (`dsp::repeat_combine::*`), valgrind 3.25.1: combining one channel's three sweeps costs about 71 M instructions, under a tenth of one deconvolution, so it adds nothing noticeable per spot.

‡ Measured 2026-12-02 (late) in a filtered run (`dsp::optimizer::*`), valgrind 3.25.1, gungraun-runner 0.20.1, all threads included (see the note on threads below), with the fixed-bank optimizer (fault #17) and the nearfield bank layout. The ideal (two channels, one thread each: 584 M and 470 M) costs 1.05 G instructions; the whole solve 1.59 G, of which the realization (10 filters, Linked-HF, on the calling thread) is 0.53 G. The even-spaced fixed bank before the nearfield layout (168c2ab) measured the same 1.05 G for the ideal and 1.43 G for the whole solve: the nearfield layout's narrower filters in the dense bands take more solver iterations at 10 filters (+0.16 G, +11%). Before fault #17 the free-filter optimizer took 10.33 G and 13.77 G. With the free-filter optimizer, natively, in release (`optimize::tests::laptop_speed`, run with `--ignored`), the ideal plus all four channel modes took 3.3–4.7 s wall clock at load average 11–12 on the 8-core development laptop, and up to 10.5 s at load average 16–27; wall clock on a shared machine is not repeatable, which is why these counts are the gate. The instruction counts are the same on every run as long as the solver is deterministic, which `optimize::tests::deterministic` checks; only the thread numbering in the per-thread breakdown can differ.

Reading the table: drift resampling is by far the most expensive single step
(~5 G instructions for one ~7 s capture, and it runs again inside
`timing::analyze`); deconvolution costs ~0.9 G (regularized) / ~0.44 G
(Farina, shorter inverse); THD on the 480-point grid ~1.1 G; sweep generation
~0.74 G once per session. The biquad inner loop the optimizer will hammer is
cheap per evaluation (~1.8 k instructions per grid point for 10 sections).

## Where the instructions go

Top 3 hotspots by **inclusive** instructions, from `callgrind_annotate` on the
stored profiles (function names as Callgrind reports them; libm addresses
resolved against `/usr/lib/libm.so.6`):

1. **`flatfield_dsp::resample::interpolate_with`** — 3.91 G Ir, 78% of
   `bench_remove_drift` (and 66% of `bench_timing_analyze`). The 128-tap
   Kaiser-windowed sinc loop: per-tap division, sign flip and window-table
   lookup for every output sample. Likely fix: precompute kernel weights per
   fractional phase (polyphase table) instead of recomputing sinc × Kaiser
   per tap, turning the inner loop into a dot product.
2. **`floor` (libm)** — 1.04 G Ir, 21% of `bench_remove_drift` (17.7% of
   `bench_timing_analyze`). Called once per tap from `KaiserTable::at_r2` to
   index the window table. Likely fix: the table argument is in [0, 1], so a
   truncating cast replaces `floor`; better, it disappears entirely with the
   precomputed kernels above.
3. **`__sincos_avx` (glibc `sincos`, unresolved `0x…98d00` in libm)** —
   551 M Ir, 62% of `bench_deconvolve::regularized`; 349 M (47%) of
   `bench_sweep_new`; 560 M inside `bench_timing_analyze`. Comes from rustfft
   generating twiddle factors every time `fft::rfft`/`irfft` plans a fresh
   FFT, and from per-bin `Complex::from_polar` in `regularized_inverse`.
   Likely fix: cache and reuse FFT plans (and their twiddles) across calls
   instead of re-planning per convolution; the sweep's phase ramp can use a
   phasor recurrence where precision allows.

Runner-up: `thd_vs_freq`'s per-frequency closure (the inlined
`response::dtft` loops) is 99% of that benchmark's 1.12 G Ir — 480 direct
DTFTs over a 65 k-sample window; an FFT-once + interpolate-on-grid approach
would cut it sharply.

To inspect any profile yourself:

```sh
callgrind_annotate --threshold=95 \
  target/gungraun/flatfield-dsp/dsp/<group>/<function>.<id>/callgrind.<function>.<id>.out
```

or open the `.out` file in kcachegrind. Gungraun also writes per-benchmark
Callgrind logs next to the profiles.

## Notes for future benchmarks

- **Threads.** Callgrind treats every thread as its own unit, and gungraun's default
  entry point (the benchmark function) only switches collection on in the calling
  thread, so work done on spawned threads counts as **zero** unless you add a toggle.
  The optimizer benchmarks add `--toggle-collect=*::Thread>::new::thread_start` (the
  std thread entry as Callgrind names it, `<std::sys::thread::unix::Thread>::new::thread_start`
  with rustc 1.100) and `show_intermediate(true)` to print each thread. That toggle
  counts every thread the process starts, so setup must not spawn threads: build any
  input that needs the optimizer inside the measured function, as `bench_solve` does.
  Without the toggle the ideal measured 81 k instructions instead of 10.2 G.

- Wrap inputs and outputs in `std::hint::black_box`, and keep setup in the
  `#[bench::…]` argument expressions or `setup =` functions so it is not
  counted.
- Do **not** use iterator `.collect()` with a closure defined inside the
  benchmark function: the generic `from_iter` symbol then contains the
  wrapper's module path in its demangled name, which matches gungraun's
  `--toggle-collect=*::__gungraun_wrapper_mod::*` entry-point glob and toggles
  collection **off** for the whole computation (observed: 184 Ir instead of
  ~865 k). Use an explicit loop, or move the closure into a helper outside the
  benchmark function.
- SPEC §9 also calls for CI to fail on large instruction-count regressions
  against a stored baseline; that gate is not wired up yet. The runner's
  per-run comparison and the profiles under `target/gungraun/` are the manual
  equivalent today.
## Builds must not starve the audio server (2026-12-02)

Measured with the real-device test `level_loop_output_does_not_pulse` (30 s of the level loop, PipeWire monitor recorded) while three worker builds ran on this 8-core laptop (load average 13–18):

| Builds ran at | Output dropouts in 30 s | PipeWire xruns (hardware sink / our stream) | 0.3–0.8 Hz swell |
|---|---|---|---|
| `nice -n 10` | 5 | 3 / 7 | 1.56 dB |
| paused (SIGSTOP) | 0 | 0 / 0 | 0.000 dB |
| `chrt --idle 0` (SCHED_IDLE) | 0, then 1 when new non-idle builds started | 0 / 0, then 1 / 2 | 0.011 dB, then 0.29 dB |

On Linux, `just check` uses `chrt --idle 0` for Clippy and test compilation. The tests themselves use normal scheduling. The private PipeWire and EasyEffects servers inherit their test process’s scheduling policy, so running them at idle priority can starve the recordings.

Under a load average of 65 on 16 logical CPUs, EasyEffects failed to link and PipeWire dropped both recordings. With normal scheduling and one engine test at a time, the same binaries measured the EasyEffects convolver within 0.0035 dB and the PipeWire convolver within 0.0247 dB. The two export test programs run their tests sequentially to keep those recordings separate.
