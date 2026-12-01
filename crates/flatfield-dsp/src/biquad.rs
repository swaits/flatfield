//! Second-order IIR sections from R. Bristow-Johnson, "Cookbook formulae for audio EQ
//! biquad filter coefficients" (Audio EQ Cookbook), with exact complex frequency response,
//! Transposed Direct Form II processing and cascades.
//!
//! Shelves are parameterized by Q (the cookbook's `alpha = sin(w0) / (2Q)` form), like
//! every other type. Coefficients are stored normalized so that `a0 == 1`.

use num_complex::Complex64;
use std::f64::consts::PI;

/// Filter type and its design parameters. Frequencies in Hz, gains in dB.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FilterSpec {
    Peaking {
        f0: f64,
        q: f64,
        gain_db: f64,
    },
    LowShelf {
        f0: f64,
        q: f64,
        gain_db: f64,
    },
    HighShelf {
        f0: f64,
        q: f64,
        gain_db: f64,
    },
    Lowpass {
        f0: f64,
        q: f64,
    },
    Highpass {
        f0: f64,
        q: f64,
    },
    Allpass {
        f0: f64,
        q: f64,
    },
    /// Band-pass with 0 dB peak gain.
    Bandpass {
        f0: f64,
        q: f64,
    },
    Notch {
        f0: f64,
        q: f64,
    },
}

/// Normalized biquad coefficients (`a0 == 1`) bound to a sample rate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Biquad {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a1: f64,
    pub a2: f64,
    pub fs: f64,
}

impl Biquad {
    /// Design a section from the cookbook formulas.
    pub fn new(spec: FilterSpec, fs: f64) -> Self {
        let (f0, q) = match spec {
            FilterSpec::Peaking { f0, q, .. }
            | FilterSpec::LowShelf { f0, q, .. }
            | FilterSpec::HighShelf { f0, q, .. }
            | FilterSpec::Lowpass { f0, q }
            | FilterSpec::Highpass { f0, q }
            | FilterSpec::Allpass { f0, q }
            | FilterSpec::Bandpass { f0, q }
            | FilterSpec::Notch { f0, q } => (f0, q),
        };
        let w0 = 2.0 * PI * f0 / fs;
        let (sw, cw) = w0.sin_cos();
        let alpha = sw / (2.0 * q);
        let (b0, b1, b2, a0, a1, a2) = match spec {
            FilterSpec::Peaking { gain_db, .. } => {
                let a = 10f64.powf(gain_db / 40.0);
                (
                    1.0 + alpha * a,
                    -2.0 * cw,
                    1.0 - alpha * a,
                    1.0 + alpha / a,
                    -2.0 * cw,
                    1.0 - alpha / a,
                )
            }
            FilterSpec::LowShelf { gain_db, .. } => {
                let a = 10f64.powf(gain_db / 40.0);
                let k = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) - (a - 1.0) * cw + k),
                    2.0 * a * ((a - 1.0) - (a + 1.0) * cw),
                    a * ((a + 1.0) - (a - 1.0) * cw - k),
                    (a + 1.0) + (a - 1.0) * cw + k,
                    -2.0 * ((a - 1.0) + (a + 1.0) * cw),
                    (a + 1.0) + (a - 1.0) * cw - k,
                )
            }
            FilterSpec::HighShelf { gain_db, .. } => {
                let a = 10f64.powf(gain_db / 40.0);
                let k = 2.0 * a.sqrt() * alpha;
                (
                    a * ((a + 1.0) + (a - 1.0) * cw + k),
                    -2.0 * a * ((a - 1.0) + (a + 1.0) * cw),
                    a * ((a + 1.0) + (a - 1.0) * cw - k),
                    (a + 1.0) - (a - 1.0) * cw + k,
                    2.0 * ((a - 1.0) - (a + 1.0) * cw),
                    (a + 1.0) - (a - 1.0) * cw - k,
                )
            }
            FilterSpec::Lowpass { .. } => (
                (1.0 - cw) / 2.0,
                1.0 - cw,
                (1.0 - cw) / 2.0,
                1.0 + alpha,
                -2.0 * cw,
                1.0 - alpha,
            ),
            FilterSpec::Highpass { .. } => (
                (1.0 + cw) / 2.0,
                -(1.0 + cw),
                (1.0 + cw) / 2.0,
                1.0 + alpha,
                -2.0 * cw,
                1.0 - alpha,
            ),
            FilterSpec::Allpass { .. } => (
                1.0 - alpha,
                -2.0 * cw,
                1.0 + alpha,
                1.0 + alpha,
                -2.0 * cw,
                1.0 - alpha,
            ),
            FilterSpec::Bandpass { .. } => {
                (alpha, 0.0, -alpha, 1.0 + alpha, -2.0 * cw, 1.0 - alpha)
            }
            FilterSpec::Notch { .. } => (1.0, -2.0 * cw, 1.0, 1.0 + alpha, -2.0 * cw, 1.0 - alpha),
        };
        Biquad {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            fs,
        }
    }

    /// Identity section (passes the signal unchanged).
    pub fn identity(fs: f64) -> Self {
        Biquad {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            fs,
        }
    }

    /// Exact complex response `H(e^{jω})` at frequency `f` Hz.
    pub fn response(&self, f: f64) -> Complex64 {
        let w = 2.0 * PI * f / self.fs;
        let z1 = Complex64::from_polar(1.0, -w);
        let z2 = z1 * z1;
        (self.b0 + self.b1 * z1 + self.b2 * z2) / (1.0 + self.a1 * z1 + self.a2 * z2)
    }

    /// Filter `x` in place (Transposed Direct Form II, zero initial state).
    pub fn process(&self, x: &mut [f64]) {
        let (mut s1, mut s2) = (0.0, 0.0);
        for v in x.iter_mut() {
            let input = *v;
            let y = self.b0 * input + s1;
            s1 = self.b1 * input - self.a1 * y + s2;
            s2 = self.b2 * input - self.a2 * y;
            *v = y;
        }
    }
}

