//! Level-step decision logic (SPEC §4 step 4). Pure: no I/O.
//!
//! The person turns their own volume control; this module only decides what to
//! tell them. Inputs are per-octave-band readings in dB SPL (cal-corrected) of
//! a band-limited test signal played at one fixed digital level, plus the
//! per-band room noise recorded in silence first.
//!
//! # Decision rule
//!
//! For each band, the speaker's own signal is the reading with the noise power
//! subtracted. Then:
//!
//! 1. A band is **measurable** when its reading is at least
//!    [`MEASURABLE_DB`] (3 dB) above that band's noise.
//! 2. A measurable band is **in range** when its signal is within
//!    [`LevelTargets::out_of_range_db`] (20 dB) of the loudest band. Bands
//!    further down (a laptop with no bass, a tweeter-less speaker at 16 kHz) are
//!    outside the speaker's range: they are ignored, never reported as "too
//!    quiet", so the person is never told to turn up forever.
//! 3. The **reading** shown to the person is the median signal of the in-range
//!    bands (one octave band, dB SPL), compared with
//!    [`LevelTargets::target_spl`].
//! 4. The volume change `d` (dB) must satisfy two limits:
//!    - **upper**: `loudest + d <= max_band_spl` (protects drivers, keeps
//!      distortion low). A crossover bump or resonance therefore limits the
//!      level, not the median.
//!    - **lower**: every in-range band must clear its noise by
//!      [`LevelTargets::min_snr_db`] (30 dB). A 2^18 log sweep adds substantial
//!      deconvolution gain on top of this band SNR, so 30 dB here leaves the
//!      measured response well clear of the noise.
//! 5. If `lower > upper`, both cannot be met. If the band that cannot clear the
//!    noise is a core band (250 Hz–4 kHz, which every speaker plays), the room
//!    is too loud ([`Instruction::RoomTooLoud`]). Otherwise safety wins: the
//!    person is steered to the upper limit and told which band will be noisy
//!    ([`Instruction::CantMeetBoth`]).
//! 6. Otherwise `d = clamp(target - reading, lower, upper)`. The instruction
//!    is [`Instruction::Good`] when `|d| <= good_enter_db` (1 dB), and stays
//!    Good until `|d| > good_exit_db` (2 dB): hysteresis so the instruction
//!    does not flicker while the person holds the knob still.
//!
//! Levels are per octave band. A flat speaker with every band at 70 dB SPL
//! reads about 79 dB on a broadband SPL meter.

/// A band is measurable when its reading is this far above its noise (dB).
pub const MEASURABLE_DB: f64 = 3.0;

/// Core bands every speaker plays (Hz, inclusive). Noise problems here mean
/// the room, not the speaker, is the limit.
pub const CORE_BAND_HZ: (f64, f64) = (250.0, 4_000.0);

/// Nominal octave-band centres (Hz).
pub const OCTAVE_CENTERS_HZ: [f64; 10] = [
    31.5, 63.0, 125.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0,
];

/// Octave-band centres inside a sweep band `[f1, f2]`: each band's edges
/// (`fc/√2`, `fc·√2`) may overhang the sweep by at most 15 %.
#[must_use]
pub fn band_centers(f1: f64, f2: f64) -> Vec<f64> {
    use std::f64::consts::SQRT_2;
    OCTAVE_CENTERS_HZ
        .iter()
        .copied()
        .filter(|&fc| fc / SQRT_2 >= 0.85 * f1 && fc * SQRT_2 <= 1.15 * f2)
        .collect()
}

/// Per-scenario level targets (dB SPL per octave band).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LevelTargets {
    /// Wanted median in-range band level.
    pub target_spl: f64,
    /// Loudest band may not exceed this.
    pub max_band_spl: f64,
    /// Every in-range band must clear its noise by this.
    pub min_snr_db: f64,
    /// Bands more than this far below the loudest are outside the speaker's range.
    pub out_of_range_db: f64,
    /// Enter Good when the needed change is within this (dB).
    pub good_enter_db: f64,
    /// Leave Good when the needed change exceeds this (dB).
    pub good_exit_db: f64,
}

