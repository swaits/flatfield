//! Sweeps played through the correction (SPEC §4 step 5): from the second round at a
//! spot, every sweep is pre-filtered through the correction solved so far, so the
//! capture is the speaker heard through that correction.
//!
//! Every such capture also gives a plain sample of the speaker: the correction played is
//! known exactly (its filters and gain), so [`remove`] divides it out of the measured
//! impulse response. The correction's biquads are minimum phase (peaking and shelving
//! filters with finite gain), so each has an exact, stable inverse: the same section with
//! numerator and denominator swapped. A linear speaker gives back the plain response; a
//! speaker that compresses or rattles where the correction drives it harder gives the
//! response it really has under the correction, which is what the solve should see.

use crate::biquad::{Biquad, Cascade, FilterSpec};
use crate::deconv::Ir;

fn gain(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

/// `ir` played through `filters` and then `gain_db`.
#[must_use]
pub fn through(ir: &Ir, filters: &[FilterSpec], gain_db: f64) -> Ir {
    let mut out = ir.clone();
    Cascade::from_specs(filters, ir.fs).process(&mut out.samples);
    let g = gain(gain_db);
    for v in &mut out.samples {
        *v *= g;
    }
    out
}

/// The exact inverse of one section: `1 / H(z)`.
fn inverse(b: &Biquad) -> Biquad {
    Biquad {
        b0: 1.0 / b.b0,
        b1: b.a1 / b.b0,
        b2: b.a2 / b.b0,
        a1: b.b1 / b.b0,
        a2: b.b2 / b.b0,
        fs: b.fs,
    }
}

/// `ir` measured through `filters` and `gain_db`, with that correction divided out:
/// the speaker's own response.
#[must_use]
pub fn remove(ir: &Ir, filters: &[FilterSpec], gain_db: f64) -> Ir {
    let mut out = ir.clone();
    let c = Cascade::from_specs(filters, ir.fs);
    Cascade::new(c.sections.iter().rev().map(inverse).collect()).process(&mut out.samples);
    let g = gain(-gain_db);
    for v in &mut out.samples {
        *v *= g;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_undoes_through() {
        let mut samples = vec![0.0; 48_000];
        samples[100] = 1.0;
        samples[101] = -0.4;
        samples[180] = 0.2;
        let ir = Ir {
            samples,
            fs: 48_000.0,
            t0: 100.0,
        };
        let filters = [
            FilterSpec::Peaking {
                f0: 150.0,
                q: 1.4,
                gain_db: 5.5,
            },
            FilterSpec::LowShelf {
                f0: 300.0,
                q: 0.7,
                gain_db: -4.0,
            },
            FilterSpec::HighShelf {
                f0: 8_000.0,
                q: 0.7,
                gain_db: 3.0,
            },
            FilterSpec::Peaking {
                f0: 4_000.0,
                q: 6.0,
                gain_db: -9.0,
            },
        ];
        let back = remove(&through(&ir, &filters, -7.0), &filters, -7.0);
        let worst = ir
            .samples
            .iter()
            .zip(&back.samples)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f64, f64::max);
        assert!(worst < 1e-9, "{worst}");
    }
}
