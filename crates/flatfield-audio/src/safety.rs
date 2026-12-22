//! Output safety (SPEC §11): a hard peak ceiling enforced on every output
//! sample, a ramp-up from silence, and a stop handle that silences output
//! within one callback period with a short fade.
//!
//! [`SafetyProcessor`] lives inside the playback callback (or the fake
//! backend's render loop). `process` never allocates or locks.

use crate::dbfs_to_linear;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Default hard output ceiling, dBFS peak (SPEC §11).
pub const DEFAULT_CEILING_DBFS: f64 = -10.0;
/// Default ramp-up from silence at the start of a run, samples at 48 kHz.
pub const DEFAULT_RAMP_UP_SAMPLES: usize = 480; // 10 ms
/// Default stop fade length, samples at 48 kHz.
pub const DEFAULT_FADE_OUT_SAMPLES: usize = 240; // 5 ms

/// A requested peak in dBFS, bounded by the ceiling and full scale. Invalid
/// inputs mean silence (-∞ dBFS), even when only one operand is NaN.
pub fn playback_dbfs(level: f64, ceiling: f64) -> f64 {
    if level.is_finite() && ceiling.is_finite() {
        level.min(ceiling).min(0.0)
    } else {
        f64::NEG_INFINITY
    }
}

/// Cloneable panic-stop flag, usable from a UI (or signal-handler) thread.
///
/// Calling [`StopHandle::stop`] makes the playback path fade to silence
/// within one callback period and ends the run.
#[derive(Clone, Debug, Default)]
pub struct StopHandle {
    flag: Arc<AtomicBool>,
}