impl LevelTargets {
    /// Laptop / desktop nearfield: ~70 dB at the head.
    #[must_use]
    pub const fn nearfield() -> Self {
        Self {
            target_spl: 70.0,
            max_band_spl: 76.0,
            min_snr_db: 30.0,
            out_of_range_db: 20.0,
            good_enter_db: 1.0,
            good_exit_db: 2.0,
        }
    }

    /// Rooms, home theater, car: ~75 dB at the seat.
    #[must_use]
    pub const fn room() -> Self {
        Self {
            target_spl: 75.0,
            max_band_spl: 81.0,
            ..Self::nearfield()
        }
    }

    /// The amber target window shown on the meter (`target ± good_exit_db`).
    #[must_use]
    pub fn window(&self) -> (f64, f64) {
        (
            self.target_spl - self.good_exit_db,
            self.target_spl + self.good_exit_db,
        )
    }
}

/// One band's live reading.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BandReading {
    pub center_hz: f64,
    /// Measured level while the band plays, dB SPL (includes noise).
    pub level_spl: f64,
    /// Room noise in this band, dB SPL, from the silence recording.
    pub noise_spl: f64,
}

/// What to tell the person.
#[derive(Clone, Debug, PartialEq)]
pub enum Instruction {
    /// Turn the volume up by about `by_db`.
    TurnUp { by_db: f64 },
    /// Turn the volume down by about `by_db`.
    TurnDown { by_db: f64 },
    /// Leave it there.
    Good,
    /// Both limits cannot be met; the level is held at the safe limit.
    CantMeetBoth { reason: String },
    /// The room noise is too high to measure well at a safe level.
    RoomTooLoud,
}

impl Instruction {
    /// One plain instruction line for the UI.
    #[must_use]
    pub fn plain(&self) -> String {
        match self {
            Self::TurnUp { by_db } if *by_db >= 6.0 => "Turn it up".to_string(),
            Self::TurnUp { .. } => "Turn it up a little".to_string(),
            Self::TurnDown { by_db } if *by_db >= 6.0 => "Too loud — turn it down".to_string(),
            Self::TurnDown { .. } => "Too loud — turn it down a little".to_string(),
            Self::Good => "Good — leave it there".to_string(),
            Self::CantMeetBoth { reason } => format!("Leave it there. {reason}"),
            Self::RoomTooLoud => {
                "The room is too loud to measure well. Turn off fans or wait for quiet.".to_string()
            }
        }
    }

    /// True when measuring at this setting will give a usable result.
    #[must_use]
    pub fn is_settled(&self) -> bool {
        matches!(self, Self::Good | Self::CantMeetBoth { .. })
    }
}

/// Per-band detail for the UI tiles.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BandStatus {
    pub center_hz: f64,
    /// Speaker signal with noise removed, dB SPL (`None` if not measurable).
    pub signal_spl: Option<f64>,
    pub noise_spl: f64,
    pub in_range: bool,
    /// Signal-to-noise, dB (`None` if not measurable).
    pub snr_db: Option<f64>,
    /// This band sets the upper (loudness) limit.
    pub loudest: bool,
}

/// A full assessment of one set of readings.
#[derive(Clone, Debug, PartialEq)]
pub struct LevelAssessment {
    pub instruction: Instruction,
    /// Median in-range band level, dB SPL (`None` if nothing is measurable yet).
    pub reading_spl: Option<f64>,
    pub bands: Vec<BandStatus>,
    /// Both limits hold at the current setting (every in-range band clears
    /// the noise and the loudest is under the maximum), so measuring here is
    /// usable even if the reading is short of the target (e.g. a laptop
    /// already at full volume).
    pub usable: bool,
}

fn is_core(fc: f64) -> bool {
    fc >= CORE_BAND_HZ.0 && fc <= CORE_BAND_HZ.1
}

