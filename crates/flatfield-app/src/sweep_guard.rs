//! Volume changes after Level are noticed (AUDIO-4): every sweep of a spot is
//! compared with the first and the last of the same speaker (or all together) there,
//! so a slow creep adds up, and the first with what the Level step heard; an
//! unexplained rise, or a sweep that is itself over the ear limit, ends the run
//! before another sweep plays.
//!
//! Like is compared with like: each sweep's impulse response is already divided by
//! the level it played at and by the correction it played through, so what is left
//! is the speaker, room and microphone — what an amplifier knob changes. Different
//! spots, speakers and the all-together sweep are never compared with each other.

use crate::safe_level::{EAR_LIMIT_SPL, LevelReading, UNCALIBRATED_MARGIN_DB};
use flatfield_audio::spot::TOGETHER_LABEL;
use flatfield_audio::{MeasureError, MeasureResult, NOMINAL_SENSITIVITY_DBFS, VolumeChange};
use flatfield_audio::{SweepFilter, spl_from_dbfs};
use flatfield_cal::Calibration;
use flatfield_dsp::deconv::Ir;
use flatfield_dsp::refine::remove;

/// A rise this large is an amplifier change, dB: half the smallest change that
/// must be caught (12 dB), far over how closely two sweeps of one thing repeat (~1 dB).
pub const JUMP_DB: f64 = 6.0;
/// Octave bands the like-for-like comparison reads (every speaker plays them).
const MID_HZ: [f64; 5] = [250.0, 500.0, 1_000.0, 2_000.0, 4_000.0];
/// Octave bands the ear check reads (as the Level step does).
const EAR_HZ: [f64; 9] = [
    63.0, 125.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0,
];
/// The sweep's sine against a full-scale peak: rms is 3 dB under the peak.
const SINE_RMS_DB: f64 = 3.010_299_956_639_812;

/// How a sweep compares with the one it is checked against.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Verdict {
    Same,
    /// Louder by this much, dB: stop.
    Louder(f64),
    /// Quieter by this much, dB: not dangerous.
    Quieter(f64),
}

/// The pure comparison of two mid-band levels (dB).
#[must_use]
pub fn compare(before_db: f64, now_db: f64) -> Verdict {
    let d = now_db - before_db;
    if !d.is_finite() {
        Verdict::Same
    } else if d > JUMP_DB {
        Verdict::Louder(d)
    } else if d < -JUMP_DB {
        Verdict::Quieter(-d)
    } else {
        Verdict::Same
    }
}

/// Octave-band levels of `ir`'s magnitude response, dB (power mean over the octave).
fn octaves(ir: &Ir, centres: &[f64]) -> Vec<f64> {
    let n = ir.samples.len().next_power_of_two().max(1024);
    let spec = flatfield_dsp::fft::rfft(&ir.samples, n);
    let bin = ir.fs / n as f64;
    centres
        .iter()
        .map(|&fc| {
            let lo = ((fc / std::f64::consts::SQRT_2) / bin).ceil().max(1.0) as usize;
            let hi = (((fc * std::f64::consts::SQRT_2) / bin).floor() as usize).min(n / 2);
            if hi < lo {
                return f64::NAN;
            }
            let p = spec[lo..=hi].iter().map(|c| c.norm_sqr()).sum::<f64>() / (hi - lo + 1) as f64;
            10.0 * p.max(1e-30).log10()
        })
        .collect()
}

