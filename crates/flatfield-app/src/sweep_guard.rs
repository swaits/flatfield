//! Volume changes after Level are noticed (AUDIO-4): every sweep of a spot is
//! compared with the one before it of the same speaker (or all together), and the
//! first with what the Level step heard; an unexplained rise, or a sweep that is
//! itself over the ear limit, ends the run before another sweep plays.
//!
//! Like is compared with like: each sweep's impulse response is already divided by
//! the level it played at and by the correction it played through, so what is left
//! is the speaker, room and microphone — what an amplifier knob changes. Different
//! spots, speakers and the all-together sweep are never compared with each other.

use crate::safe_level::{EAR_LIMIT_SPL, LevelReading, UNCALIBRATED_MARGIN_DB};
use flatfield_audio::spot::TOGETHER_LABEL;
use flatfield_audio::{AudioError, MeasureError, MeasureResult, NOMINAL_SENSITIVITY_DBFS};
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

/// Shown when a sweep came back louder than the one before it, or than Level heard.
pub const LOUDER: &str = "The sound got louder since the volume was checked, so measuring \
     stopped. Go back to Level and check the volume again.";
/// Shown when a sweep came back much quieter: earlier and later takes are not mixed.
pub const QUIETER: &str = "The sound got quieter since the volume was checked, so measuring \
     stopped. Go back to Level and check the volume again.";
/// Shown when a sweep was itself too loud.
pub const TOO_LOUD: &str = "That sweep was too loud for your ears, so measuring stopped. Go \
     back to Level, turn the volume down and check it again.";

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

/// The level of a speaker's transfer (correction already divided out), dB.
#[must_use]
pub fn mid_db(raw: &Ir) -> f64 {
    median(octaves(raw, &MID_HZ))
}

/// One spot's guard: the Level step's expectation and each speaker's last sweep.
#[derive(Clone, Debug)]
pub struct Guard {
    /// What Level heard, as a transfer level ([`mid_db`]'s scale).
    level_db: Option<f64>,
    /// Speakers Level played at once: one alone is expected about 3 dB per halving
    /// under them (their sum, as rooms add speakers' sound by power).
    speakers: usize,
    last: Vec<(String, f64)>,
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
        let level_db = reading.map(|r| {
            let mid: Vec<f64> = r
                .bands
                .iter()
                .filter(|(f, _)| MID_HZ.contains(f))
                .map(|(_, spl)| spl - spl_from_dbfs(0.0, sensitivity) - level_dbfs + SINE_RMS_DB)
                .collect();
            median(mid)
        });
        Self {
            level_db: level_db.filter(|v| v.is_finite()),
            speakers: speakers.max(1),
            last: Vec::new(),
            sensitivity,
            ear_limit: EAR_LIMIT_SPL - if trusted { 0.0 } else { UNCALIBRATED_MARGIN_DB },
            cal: cal.cloned(),
        }
    }

    /// Check one sweep of `label` that played at `played_dbfs` through `filter`.
    ///
    /// # Errors
    ///
    /// The plain reason to stop: [`TOO_LOUD`] or [`LOUDER`].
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
            .map_err(|(why, _)| MeasureError::Audio(AudioError::NotDirect(why.into())))
    }

    /// [`Self::check`] on the sweep as heard (`through`, the correction in it) and the
    /// speaker alone (`raw`): what it read, and the sentence to stop with if any.
    ///
    /// # Errors
    ///
    /// [`TOO_LOUD`] or [`LOUDER`], with what it read.
    pub fn check_irs(
        &mut self,
        label: &str,
        through: &Ir,
        raw: &Ir,
        played_dbfs: f64,
    ) -> Result<Seen, (&'static str, Seen)> {
        let at_ear = octaves(through, &EAR_HZ)
            .iter()
            .zip(EAR_HZ)
            .map(|(db, f)| {
                let cal = self.cal.as_ref().map_or(0.0, |c| c.correction_db(f));
                spl_from_dbfs(db + played_dbfs - SINE_RMS_DB, self.sensitivity) - cal
            })
            .fold(f64::NEG_INFINITY, f64::max);
        let now = mid_db(raw);
        let earlier = self.last.iter().position(|(l, _)| l == label);
        let before = match earlier {
            Some(i) => Some(std::mem::replace(&mut self.last[i].1, now)),
            None => {
                self.last.push((label.to_string(), now));
                let alone = if label == TOGETHER_LABEL {
                    0.0
                } else {
                    10.0 * (self.speakers as f64).log10()
                };
                self.level_db.map(|l| l - alone)
            }
        };
        let seen = Seen {
            at_ear,
            ear_limit: self.ear_limit,
            change_db: before.map(|b| now - b),
        };
        if at_ear > self.ear_limit {
            return Err((TOO_LOUD, seen));
        }
        match before.map(|b| compare(b, now)) {
            Some(Verdict::Louder(_)) => Err((LOUDER, seen)),
            // Not dangerous, but takes either side of it must not be combined (a
            // speaker quieter than Level heard them all together is just weaker here).
            Some(Verdict::Quieter(_)) if earlier.is_some() => Err((QUIETER, seen)),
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

/// True when a run ended because the volume changed since Level.
#[must_use]
pub fn is_volume_stop(err: &MeasureError) -> bool {
    matches!(err, MeasureError::Audio(AudioError::NotDirect(m)) if m == LOUDER || m == QUIETER || m == TOO_LOUD)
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

    /// With no Level reading to compare with, only the ear rule can stop a sweep: a
    /// flat 0 dB transfer at −11 dBFS reads 98 dB on the nominal mic, over its 79.
    #[test]
    fn a_sweep_over_the_ear_limit_stops_without_any_jump() {
        let delta = |a: f64| {
            let mut samples = vec![0.0; 4096];
            samples[0] = a;
            Ir {
                samples,
                fs: 48_000.0,
                t0: 0.0,
            }
        };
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
        assert_eq!(why, TOO_LOUD);
        assert!(
            (seen.at_ear - 98.0).abs() < 1.0 && seen.change_db.is_none(),
            "{seen:?}"
        );
    }
}