fn power_sub_db(total: f64, noise: f64) -> f64 {
    let p = 10f64.powf(total / 10.0) - 10f64.powf(noise / 10.0);
    if p <= 0.0 {
        f64::NEG_INFINITY
    } else {
        10.0 * p.log10()
    }
}

fn band_label(fc: f64) -> String {
    if fc >= 1_000.0 {
        format!("{} kHz", fc / 1_000.0)
    } else {
        format!("{} Hz", fc.round())
    }
}

/// Before anything plays: is the room too loud even if the speaker reached
/// the maximum level in every core band?
#[must_use]
pub fn room_too_loud(noise: &[(f64, f64)], targets: &LevelTargets) -> bool {
    noise
        .iter()
        .any(|&(fc, n)| is_core(fc) && n > targets.max_band_spl - targets.min_snr_db)
}

/// Stateful judge: applies the decision rule with hysteresis on Good.
#[derive(Clone, Debug)]
pub struct LevelJudge {
    pub targets: LevelTargets,
    was_good: bool,
}

impl LevelJudge {
    #[must_use]
    pub fn new(targets: LevelTargets) -> Self {
        Self {
            targets,
            was_good: false,
        }
    }

    /// Assess one set of band readings.
    pub fn assess(&mut self, readings: &[BandReading]) -> LevelAssessment {
        let t = self.targets;
        let mut bands: Vec<BandStatus> = readings
            .iter()
            .map(|r| {
                let measurable = r.level_spl >= r.noise_spl + MEASURABLE_DB;
                let sig = measurable.then(|| power_sub_db(r.level_spl, r.noise_spl));
                BandStatus {
                    center_hz: r.center_hz,
                    signal_spl: sig,
                    noise_spl: r.noise_spl,
                    in_range: false,
                    snr_db: sig.map(|s| s - r.noise_spl),
                    loudest: false,
                }
            })
            .collect();

        let loudest = bands
            .iter()
            .enumerate()
            .filter_map(|(i, b)| b.signal_spl.map(|s| (i, s)))
            .max_by(|a, b| a.1.total_cmp(&b.1));
        let Some((loud_i, loud_spl)) = loudest else {
            self.was_good = false;
            return LevelAssessment {
                instruction: Instruction::TurnUp { by_db: 10.0 },
                reading_spl: None,
                bands,
                usable: false,
            };
        };
        bands[loud_i].loudest = true;
        for b in &mut bands {
            b.in_range = b
                .signal_spl
                .is_some_and(|s| s >= loud_spl - t.out_of_range_db);
        }

        let mut in_range: Vec<f64> = bands
            .iter()
            .filter(|b| b.in_range)
            .filter_map(|b| b.signal_spl)
            .collect();
        in_range.sort_by(f64::total_cmp);
        let n = in_range.len();
        let reading = if n % 2 == 1 {
            in_range[n / 2]
        } else {
            0.5 * (in_range[n / 2 - 1] + in_range[n / 2])
        };

        let upper = t.max_band_spl - loud_spl;
        let (lower, lower_fc) = bands
            .iter()
            .filter(|b| b.in_range)
            .map(|b| {
                (
                    b.noise_spl + t.min_snr_db - b.signal_spl.unwrap_or(f64::NEG_INFINITY),
                    b.center_hz,
                )
            })
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .unwrap_or((f64::NEG_INFINITY, 0.0));

        let core_fails = bands.iter().any(|b| {
            b.in_range
                && is_core(b.center_hz)
                && b.noise_spl + t.min_snr_db - b.signal_spl.unwrap_or(f64::NEG_INFINITY) > upper
        });
        let instruction = if lower > upper {
            if core_fails {
                self.was_good = false;
                Instruction::RoomTooLoud
            } else {
                self.steer(upper, || Instruction::CantMeetBoth {
                    reason: format!(
                        "Any louder and the {} band gets too loud, so the {} band will be a bit noisy.",
                        band_label(bands[loud_i].center_hz),
                        band_label(lower_fc)
                    ),
                })
            }
        } else {
            let d = (t.target_spl - reading).clamp(lower, upper);
            self.steer(d, || Instruction::Good)
        };

        LevelAssessment {
            instruction,
            reading_spl: Some(reading),
            bands,
            usable: lower <= 0.0 && upper >= 0.0,
        }
    }