fn median(mut v: Vec<f64>) -> f64 {
    v.retain(|x| x.is_finite());
    if v.is_empty() {
        return f64::NAN;
    }
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// One spot's guard: the Level step's expectation and each speaker's first and last
/// sweep there.
#[derive(Clone, Debug)]
pub struct Guard {
    /// What Level heard per [`MID_HZ`] band, as a transfer level ([`octaves`]' scale;
    /// NaN where it read nothing).
    level_db: Vec<f64>,
    /// Speakers Level played at once: one alone is expected about 3 dB per halving
    /// under them (their sum, as rooms add speakers' sound by power).
    speakers: usize,
    /// Per speaker: its first and its last sweep here, per [`MID_HZ`] band.
    seen: Vec<(String, Vec<f64>, Vec<f64>)>,
    sensitivity: f64,
    ear_limit: f64,
    cal: Option<Calibration>,
}

impl Guard {
    /// `level_dbfs` is the measuring level Level's reading is for; Level played on
    /// all `speakers` at once.
    #[must_use]
    pub fn new(
        reading: Option<&LevelReading>,
        cal: Option<&Calibration>,
        level_dbfs: f64,
        speakers: usize,
    ) -> Self {
        let trusted = reading.is_some_and(|r| r.calibrated);
        let sensitivity = cal
            .and_then(Calibration::sensitivity_dbfs_at_94)
            .filter(|_| trusted)
            .unwrap_or(NOMINAL_SENSITIVITY_DBFS);
        // SPL = transfer + level − 3 dB (rms) − sensitivity + 94, so back again.
        let level_db = MID_HZ
            .iter()
            .map(|f| {
                let spl = reading.and_then(|r| r.bands.iter().find(|b| b.0 == *f));
                spl.map_or(f64::NAN, |(_, spl)| {
                    spl - spl_from_dbfs(0.0, sensitivity) - level_dbfs + SINE_RMS_DB
                })
            })
            .collect();
        Self {
            level_db,
            speakers: speakers.max(1),
            seen: Vec::new(),
            sensitivity,
            ear_limit: EAR_LIMIT_SPL - if trusted { 0.0 } else { UNCALIBRATED_MARGIN_DB },
            cal: cal.cloned(),
        }
    }

    /// Check one sweep of `label` that played at `played_dbfs` through `filter`.
    ///
    /// # Errors
    ///
    /// [`MeasureError::VolumeChanged`]: how the volume changed.
    pub fn check(
        &mut self,
        label: &str,
        m: &MeasureResult,
        filter: Option<&SweepFilter>,
        played_dbfs: f64,
    ) -> Result<(), MeasureError> {
        let raw = filter.map_or_else(|| m.ir.clone(), |f| remove(&m.ir, &f.filters, f.gain_db));
        self.check_irs(label, &m.ir, &raw, played_dbfs)
            .map(|_| ())
            .map_err(|(why, _)| MeasureError::VolumeChanged(why))
    }

    /// [`Self::check`] on the sweep as heard (`through`, the correction in it) and the
    /// speaker alone (`raw`): what it read, and the sentence to stop with if any.
    ///
    /// # Errors
    ///
    /// How the volume changed, with what it read.
    pub fn check_irs(
        &mut self,
        label: &str,
        through: &Ir,
        raw: &Ir,
        played_dbfs: f64,
    ) -> Result<Seen, (VolumeChange, Seen)> {
        let at_ear = octaves(through, &EAR_HZ)
            .iter()
            .zip(EAR_HZ)
            .map(|(db, f)| {
                let cal = self.cal.as_ref().map_or(0.0, |c| c.correction_db(f));
                spl_from_dbfs(db + played_dbfs - SINE_RMS_DB, self.sensitivity) - cal
            })
            .fold(f64::NEG_INFINITY, f64::max);
        // A sample that is not a number reads as nothing at all: never safe (N10).
        let finite = through
            .samples
            .iter()
            .chain(&raw.samples)
            .all(|v| v.is_finite());
        let at_ear = if finite { at_ear } else { f64::NAN };
        let now = octaves(raw, &MID_HZ);
        let earlier = self.seen.iter().position(|(l, ..)| l == label);
        // The rise over each sweep this one is compared with, dB.
        let rises: Vec<f64> = match earlier {
            Some(i) => {
                let (_, first, last) = &mut self.seen[i];
                let m = median(now.clone());
                let r = vec![m - median(first.clone()), m - median(last.clone())];
                *last = now;
                r
            }
            None => {
                self.seen
                    .push((label.to_string(), now.clone(), now.clone()));
                let alone = if label == TOGETHER_LABEL {
                    0.0
                } else {
                    10.0 * (self.speakers as f64).log10()
                };
                let rise = median(now) - median(self.level_db.iter().map(|l| l - alone).collect());
                Some(rise).filter(|d| d.is_finite()).into_iter().collect()
            }
        };
        let rise = rises.iter().copied().reduce(f64::max);
        let seen = Seen {
            at_ear,
            ear_limit: self.ear_limit,
            change_db: rise,
        };
        // A level that is not a number is never a safe one.
        if at_ear.is_nan() || at_ear > self.ear_limit || !played_dbfs.is_finite() {
            return Err((VolumeChange::TooLoud, seen));
        }
        // Quieter than the first sweep or the last one: a slow creep counts too (N9).
        let fall = rises.iter().copied().reduce(f64::min);
        match (rise.map(|r| compare(0.0, r)), fall.map(|r| compare(0.0, r))) {
            (Some(Verdict::Louder(_)), _) => Err((VolumeChange::Louder, seen)),
            // Not dangerous, but takes either side of it must not be combined (a
            // speaker quieter than Level heard them all together is just weaker here).
            (_, Some(Verdict::Quieter(_))) if earlier.is_some() => {
                Err((VolumeChange::Quieter, seen))
            }
            _ => Ok(seen),
        }
    }
}

/// What one sweep read.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Seen {
    /// Its loudest octave band at the ear, dB SPL (sine-equivalent).
    pub at_ear: f64,
    pub ear_limit: f64,
    /// Its rise over the sweep (or Level reading) it was compared with, dB.
    pub change_db: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rises_over_six_db_stop_drops_and_small_moves_do_not() {
        assert_eq!(compare(-40.0, -40.0 + 12.0), Verdict::Louder(12.0));
        assert_eq!(compare(-40.0, -20.0), Verdict::Louder(20.0));
        assert_eq!(compare(-40.0, -35.0), Verdict::Same);
        assert_eq!(compare(-40.0, -52.0), Verdict::Quieter(12.0));
        assert_eq!(compare(f64::NAN, -10.0), Verdict::Same);
    }

    fn delta(a: f64) -> Ir {
        let mut samples = vec![0.0; 4096];
        samples[0] = a;
        Ir {
            samples,
            fs: 48_000.0,
            t0: 0.0,
        }
    }

    /// 2.4-F3: +5 dB a sweep never rises 6 over the last, but the third is 10 over the
    /// first.
    #[test]
    fn a_slow_creep_adds_up() {
        let mut g = Guard::new(None, None, -40.0, 2);
        let mut sweep = |db: f64| {
            let ir = delta(1e-3 * 10f64.powf(db / 20.0));
            g.check_irs("Left", &ir, &ir, -40.0).map_err(|e| e.0)
        };
        assert!(sweep(0.0).is_ok() && sweep(5.0).is_ok());
        assert_eq!(sweep(10.0), Err(VolumeChange::Louder));
        // N9: and -5 dB a sweep is caught once it is 10 under the first.
        let mut g = Guard::new(None, None, -40.0, 2);
        let mut sweep = |db: f64| {
            let ir = delta(1e-3 * 10f64.powf(db / 20.0));
            g.check_irs("Left", &ir, &ir, -40.0).map_err(|e| e.0)
        };
        assert!(sweep(0.0).is_ok() && sweep(-5.0).is_ok());
        assert_eq!(sweep(-10.0), Err(VolumeChange::Quieter));
    }

    /// 2.4-F4: a played level that is not a number stops.
    #[test]
    fn a_level_that_is_not_a_number_stops() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut g = Guard::new(None, None, -40.0, 2);
            let r = g.check_irs("Left", &delta(1e-3), &delta(1e-3), bad);
            assert_eq!(r.map_err(|e| e.0), Err(VolumeChange::TooLoud), "{bad}");
        }
        // N10: a sample that is not a number read as -202 dB and passed.
        let mut nan = delta(10f64.powf(-0.5));
        nan.samples[7] = f64::NAN;
        let mut g = Guard::new(None, None, -11.0, 2);
        let r = g.check_irs("Left", &nan, &nan, -11.0);
        assert_eq!(r.map_err(|e| e.0), Err(VolumeChange::TooLoud));
    }

    /// With no Level reading to compare with, only the ear rule can stop a sweep: a
    /// flat 0 dB transfer at −11 dBFS reads 98 dB on the nominal mic, over its 79.
    #[test]
    fn a_sweep_over_the_ear_limit_stops_without_any_jump() {
        let mut g = Guard::new(None, None, -11.0, 2);
        let quiet = g.check_irs("Left", &delta(1e-3), &delta(1e-3), -11.0);
        assert!(
            quiet.is_ok_and(|s| (s.at_ear - 38.0).abs() < 1.0),
            "{quiet:?}"
        );
        let loud = g.check_irs("Right", &delta(1.0), &delta(1.0), -11.0);
        let Err((why, seen)) = loud else {
            panic!("{loud:?}")
        };
        assert_eq!(why, VolumeChange::TooLoud);
        assert!(
            (seen.at_ear - 98.0).abs() < 1.0 && seen.change_db.is_none(),
            "{seen:?}"
        );
    }
}
