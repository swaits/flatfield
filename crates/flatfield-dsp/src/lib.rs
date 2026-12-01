//! Flatfield DSP: pure DSP with no I/O. Sweeps, deconvolution, windows, smoothing, FFT,
//! min-phase, excess-phase/timing correction, biquads, PEQ optimizer, FIR design and
//! sub integration. Fully unit-testable.

pub mod fdw;
pub mod smoothing;

/// Crate name, used as a trivial smoke value.
pub const NAME: &str = "flatfield-dsp";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_set() {
        assert_eq!(NAME, "flatfield-dsp");
    }
}