    /// Turn `d` dB into an instruction with hysteresis around "settled".
    fn steer(&mut self, d: f64, settled: impl FnOnce() -> Instruction) -> Instruction {
        let limit = if self.was_good {
            self.targets.good_exit_db
        } else {
            self.targets.good_enter_db
        };
        if d.abs() <= limit {
            self.was_good = true;
            settled()
        } else {
            self.was_good = false;
            if d > 0.0 {
                Instruction::TurnUp { by_db: d }
            } else {
                Instruction::TurnDown { by_db: -d }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAPTOP_BANDS: [f64; 9] = [
        63.0, 125.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0,
    ];

    /// Readings from per-band speaker signal levels (`None` = nothing at all)
    /// over a flat noise floor.
    fn readings(signal: &[Option<f64>], noise: f64) -> Vec<BandReading> {
        LAPTOP_BANDS
            .iter()
            .zip(signal)
            .map(|(&fc, s)| BandReading {
                center_hz: fc,
                level_spl: match s {
                    Some(s) => 10.0 * (10f64.powf(s / 10.0) + 10f64.powf(noise / 10.0)).log10(),
                    None => noise,
                },
                noise_spl: noise,
            })
            .collect()
    }

    fn flat(level: f64) -> Vec<Option<f64>> {
        vec![Some(level); 9]
    }

    #[test]
    fn band_centers_clip_to_sweep() {
        assert_eq!(band_centers(50.0, 20_000.0), LAPTOP_BANDS.to_vec());
        assert_eq!(band_centers(15.0, 20_000.0).first(), Some(&31.5));
        assert_eq!(band_centers(10.0, 300.0), vec![31.5, 63.0, 125.0]);
    }

    #[test]
    fn flat_speaker_steers_to_target() {
        let mut j = LevelJudge::new(LevelTargets::nearfield());
        let a = j.assess(&readings(&flat(60.0), 25.0));
        assert!(
            matches!(a.instruction, Instruction::TurnUp { by_db } if (by_db - 10.0).abs() < 0.01)
        );
        let a = j.assess(&readings(&flat(70.3), 25.0));
        assert_eq!(a.instruction, Instruction::Good);
        assert!((a.reading_spl.unwrap() - 70.3).abs() < 0.01);
        let a = j.assess(&readings(&flat(78.0), 25.0));
        assert!(
            matches!(a.instruction, Instruction::TurnDown { by_db } if (by_db - 8.0).abs() < 0.01)
        );
    }

    /// The owner's real case: an 8" netbook with nothing below ~400 Hz. The
    /// bass bands must count as outside its range, so it is never told to turn
    /// up forever.
    #[test]
    fn netbook_without_bass_is_not_told_to_turn_up_forever() {
        let mut j = LevelJudge::new(LevelTargets::nearfield());
        // 63/125 Hz: nothing above the noise. 250 Hz: 25 dB down. 16 kHz: 12 dB down.
        let sig = |mid: f64| {
            vec![
                None,
                None,
                Some(mid - 25.0),
                Some(mid - 6.0),
                Some(mid),
                Some(mid + 1.0),
                Some(mid),
                Some(mid - 3.0),
                Some(mid - 12.0),
            ]
        };
        let a = j.assess(&readings(&sig(71.0), 25.0));
        assert_eq!(a.instruction, Instruction::Good, "{a:?}");
        assert!(!a.bands[0].in_range && !a.bands[1].in_range && !a.bands[2].in_range);
        assert!(a.bands[3].in_range && a.bands[8].in_range);
        // Even turned right up to the safe limit, still not asked for more.
        let mut j = LevelJudge::new(LevelTargets::nearfield());
        let a = j.assess(&readings(&sig(74.5), 25.0));
        assert!(
            matches!(a.instruction, Instruction::TurnDown { .. }),
            "{a:?}"
        );
    }

    /// A crossover bump makes the 2 kHz band 8 dB hot: that band, not the
    /// median, sets the level.
    #[test]
    fn hot_band_limits_level() {
        let t = LevelTargets::nearfield();
        let sig = |mid: f64| {
            let mut v = flat(mid);
            v[5] = Some(mid + 8.0);
            v
        };
        let mut j = LevelJudge::new(t);
        let a = j.assess(&readings(&sig(70.0), 25.0));
        assert!(
            matches!(a.instruction, Instruction::TurnDown { by_db } if (by_db - 2.0).abs() < 0.05),
            "{a:?}"
        );
        assert!(a.bands[5].loudest);
        // At median 68 the hot band sits exactly at the limit: Good, although
        // a flat speaker at 68 would be told to turn up.
        let mut j = LevelJudge::new(t);
        assert_eq!(
            j.assess(&readings(&sig(68.0), 25.0)).instruction,
            Instruction::Good
        );
        let mut j = LevelJudge::new(t);
        assert!(matches!(
            j.assess(&readings(&flat(68.0), 25.0)).instruction,
            Instruction::TurnUp { .. }
        ));
    }

    #[test]
    fn room_too_loud_before_and_during_playback() {
        let t = LevelTargets::nearfield();
        let noisy: Vec<(f64, f64)> = LAPTOP_BANDS.iter().map(|&f| (f, 55.0)).collect();
        assert!(room_too_loud(&noisy, &t));
        let quiet: Vec<(f64, f64)> = LAPTOP_BANDS.iter().map(|&f| (f, 30.0)).collect();
        assert!(!room_too_loud(&quiet, &t));
        let mut j = LevelJudge::new(t);
        let a = j.assess(&readings(&flat(70.0), 55.0));
        assert_eq!(a.instruction, Instruction::RoomTooLoud);
        assert!(a.instruction.plain().contains("too loud to measure"));
    }

    #[test]
    fn weak_edge_band_gives_cant_meet_both() {
        // 63 Hz is 18 dB down (in range) over a loud bass noise floor: it
        // cannot clear 30 dB of SNR before the mids reach the limit.
        let t = LevelTargets::nearfield();
        let mut r = readings(&flat(76.0), 25.0);
        r[0] = BandReading {
            center_hz: 63.0,
            level_spl: 10.0 * (10f64.powf(5.8) + 10f64.powf(4.5)).log10(),
            noise_spl: 45.0,
        };
        let mut j = LevelJudge::new(t);
        let a = j.assess(&r);
        match &a.instruction {
            Instruction::CantMeetBoth { reason } => assert!(reason.contains("63 Hz"), "{reason}"),
            other => panic!("expected CantMeetBoth, got {other:?}"),
        }
        assert!(a.instruction.is_settled());
    }

    #[test]
    fn hysteresis_keeps_good_steady() {
        let mut j = LevelJudge::new(LevelTargets::nearfield());
        // 71.5: needs -1.5, outside the 1 dB entry band.
        assert!(matches!(
            j.assess(&readings(&flat(71.5), 25.0)).instruction,
            Instruction::TurnDown { .. }
        ));
        assert_eq!(
            j.assess(&readings(&flat(70.8), 25.0)).instruction,
            Instruction::Good
        );
        // Drifting back to 71.5 / 71.9 stays Good (exit at 2 dB).
        assert_eq!(
            j.assess(&readings(&flat(71.5), 25.0)).instruction,
            Instruction::Good
        );
        assert_eq!(
            j.assess(&readings(&flat(71.9), 25.0)).instruction,
            Instruction::Good
        );
        assert!(matches!(
            j.assess(&readings(&flat(72.3), 25.0)).instruction,
            Instruction::TurnDown { .. }
        ));
    }

    #[test]
    fn silence_means_turn_up() {
        let mut j = LevelJudge::new(LevelTargets::nearfield());
        let a = j.assess(&readings(&[None; 9], 25.0));
        assert!(matches!(a.instruction, Instruction::TurnUp { .. }));
        assert_eq!(a.reading_spl, None);
    }
}
