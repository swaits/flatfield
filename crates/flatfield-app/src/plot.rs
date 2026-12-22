//! Frequency-response data for display (drawn only by `chart.rs`).
//!
//! Computes FDW (`FdwParams::nearfield()`), variable smoothing, and applies
//! optional microphone calibration (`Calibration::apply_db`), then caches the
//! log-frequency `PlotPoint` series so each UI frame draws with zero DSP work.

use flatfield_cal::Calibration;
use flatfield_dsp::deconv::Ir;
use flatfield_dsp::fdw::{FdwParams, fdw_response_with_params};
use flatfield_dsp::gate;
use flatfield_dsp::noise::{self, NoisePsd};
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
    /// Per grid point: less than [`flatfield_dsp::noise::MIN_SNR_DB`] over the noise this
    /// curve's own sweeps measured ("too quiet to measure"): never drawn as response (its
    /// point's `y` is `NaN`), and never used for the low end, distortion or the
    /// correction. Empty: no noise reading (every point counts).
    pub quiet: Vec<bool>,
    /// Room-free (a laptop: time-gated before the first wall reflection,
    /// [`flatfield_dsp::gate`]) from this frequency up; `None`: the in-room reading.
    pub room_free_from_hz: Option<f64>,
    /// What the Measure loop's model added to this curve, dB per 1/3-octave band
    /// ([`flatfield_dsp::push::centres`]; [`Self::adjust`]). Empty: nothing. Kept so a
    /// curve read again from its impulse response, or from a saved session, gets the
    /// same adjustment and the correction solved from it is the one the loop measured.
    pub adjust_db: Vec<f64>,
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
        Self::from_ir_fdw(ir, cal, f_lo, &FdwParams::nearfield())
    }

    /// As [`Self::from_ir_band`], retaining the room with the 15-cycle room FDW
    /// ([`FdwParams::rooms`]): non-laptop setups keep the room at every frequency
    /// (SPEC §6, owner 2026-12-05).
    #[must_use]
    pub fn from_ir_room(ir: &Ir, cal: Option<&Calibration>, f_lo: f64) -> Self {
        Self::from_ir_fdw(ir, cal, f_lo, &FdwParams::rooms())
    }

    fn from_ir_fdw(ir: &Ir, cal: Option<&Calibration>, f_lo: f64, fdw: &FdwParams) -> Self {
        let freqs_hz = log_grid(20.0, 20_000.0, 48);
        let resp = fdw_response_with_params(&ir.samples, ir.fs, ir.t0, &freqs_hz, fdw);
        let power: Vec<f64> = resp.iter().map(|c| c.norm_sqr()).collect();
        // The noise the same windows read where the IR has decayed (flatfield_dsp::noise).
        let quiet = NoisePsd::of_ir_tail(ir).map_or_else(Vec::new, |psd| {
            let n = psd.through_fdw(&freqs_hz, fdw);
            noise::too_quiet(&freqs_hz, &power, &n)
        });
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
            quiet,
            room_free_from_hz: None,
            adjust_db: Vec::new(),
        };
        curve.apply_calibration(cal);
        curve
    }

    /// As [`Self::from_ir_band`], without the room (a laptop at the ear): from the gate's
    /// lowest frequency up, the response time-gated before the first wall reflection
    /// ([`flatfield_dsp::gate`]); below it the in-room reading (a close-mic sweep replaces
    /// it when there is one, [`crate::spots::join_close_mic`]). The two blend over the 1/3
    /// octave above the gate's limit. The noise is read through each window the same way.
    #[must_use]
    pub fn from_ir_room_free(ir: &Ir, cal: Option<&Calibration>, f_lo: f64) -> Self {
        let freqs_hz = log_grid(20.0, 20_000.0, 48);
        let fdw = FdwParams::nearfield();
        let room = fdw_response_with_params(&ir.samples, ir.fs, ir.t0, &freqs_hz, &fdw);
        let g = gate::choose(ir);
        let gated = gate::response(ir, &g, &freqs_hz);
        let lo = g.lowest_hz();
        let blend = |f: f64| {
            let t = ((f / lo).log2() * 3.0).clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        };
        let power: Vec<f64> = freqs_hz
            .iter()
            .zip(room.iter().zip(&gated))
            .map(|(&f, (r, q))| {
                let b = blend(f);
                r.norm_sqr().powf(1.0 - b) * q.norm_sqr().powf(b)
            })
            .collect();
        let quiet = NoisePsd::of_ir_tail(ir).map_or_else(Vec::new, |psd| {
            let n_room = psd.through_fdw(&freqs_hz, &fdw);
            let e = gate::energy(ir, &g);
            let n: Vec<f64> = freqs_hz
                .iter()
                .zip(&n_room)
                .map(|(&f, &nr)| {
                    let b = blend(f);
                    nr.powf(1.0 - b) * (psd.at(f) * e).powf(b)
                })
                .collect();
            noise::too_quiet(&freqs_hz, &power, &n)
        });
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
            quiet,
            room_free_from_hz: Some(lo),
            adjust_db: Vec::new(),
        };
        curve.apply_calibration(cal);
        curve
    }

    /// Whether grid point `i` is too quiet to measure ([`Self::quiet`]).
    #[must_use]
    pub fn is_quiet(&self, i: usize) -> bool {
        self.quiet.get(i).copied().unwrap_or(false)
    }

    /// Add `db` (one value per grid point) to the curve and its drawn points.
    pub fn add_db(&mut self, db: &[f64]) {
        let mut k = 0;
        for (i, &f) in self.freqs_hz.iter().enumerate() {
            self.uncalibrated_db[i] += db[i];
            if f >= self.f_lo {
                if let Some(p) = self.points.get_mut(k) {
                    p.y += db[i];
                }
                k += 1;
            }
        }
    }

    /// Store the Measure loop's per-band adjustment `adjust_db` (a value per
    /// [`flatfield_dsp::push::centres`] band) for the solver ONLY. The displayed plain
    /// measurement (`uncalibrated_db` and `points`) is never altered.
    pub fn adjust(&mut self, adjust_db: &[f64]) {
        let centres = flatfield_dsp::push::centres();
        if adjust_db.len() == centres.len() {
            self.adjust_db = adjust_db.to_vec();
        } else if adjust_db.is_empty() {
            self.adjust_db.clear();
        }
    }

    /// The curve given to the correction solver: the plain measurement plus
    /// [`Self::adjust_db`] interpolated onto [`Self::freqs_hz`] (straight lines between
    /// band centres on a log axis). Identical to [`Self::uncalibrated_db`] when
    /// `adjust_db` is empty.
    #[must_use]
    pub fn solver_uncalibrated_db(&self) -> Vec<f64> {
        let centres = flatfield_dsp::push::centres();
        if self.adjust_db.len() != centres.len() || self.adjust_db.iter().all(|&d| d == 0.0) {
            return self.uncalibrated_db.clone();
        }
        let at = |f: f64| {
            let k = centres.partition_point(|&c| c < f);
            if k == 0 {
                self.adjust_db[0]
            } else if k >= centres.len() {
                self.adjust_db[centres.len() - 1]
            } else {
                let t = (f / centres[k - 1]).log2() / (centres[k] / centres[k - 1]).log2();
                self.adjust_db[k - 1] + t * (self.adjust_db[k] - self.adjust_db[k - 1])
            }
        };
        self.freqs_hz
            .iter()
            .zip(&self.uncalibrated_db)
            .map(|(&f, &raw)| raw + at(f))
            .collect()
    }

    /// A working copy with [`Self::adjust_db`] applied to its values, for solver-side
    /// checks only (never drawn as the measured "before" curve).
    #[must_use]
    pub fn for_solver(&self, cal: Option<&Calibration>) -> Self {
        let mut out = self.clone();
        out.uncalibrated_db = self.solver_uncalibrated_db();
        out.apply_calibration(cal);
        out
    }

    /// Re-apply (or clear) microphone calibration on the cached smoothed curve.
    pub fn apply_calibration(&mut self, cal: Option<&Calibration>) {
        self.calibrated = cal.is_some();
        self.points.clear();
        self.points.reserve(self.freqs_hz.len());

        for (i, (&f, &raw)) in self.freqs_hz.iter().zip(&self.uncalibrated_db).enumerate() {
            let db = match cal {
                _ if self.is_quiet(i) => f64::NAN,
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
