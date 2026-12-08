//! Flatfield DSP: pure DSP with no I/O. Sweeps, deconvolution, windows, smoothing, FFT,
//! min-phase, excess-phase/timing correction, biquads, PEQ optimizer, FIR design and
//! sub integration. Fully unit-testable. All processing is `f64`.

pub mod biquad;
pub mod correction;
pub mod curves;
pub mod deconv;
pub mod engine_model;
pub(crate) mod fast_eval;
pub mod fdw;
pub mod fft;
pub mod gate;
pub mod level;
pub mod loop_model;
pub mod lufs;
pub mod noise;
pub mod onset;
pub mod optimize;
pub mod push;
pub mod refine;
pub mod repeats;
pub mod resample;
pub mod response;
pub mod sim;
pub mod smoothing;
pub mod stopping;
pub mod sweep;
pub mod target;
pub mod timing;
pub mod volume;

pub use num_complex::Complex64;