impl StopHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// Request an immediate stop.
    pub fn stop(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    pub fn is_stopped(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

/// Per-sample output safety: ramp-up, hard ceiling clamp, stop fade.
///
/// State is plain counters; no allocation or locking in [`Self::process`].
#[derive(Clone, Debug)]
pub struct SafetyProcessor {
    ceiling: f32,
    ramp_up: usize,
    fade_out: usize,
    pos: usize,
    fade_left: Option<usize>,
    stop: StopHandle,
}

impl SafetyProcessor {
    /// New processor with the given peak ceiling (dBFS) and default
    /// ramp/fade lengths. The ceiling is clamped to at most 0 dBFS.
    pub fn new(ceiling_dbfs: f64, stop: StopHandle) -> Self {
        Self::with_ramps(
            ceiling_dbfs,
            stop,
            DEFAULT_RAMP_UP_SAMPLES,
            DEFAULT_FADE_OUT_SAMPLES,
        )
    }

    pub fn with_ramps(
        ceiling_dbfs: f64,
        stop: StopHandle,
        ramp_up_samples: usize,
        fade_out_samples: usize,
    ) -> Self {
        Self {
            ceiling: dbfs_to_linear(playback_dbfs(0.0, ceiling_dbfs)) as f32,
            ramp_up: ramp_up_samples.max(1),
            fade_out: fade_out_samples.max(1),
            pos: 0,
            fade_left: None,
            stop,
        }
    }

    /// Linear peak ceiling.
    pub fn ceiling(&self) -> f32 {
        self.ceiling
    }

    /// Apply ramp-up, ceiling and stop fade to `buf` in place.
    ///
    /// The stop flag is checked once per call (per callback period); once
    /// set, this and following buffers fade to silence over the fade length
    /// and stay silent.
    pub fn process(&mut self, buf: &mut [f32]) {
        if self.fade_left.is_none() && self.stop.is_stopped() {
            self.fade_left = Some(self.fade_out);
        }
        for s in buf.iter_mut() {
            let ramp = if self.pos < self.ramp_up {
                // Raised-cosine ramp from silence.
                let x = self.pos as f32 / self.ramp_up as f32;
                0.5 - 0.5 * (std::f32::consts::PI * x).cos()
            } else {
                1.0
            };
            self.pos = self.pos.saturating_add(1);
            let fade = match self.fade_left {
                None => 1.0,
                Some(0) => 0.0,
                Some(n) => {
                    let g = n as f32 / self.fade_out as f32;
                    self.fade_left = Some(n - 1);
                    g * g
                }
            };
            let v = *s * ramp * fade;
            *s = if v.is_finite() {
                v.clamp(-self.ceiling, self.ceiling)
            } else {
                0.0
            };
        }
    }

    /// True once the stop fade has fully decayed to silence.
    pub fn is_silent_after_stop(&self) -> bool {
        self.fade_left == Some(0)
    }
}

/// Hard-clamp `samples` (f64) to the peak ceiling in dBFS. Convenience for
/// preparing a stimulus offline; the live path uses [`SafetyProcessor`].
pub fn apply_ceiling(samples: &mut [f64], ceiling_dbfs: f64) {
    let c = dbfs_to_linear(playback_dbfs(0.0, ceiling_dbfs));
    for s in samples.iter_mut() {
        *s = if s.is_finite() { s.clamp(-c, c) } else { 0.0 };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_numbers_silence_every_output_path() {
        use crate::{
            FakeBackend, LevelRamp, LoopStreamRequest, MeasureRequest, measure, measure::play_takes,
        };
        let be = FakeBackend::with_closure(|_| panic!("invalid level reached playback"));
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut live = [1.0; 8];
            SafetyProcessor::with_ramps(bad, StopHandle::new(), 1, 4).process(&mut live);
            assert_eq!(live, [0.0; 8]);
            let mut offline = [1.0, -1.0];
            apply_ceiling(&mut offline, bad);
            assert_eq!(offline, [0.0; 2]);
            for (level, ceiling) in [(0.0, bad), (bad, -10.0)] {
                let mut req = MeasureRequest::new("o", "i");
                req.level_dbfs = level;
                req.ceiling_dbfs = ceiling;
                let mut noise = crate::LevelRequest::new("o", "i");
                noise.digital_dbfs = level;
                noise.ceiling_dbfs = ceiling;
                assert!(crate::run_level(&be, noise, &mut |_| {}).is_err());
                assert!(measure(&be, req.clone()).is_err());
                assert!(play_takes(&be, req, &[], 2, None).is_err());
                let ramp = LevelRamp::new(70.0, ceiling).with_start(level);
                assert_eq!(ramp.current_gain(), 0.0);
            }
            assert_eq!(LevelRamp::new(bad, -10.0).current_gain(), 0.0);
            let mut ramp = LevelRamp::new(70.0, -10.0);
            ramp.update(bad, -10.0);
            assert_eq!(ramp.current_gain(), 0.0);
            let req = LoopStreamRequest::new(vec![0.5], 48000);
            req.set_quieter_db(bad);
            assert_eq!(req.gain(), 0.0);
        }
    }

    #[test]
    fn ceiling_clamps_every_sample() {
        let stop = StopHandle::new();
        let mut p = SafetyProcessor::with_ramps(-10.0, stop, 1, 4);
        let mut buf = [1.0f32, -1.0, 0.5, -2.0];
        p.process(&mut buf);
        p.process(&mut buf); // past ramp
        let c = dbfs_to_linear(-10.0) as f32;
        assert!(buf.iter().all(|s| s.abs() <= c + 1e-7), "{buf:?}");
    }

    #[test]
    fn nonfinite_samples_are_silent_offline_and_live() {
        let mut offline = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.1];
        let mut live = offline.map(|x| x as f32);
        let mut p = SafetyProcessor::with_ramps(-10.0, StopHandle::new(), 1, 4);
        p.process(&mut live);
        apply_ceiling(&mut offline, -10.0);
        assert_eq!(live, [0.0, 0.0, 0.0, 0.1]);
        assert_eq!(offline, [0.0, 0.0, 0.0, 0.1]);
    }

    #[test]
    fn ramp_up_starts_from_silence() {
        let stop = StopHandle::new();
        let mut p = SafetyProcessor::with_ramps(0.0, stop, 100, 4);
        let mut buf = [0.5f32; 100];
        p.process(&mut buf);
        assert!(buf[0].abs() < 1e-6);
        assert!(buf[99] < 0.5 && buf[99] > 0.49);
        let mut buf2 = [0.5f32; 4];
        p.process(&mut buf2);
        assert!(buf2.iter().all(|&s| (s - 0.5).abs() < 1e-7));
    }

    #[test]
    fn stop_fades_to_silence_and_stays() {
        let stop = StopHandle::new();
        let mut p = SafetyProcessor::with_ramps(0.0, stop.clone(), 1, 8);
        let mut buf = [0.5f32; 4];
        p.process(&mut buf);
        buf = [0.5f32; 4];
        p.process(&mut buf);
        assert!(buf.iter().all(|&s| s == 0.5));
        stop.stop();
        let mut all = Vec::new();
        for _ in 0..4 {
            let mut b = [0.5f32; 4];
            p.process(&mut b);
            all.extend(b);
        }
        assert!(all[0] <= 0.5);
        assert!(all.windows(2).all(|w| w[1] <= w[0] + 1e-7), "{all:?}");
        assert!(all[8..].iter().all(|&s| s == 0.0));
        assert!(p.is_silent_after_stop());
    }

    #[test]
    fn apply_ceiling_f64() {
        let mut v = vec![-1.0, 0.1, 1.0];
        apply_ceiling(&mut v, -20.0);
        assert!(v.iter().all(|s| s.abs() <= 0.1 + 1e-12));
    }
}
