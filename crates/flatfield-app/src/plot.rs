//! Frequency-response data for display (drawn only by `chart.rs`).
//!
//! Computes FDW (`FdwParams::nearfield()`), variable smoothing, and applies
//! optional microphone calibration (`Calibration::apply_db`), then caches the
//! log-frequency `PlotPoint` series so each UI frame draws with zero DSP work.

use flatfield_cal::Calibration;
use flatfield_dsp::deconv::Ir;
use flatfield_dsp::fdw::{FdwParams, fdw_response_with_params};
use flatfield_dsp::response::log_grid;
use flatfield_dsp::smoothing;

/// One point of a drawn series: `x` = log10(Hz), `y` = dB.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlotPoint {
    pub x: f64,
    pub y: f64,
}

impl PlotPoint {
    #[must_use]
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// Cached frequency-response curve ready for zero-allocation per-frame plotting.
#[derive(Clone, Debug)]
pub struct MeasuredCurve {
    pub freqs_hz: Vec<f64>,
    pub uncalibrated_db: Vec<f64>,
    pub points: Vec<PlotPoint>,
    pub calibrated: bool,
    /// Lowest valid frequency (the sweep's f1). Nothing is drawn below it.
    pub f_lo: f64,
}

/// Lowest frequency measured and corrected (SPEC §5.1: the sweep starts at 10 Hz, quieter
/// below 40 Hz; nothing is corrected below 20 Hz).
pub const NEARFIELD_F1_HZ: f64 = 20.0;

impl MeasuredCurve {
    /// Compute the nearfield-windowed, variable-smoothed response from `ir`,
    /// optionally applying `cal` via [`Calibration::apply_db`].
    ///
    /// Call on a worker thread; `apply_calibration` is sub-millisecond and can
    /// update the cached curve on the UI thread when a cal file is loaded/cleared.
    #[must_use]
    pub fn from_ir(ir: &Ir, cal: Option<&Calibration>) -> Self {
        Self::from_ir_band(ir, cal, NEARFIELD_F1_HZ)
    }

    /// As [`Self::from_ir`], with the sweep's lower edge `f_lo`: the curve
    /// only covers `f_lo..20 kHz`, where there is valid data.
    #[must_use]
    pub fn from_ir_band(ir: &Ir, cal: Option<&Calibration>, f_lo: f64) -> Self {
        let freqs_hz = log_grid(20.0, 20_000.0, 48);
        let resp = fdw_response_with_params(
            &ir.samples,
            ir.fs,
            ir.t0,
            &freqs_hz,
            &FdwParams::nearfield(),
        );
        let power: Vec<f64> = resp.iter().map(|c| c.norm_sqr()).collect();
        let smoothed = smoothing::variable(&freqs_hz, &power);
        let uncalibrated_db: Vec<f64> = smoothed
            .iter()
            .map(|&p| 10.0 * p.max(1e-24).log10())
            .collect();

        let mut curve = Self {
            freqs_hz,
            uncalibrated_db,
            points: Vec::new(),
            calibrated: false,
            f_lo,
        };
        curve.apply_calibration(cal);
        curve
    }

    /// Re-apply (or clear) microphone calibration on the cached smoothed curve.
    pub fn apply_calibration(&mut self, cal: Option<&Calibration>) {
        self.calibrated = cal.is_some();
        self.points.clear();
        self.points.reserve(self.freqs_hz.len());

        for (&f, &raw) in self.freqs_hz.iter().zip(&self.uncalibrated_db) {
            let db = match cal {
                Some(c) => c.apply_db(f, raw),
                None => raw,
            };
            if f >= self.f_lo {
                self.points.push(PlotPoint::new(f.log10(), db));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flatfield_cal::Calibration;
    use flatfield_dsp::deconv::Ir;

    #[test]
    fn curve_applies_calibration_and_covers_f1_to_20k() {
        let mut h = vec![0.0; 48_000];
        h[4800] = 1.0;
        let ir = Ir {
            samples: h,
            fs: 48_000.0,
            t0: 4800.0,
        };
        let mut curve = MeasuredCurve::from_ir(&ir, None);
        assert!(!curve.calibrated);
        // Nothing is drawn below the sweep's f1.
        let first = 10.0_f64.powf(curve.points.first().unwrap().x);
        assert!((20.0..21.0).contains(&first), "{first}");
        assert!((10.0_f64.powf(curve.points.last().unwrap().x) - 20_000.0).abs() < 1e-3);

        let y_uncal_1k = curve
            .points
            .iter()
            .min_by(|a, b| {
                (10.0_f64.powf(a.x) - 1_000.0)
                    .abs()
                    .total_cmp(&(10.0_f64.powf(b.x) - 1_000.0).abs())
            })
            .unwrap()
            .y;

        let cal = Calibration::parse("20 3.0\n20000 3.0\n").unwrap();
        curve.apply_calibration(Some(&cal));
        assert!(curve.calibrated);
        let y_cal_1k = curve
            .points
            .iter()
            .min_by(|a, b| {
                (10.0_f64.powf(a.x) - 1_000.0)
                    .abs()
                    .total_cmp(&(10.0_f64.powf(b.x) - 1_000.0).abs())
            })
            .unwrap()
            .y;
        assert!(((y_uncal_1k - 3.0) - y_cal_1k).abs() < 1e-9);
    }
}