/// A series cascade of biquads.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cascade {
    pub sections: Vec<Biquad>,
}

impl Cascade {
    pub fn new(sections: Vec<Biquad>) -> Self {
        Cascade { sections }
    }

    /// Design every spec at `fs`.
    pub fn from_specs(specs: &[FilterSpec], fs: f64) -> Self {
        Cascade {
            sections: specs.iter().map(|s| Biquad::new(*s, fs)).collect(),
        }
    }

    /// Product of the section responses at `f` Hz.
    pub fn response(&self, f: f64) -> Complex64 {
        self.sections
            .iter()
            .fold(Complex64::new(1.0, 0.0), |acc, s| acc * s.response(f))
    }

    /// Filter `x` in place through every section in order.
    pub fn process(&self, x: &mut [f64]) {
        for s in &self.sections {
            s.process(x);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db(c: Complex64) -> f64 {
        20.0 * c.norm().log10()
    }

    #[test]
    fn properties_hold_at_every_rate() {
        for fs in [44_100.0, 48_000.0, 96_000.0] {
            let f0 = 1_000.0;
            let pk = Biquad::new(
                FilterSpec::Peaking {
                    f0,
                    q: 2.0,
                    gain_db: 6.0,
                },
                fs,
            );
            assert!((db(pk.response(f0)) - 6.0).abs() < 1e-9);
            assert!(db(pk.response(0.0)).abs() < 1e-9);
            let lp = Biquad::new(FilterSpec::Lowpass { f0, q: 0.5 }, fs);
            assert!((lp.response(f0).norm() - 0.5).abs() < 1e-9);
            assert!((lp.response(0.0).norm() - 1.0).abs() < 1e-12);
            let hp = Biquad::new(FilterSpec::Highpass { f0, q: 2.0 }, fs);
            assert!((hp.response(f0).norm() - 2.0).abs() < 1e-9);
            assert!((hp.response(fs / 2.0).norm() - 1.0).abs() < 1e-9);
            let ap = Biquad::new(FilterSpec::Allpass { f0, q: 0.7 }, fs);
            for f in [10.0, 500.0, 1000.0, 5000.0, 20_000.0] {
                assert!((ap.response(f).norm() - 1.0).abs() < 1e-12);
            }
            let ls = Biquad::new(
                FilterSpec::LowShelf {
                    f0,
                    q: 0.707,
                    gain_db: 5.0,
                },
                fs,
            );
            assert!((db(ls.response(0.0)) - 5.0).abs() < 1e-9);
            assert!(db(ls.response(fs / 2.0)).abs() < 1e-9);
            assert!((db(ls.response(f0)) - 2.5).abs() < 1e-9);
            let hs = Biquad::new(
                FilterSpec::HighShelf {
                    f0,
                    q: 0.707,
                    gain_db: -4.0,
                },
                fs,
            );
            assert!(db(hs.response(0.0)).abs() < 1e-9);
            assert!((db(hs.response(fs / 2.0)) + 4.0).abs() < 1e-9);
            assert!((db(hs.response(f0)) + 2.0).abs() < 1e-9);
            let bp = Biquad::new(FilterSpec::Bandpass { f0, q: 3.0 }, fs);
            assert!((bp.response(f0).norm() - 1.0).abs() < 1e-9);
            let n = Biquad::new(FilterSpec::Notch { f0, q: 3.0 }, fs);
            assert!(n.response(f0).norm() < 1e-9);
        }
    }

    #[test]
    fn process_matches_response() {
        // Steady-state sine through the section matches |H| and arg H.
        let fs = 48_000.0;
        let bq = Biquad::new(
            FilterSpec::Peaking {
                f0: 1_000.0,
                q: 1.5,
                gain_db: -7.0,
            },
            fs,
        );
        let f = 1_200.0;
        let n = 48_000;
        let mut x: Vec<f64> = (0..n)
            .map(|i| (2.0 * PI * f * i as f64 / fs).sin())
            .collect();
        bq.process(&mut x);
        let h = bq.response(f);
        for (i, &v) in x.iter().enumerate().skip(n - 100) {
            let expect = h.norm() * (2.0 * PI * f * i as f64 / fs + h.arg()).sin();
            assert!((v - expect).abs() < 1e-9);
        }
    }
}
