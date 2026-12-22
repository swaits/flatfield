use super::{FS, IR_LEN, PRE};
use flatfield_dsp::deconv::{self, FullIr, Ir};
use flatfield_dsp::sim::SimSystem;
use flatfield_dsp::sweep::Sweep;

/// Play the sweep through `sim`, deconvolve, return the full and the linear IR.
pub fn measure(sim: &SimSystem, sweep: &Sweep) -> (FullIr, Ir) {
    let capture = sim.run(&sweep.signal, FS as usize);
    let full = deconv::deconvolve(&capture, sweep);
    let ir = deconv::linear_ir(&full, PRE, IR_LEN);
    (full, ir)
}
