//! The safe ceiling: how much louder than the measuring level the Measure loop may ever
//! play each band (owner 2026-12-05: "Allow louder but we need to have a safety mechanism
//! in there so we don't blow up somebody's speaker system or hurt their ears").
//!
//! The loop tests each boost at the louder test level: the
//! sweep louder by the correction's preamp cut, so a boosted band plays as much louder
//! than the plain sweep as its boost, and every other band no louder than the plain
//! sweep. No band may ever be driven past its safe ceiling, the lowest of:
//! - **hard**: [`push::CEILING_DB`] (12 dB), the most any band is ever boosted;
//! - **digital**: up to the output ceiling (10 dB under full scale) and no further;
//! - **ears**: the band's level at the listening spot, as the Level step read it, plus
//!   the drive stays at or under [`EAR_LIMIT_SPL`] (NIOSH's 8-hour exposure limit), with
//!   [`UNCALIBRATED_MARGIN_DB`] held back when the mic has no calibration file and the
//!   Level step's loudest allowed band assumed when there is no reading;
//! - **speaker**: a stepped probe ([`probe`]) before the first spot: the plain sweep
//!   [`push::STEP_DB`] louder each step, each band held at its last clean level from the
//!   first sign of rising distortion or compression on, up to the three caps above. A
//!   band's ceiling is the loudest the probe played it.
//!
//! Rationale and sources: docs/dsp-rationale.md, "Safe ceiling".

use crate::plot::{MeasuredCurve, NEARFIELD_F1_HZ};
use flatfield_audio::level::LevelUpdate;
use flatfield_audio::{MeasureError, MeasureRequest, MeasureResult, SweepFilter, SweepPreset};
use flatfield_cal::Calibration;
use flatfield_dsp::biquad::{Cascade, FilterSpec};
use flatfield_dsp::level::LevelTargets;
use flatfield_dsp::push::{self, Limits};
use flatfield_dsp::refine::remove;
use flatfield_dsp::stopping;
use flatfield_dsp::sweep::Sweep;

/// No band at the listening spot is played louder than this, dB SPL: NIOSH's
/// recommended exposure limit for a full 8-hour day (85 dBA), so even a whole day of
/// measuring at the ceiling stays within it; measuring takes minutes.
pub const EAR_LIMIT_SPL: f64 = 85.0;
/// Held back when the mic has no calibration file, dB: its sensitivity is a typical
/// figure, not this mic's.
pub use flatfield_audio::pipewire::UNCALIBRATED_MARGIN_DB;

/// Whether `input` names the microphone model `cal` is for: `Some(true)` positively,
/// `Some(false)` another miniDSP model, `None` unknown (any other name). A UMIK's
/// name holds "umik" and its number in any spelling ("Umik-2", "UMIK 2", "umik_2",
/// "UMIK2"); "U18dB" is a UMIK-1's card. A file with no model has no loudness to trust.
pub(crate) fn mic_match(cal: &Calibration, input: &str) -> Option<bool> {
    use flatfield_cal::MicModel;
    let Some(model) = cal.model() else {
        return Some(true);
    };
    let name = input.to_ascii_lowercase();
    let u18 = name
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|p| p == "u18db");
    let named = u18.then_some(MicModel::Umik1).or_else(|| {
        name.match_indices("umik").find_map(|(i, _)| {
            let mut rest = name[i + 4..].trim_start_matches(['-', '_', ' ']).chars();
            // "UMIK-200" is no UMIK-2 (N11).
            match (rest.next(), rest.next().filter(char::is_ascii_digit)) {
                (Some('1'), None) => Some(MicModel::Umik1),
                (Some('2'), None) => Some(MicModel::Umik2),
                _ => None,
            }
        })
    })?;
    Some(named == model)
}

/// How far the microphone's loudness is relied on, decided once, here, from the
/// calibration, the device's own description (its names, in order) and whether the
/// sound system checks its volume. The Level request carries it, so Level and what
/// Level records can never judge one microphone two ways (N3).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MicTrust {
    /// A calibrated microphone whose volume is checked: its sensitivity, RMS dBFS at
    /// 94 dB SPL.
    Calibrated(f64),
    /// Anything else: a typical sensitivity, and the uncalibrated margin.
    Nominal,
}

impl MicTrust {
    #[must_use]
    pub fn decide(cal: Option<&Calibration>, names: &[&str], volume_checked: bool) -> Self {
        cal.filter(|c| names.iter().find_map(|n| mic_match(c, n)) == Some(true))
            .and_then(trusted_sensitivity)
            .filter(|_| volume_checked)
            .map_or(Self::Nominal, Self::Calibrated)
    }
    #[must_use]
    pub fn is_calibrated(self) -> bool {
        matches!(self, Self::Calibrated(_))
    }
}

/// The serial number in `input` when it differs from `cal`'s (C2-F2): the file may be
/// another microphone of the same model.
pub(crate) fn other_serial(cal: &Calibration, input: &str) -> Option<String> {
    let want = cal.serial.as_deref()?.trim();
    let shown = input
        .split(|c: char| !c.is_ascii_digit())
        .find(|p| p.len() == 7 && (p.starts_with('7') || p.starts_with('8')))?;
    (shown != want).then(|| shown.to_string())
}

/// The mic's sensitivity (RMS dBFS at 94 dB SPL) when the loudness it reads can be
/// trusted; `None` makes the Level step take the uncalibrated path with its stricter
/// margin. Trusted: a UMIK-2 file on Linux, where the sound server is asked to show
/// the mic unmuted and at full volume before every run. A UMIK-1's absolute figure is
/// not established (see [`Calibration::sensitivity_dbfs_at_94`]), and on Mac and
/// Windows nothing yet checks the system's input volume, so those read as unknown.
#[must_use]
pub fn trusted_sensitivity(cal: &Calibration) -> Option<f64> {
    cal.sensitivity_dbfs_at_94()
        .filter(|_| cfg!(target_os = "linux"))
}

/// Whether the microphone's system volume must be at 100 % for the run: the app is
/// about to rely on its calibrated loudness. Other microphones have a margin
/// of [`UNCALIBRATED_MARGIN_DB`].
#[must_use]
pub fn needs_full_mic_volume(cal: Option<&Calibration>) -> bool {
    cal.is_some_and(|c| trusted_sensitivity(c).is_some())
}

/// The probe's step, dB.
pub const PROBE_STEP_DB: f64 = push::STEP_DB;
/// A held band's filter width (about two thirds of an octave, so the whole band is cut).
const HOLD_Q: f64 = 2.0;

/// What the Level step read at the listening spot: per band (Hz, dB SPL a full-level sine
/// reaches there at the measuring level, as the sweep does), and whether the mic has a
/// calibration file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LevelReading {
    pub bands: Vec<(f64, f64)>,
    pub calibrated: bool,
}

impl LevelReading {
    /// The bands the Level step's last reading `u` heard.
    #[must_use]
    pub fn from_update(u: &LevelUpdate, calibrated: bool) -> Self {
        Self {
            bands: u
                .bands
                .iter()
                .zip(&u.level_spl)
                .filter_map(|(&hz, l)| l.filter(|v| v.is_finite()).map(|v| (hz, v)))
                .collect(),
            calibrated,
        }
    }

    /// The reading nearest `f` (in octaves). A band that is not a number is no
    /// reading (C3-F2).
    fn spl_at(&self, f: f64) -> Option<f64> {
        self.bands
            .iter()
            .min_by(|a, b| (a.0 / f).log2().abs().total_cmp(&(b.0 / f).log2().abs()))
            .map(|b| b.1)
            .filter(|v| v.is_finite())
    }
}

/// What holds a band's ceiling where it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldBy {
    Hard,
    Digital,
    Ear,
    Speaker,
}

/// One speaker's safe ceiling, per [`push::centres`] band.
#[derive(Clone, Debug, PartialEq)]
pub struct Ceiling {
    pub label: String,
    /// The most any sweep may drive the band over the plain sweep, dB.
    pub db: Vec<f64>,
    pub held_by: Vec<HeldBy>,
    /// What the probe proved per band (clean and failed levels), the loop's start.
    pub probe: Limits,
}

impl Ceiling {
    /// The ceiling of the band nearest `f`.
    #[must_use]
    pub fn at(&self, f: f64) -> f64 {
        self.db[self.probe.band_of(f)]
    }

    /// The highest ceiling over the speaker's bands, dB: what the Level page states.
    #[must_use]
    pub fn most_db(&self) -> f64 {
        self.db.iter().copied().fold(0.0, f64::max)
    }
}

/// The digital room above the measuring level, dB.
#[must_use]
pub fn digital_db(base: &MeasureRequest) -> f64 {
    let level = flatfield_audio::safety::playback_dbfs(base.level_dbfs, base.ceiling_dbfs);
    if level.is_finite() {
        base.ceiling_dbfs.min(0.0) - level
    } else {
        0.0
    }
}

/// Per band, the ceiling before the speaker is probed: hard, digital and ears.
#[must_use]
pub fn pre_ceiling(
    reading: Option<&LevelReading>,
    base: &MeasureRequest,
) -> (Vec<f64>, Vec<HeldBy>) {
    let digital = digital_db(base);
    let none = LevelTargets::nearfield().max_band_spl;
    push::centres()
        .into_iter()
        .map(|c| {
            let spl = reading.and_then(|r| r.spl_at(c)).unwrap_or(none);
            let margin = if reading.is_some_and(|r| r.calibrated) {
                0.0
            } else {
                UNCALIBRATED_MARGIN_DB
            };
            let ear = (EAR_LIMIT_SPL - spl - margin).max(0.0);
            let mut out = (push::CEILING_DB, HeldBy::Hard);
            for (v, by) in [(digital, HeldBy::Digital), (ear, HeldBy::Ear)] {
                if v < out.0 {
                    out = (v, by);
                }
            }
            out
        })
        .unzip()
}

/// Five points across band `c` (its edges ±1/6 octave); the lowest band also down to
/// where the sweep starts, the highest up to where it ends.
fn band_points(c: f64, lowest: bool, highest: bool) -> Vec<f64> {
    let edge = 2f64.powf(1.0 / 6.0);
    let mut v: Vec<f64> = (0..5)
        .map(|k| c / edge * edge.powf(f64::from(k) / 2.0))
        .collect();
    if lowest {
        v.extend([10.0, 12.5, 16.0]);
    }
    if highest {
        v.extend([19_000.0, 20_000.0]);
    }
    v
}

/// Per band, how much harder a sweep through `f` (`None`: plain), `lift` dB louder,
/// drives it than the plain sweep, dB: the most across the band (the filters, their
/// gain and playback's clip-safety scale).
#[must_use]
pub fn drive_db(base: &MeasureRequest, f: Option<&SweepFilter>, lift: f64) -> Vec<f64> {
    let fs = f64::from(base.sample_rate);
    let (c, g) = match f {
        Some(f) => (
            Cascade::from_specs(&f.filters, fs),
            crate::measure_loop::played(base, f).gain_db,
        ),
        None => (Cascade::from_specs(&[], fs), 0.0),
    };
    let centres = push::centres();
    let last = centres.len() - 1;
    centres
        .iter()
        .enumerate()
        .map(|(b, &hz)| {
            band_points(hz, b == 0, b == last)
                .into_iter()
                .map(|p| 20.0 * c.response(p).norm().max(1e-12).log10())
                .fold(f64::NEG_INFINITY, f64::max)
                + g
                + lift
        })
        .collect()
}

/// How much louder to play a sweep through `f`: the louder test level
/// (its preamp cut taken back), but no band past `ceiling` and no further
/// than the digital room, dB (≥ 0).
#[must_use]
pub fn lift_db(base: &MeasureRequest, f: &SweepFilter, ceiling: &[f64]) -> f64 {
    let d = drive_db(base, Some(f), 0.0);
    if d.len() != ceiling.len() || !d.iter().chain(ceiling).all(|x| x.is_finite()) {
        return 0.0;
    }
    let room = d
        .iter()
        .zip(ceiling)
        .map(|(d, c)| c - d)
        .fold(f64::INFINITY, f64::min);
    (-f.gain_db).min(room).min(digital_db(base)).max(0.0)
}

/// The filter that plays every band at `want` (dB over the plain sweep) or under it when
/// the sweep is `lift` dB louder: a cut at each band that must stay lower.
fn hold_filter(base: &MeasureRequest, lift: f64, want: &[f64]) -> SweepFilter {
    let centres = push::centres();
    let mut f = SweepFilter {
        filters: Vec::new(),
        gain_db: 0.0,
    };
    for _ in 0..24 {
        let d = drive_db(base, Some(&f), lift);
        let over: Vec<(f64, f64)> = centres
            .iter()
            .zip(d.iter().zip(want))
            .filter(|(_, (d, w))| **d > **w + 0.02)
            .map(|(&c, (d, w))| (c, d - w))
            .collect();
        if over.is_empty() {
            break;
        }
        for (c, x) in over {
            f.filters.push(FilterSpec::Peaking {
                f0: c,
                q: HOLD_Q,
                gain_db: -(x + 0.05),
            });
        }
    }
    f
}

/// Plays one sweep with the request and filter given.
pub type PlaySweep<'a> =
    dyn FnMut(&MeasureRequest, Option<&SweepFilter>) -> Result<MeasureResult, MeasureError> + 'a;

/// Band levels of an IR at `centres`, dB.
fn levels(ir: &flatfield_dsp::deconv::Ir, centres: &[f64], preset: SweepPreset) -> Vec<f64> {
    let c = match preset {
        SweepPreset::Room => MeasuredCurve::from_ir_room(ir, None, NEARFIELD_F1_HZ),
        _ => MeasuredCurve::from_ir(ir, None),
    };
    // Too quiet to measure: the band's level is unknown (NaN), so nothing is learned there.
    let db: Vec<f64> = (0..c.freqs_hz.len())
        .map(|i| {
            if c.is_quiet(i) {
                f64::NAN
            } else {
                c.uncalibrated_db[i]
            }
        })
        .collect();
    stopping::band_levels(&c.freqs_hz, &db, centres)
}

/// Probe one speaker: the plain sweep, then [`PROBE_STEP_DB`] louder each step, each band
/// capped at `pre` (the hard, digital and ear ceiling); a band that distorts or
/// compresses (the Measure loop's own rule, [`Limits::learn`]) is held at its last clean
/// level from then on. Ends when no band can be played louder. `play` plays one sweep
/// with the request and filter given. The ceiling of each band is the loudest it was
/// played.
///
/// # Errors
///
/// Whatever `play` returns.
pub fn probe(
    label: &str,
    base: &MeasureRequest,
    pre: &[f64],
    pre_by: &[HeldBy],
    play: &mut PlaySweep<'_>,
) -> Result<Ceiling, MeasureError> {
    let fs = f64::from(base.sample_rate);
    let centres = push::centres();
    let n = centres.len();
    let thd_sweep = Sweep::new(base.preset.params(fs, 0.5));
    let m0 = play(base, None)?;
    let l0 = levels(&m0.ir, &centres, base.preset);
    // Harmonics too faint to measure with the plain sweep: any measurable distortion
    // over the limit later is new.
    let thd0: Vec<f64> = push::band_thd(&m0.ir, &m0.full, &thd_sweep, &centres)
        .into_iter()
        .map(|t| if t.is_finite() { t } else { 0.0 })
        .collect();
    let mut lim = Limits::new();
    let mut most = vec![0.0f64; n];
    let level = m0.effective_level_dbfs;
    let mut k = 0.0;
    while k < push::CEILING_DB - 1e-9 {
        k += PROBE_STEP_DB;
        let want: Vec<f64> = (0..n)
            .map(|b| {
                let x = &lim.bands[b];
                if x.bad_db.is_some() || x.suspect_db.is_some() {
                    x.clean_db
                } else {
                    k.min(pre[b])
                }
            })
            .collect();
        if (0..n).all(|b| want[b] <= most[b] + 0.25) {
            break;
        }
        let lift = want.iter().copied().fold(0.0, f64::max);
        let f = hold_filter(base, lift, &want);
        let drive = drive_db(base, Some(&f), lift);
        let mut r = base.clone();
        r.level_dbfs = level + lift;
        let m = play(&r, Some(&f))?;
        let l = levels(&remove(&m.ir, &f.filters, f.gain_db), &centres, base.preset);
        // A level change either way is the speaker not following what it was given:
        // compressing (a driver at its limit) or rattling (louder than played).
        let short: Vec<f64> = l0.iter().zip(&l).map(|(a, b)| (a - b).abs()).collect();
        let thd = push::band_thd(&m.ir, &m.full, &thd_sweep, &centres);
        lim.learn(&drive, &short, &thd, &thd0);
        for (m, d) in most.iter_mut().zip(&drive) {
            *m = m.max(*d);
        }
        if m.clipping {
            break;
        }
    }
    let held_by = (0..n)
        .map(|b| {
            if lim.bands[b].bad_db.is_some() || lim.bands[b].suspect_db.is_some() {
                HeldBy::Speaker
            } else {
                pre_by[b]
            }
        })
        .collect();
    let db: Vec<f64> = most.iter().map(|m| m.max(0.0)).collect();
    lim.set_ceiling(&db);
    for x in &mut lim.bands {
        x.stalled = false;
    }
    Ok(Ceiling {
        label: label.to_string(),
        db,
        held_by,
        probe: lim,
    })
}

/// The Level page's one sentence about what Measure will do: `most_db`, the most any
/// band may play louder than the level set here (`None`: not read yet).
#[must_use]
pub fn level_sentence(most_db: Option<f64>) -> String {
    match most_db {
        Some(d) if d < 0.5 => {
            "During measuring, no sweep plays louder than this: there is no safe room above it."
                .to_string()
        }
        Some(d) => format!(
            "During measuring, some sweeps play up to {d:.0} dB louder than this to test boosts, \
             a step at a time, stopping at the first sign of strain."
        ),
        None => "During measuring, some sweeps play louder than this to test boosts, a step at a \
                 time, never past a safe limit for your ears and speakers."
            .to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// C3-F2: a band reading that is not a number is no reading, never room to rise.
    #[test]
    fn a_reading_that_is_not_a_number_is_no_reading() {
        let base = MeasureRequest::new("o", "i");
        let none = pre_ceiling(Some(&LevelReading::default()), &base);
        for bad in [f64::NEG_INFINITY, f64::NAN, f64::INFINITY] {
            let r = LevelReading {
                bands: vec![(1_000.0, bad)],
                calibrated: false,
            };
            assert_eq!(pre_ceiling(Some(&r), &base), none, "{bad}");
        }
    }

    #[test]
    fn ear_cap_holds_a_loud_calibrated_system() {
        let base = MeasureRequest::new("o", "i");
        let r = LevelReading {
            bands: vec![(100.0, 80.0), (1_000.0, 82.0)],
            calibrated: true,
        };
        let (db, by) = pre_ceiling(Some(&r), &base);
        assert!(db.iter().all(|d| *d <= 5.0 + 1e-9), "{db:?}");
        assert!(by.iter().all(|b| *b == HeldBy::Ear));
        // Uncalibrated: 6 dB more held back.
        let r = LevelReading {
            calibrated: false,
            ..r
        };
        let (db, _) = pre_ceiling(Some(&r), &base);
        assert!(db.iter().all(|d| *d < 1e-9), "{db:?}");
    }

    /// Item 2.3: a UMIK-1 header, with or without `AGain`, takes the stricter uncalibrated
    /// margin at the same reading; a UMIK-2 file keeps its calibrated one.
    #[test]
    fn a_umik1_takes_the_uncalibrated_margin_and_a_umik2_does_not() {
        let base = MeasureRequest::new("o", "i");
        let ceiling = |header: &str| {
            let cal = Calibration::parse(&format!("\"{header}\"\n20 0\n20000 0\n")).unwrap();
            let r = LevelReading {
                bands: vec![(100.0, 80.0), (1_000.0, 80.0)],
                calibrated: trusted_sensitivity(&cal).is_some(),
            };
            pre_ceiling(Some(&r), &base).0
        };
        let umik2 = ceiling("Sens Factor =-10.75dB, AGain =18dB, SERNO: 8199999");
        let with_gain = ceiling("Sens Factor =4.758dB, AGain =18dB, SERNO: 7076138");
        let without = ceiling("Sens Factor =-23.07dB, SERNO: 7000461");
        assert_eq!(with_gain, without);
        for (u2, u1) in umik2.iter().zip(&without) {
            assert!((u2 - 5.0).abs() < 1e-9, "UMIK-2: {u2}");
            assert!(*u1 < 1e-9, "UMIK-1: {u1}");
        }
    }

    /// Only a calibrated UMIK-2 needs its volume at 100 %; the request the Level step
    /// sends says so, and no other microphone does.
    #[test]
    fn only_a_calibrated_umik2_needs_its_volume_at_full() {
        let parse = |h: &str| Calibration::parse(&format!("\"{h}\"\n20 0\n20000 0\n")).unwrap();
        let umik2 = parse("Sens Factor =-10.75dB, AGain =18dB, SERNO: 8199999");
        let umik1 = parse("Sens Factor =-0.141dB, AGain =18dB, SERNO: 7076138");
        let plain = Calibration::parse("20 0\n20000 0\n").unwrap();
        let ask = |name: &str, c| {
            crate::level_request("o".into(), name.into(), 0, c).needs_full_mic_volume
        };
        for name in [
            "UMIK-2",
            "alsa_input.usb-miniDSP_Umik-2_123",
            "Umik-2  Gain: 18dB",
            "front:CARD=UMIK2,DEV=0",
            "Microphone (UMIK-2 Gain: 18dB)",
        ] {
            assert_eq!(mic_match(&umik2, name), Some(true));
            assert!(ask(name, Some(&umik2)));
        }
        // C2-F1: only a microphone positively named a UMIK-2 is trusted for loudness.
        for name in [
            "UMIK 2",
            "umik_2",
            "alsa_input.usb-miniDSP_UMIK-2_8199999-00",
        ] {
            assert!(ask(name, Some(&umik2)), "{name}");
        }
        for name in [
            "hw:CARD=U18dB",
            "Built-in laptop mic",
            "Dayton UMM-6",
            "Focusrite Scarlett 2i2",
            "UMIK_1",
            "UMIK 1",
            "i",
        ] {
            assert!(!ask(name, Some(&umik2)), "{name}");
        }
        assert_eq!(
            other_serial(&umik2, "Umik-2_8100001-00"),
            Some("8100001".into())
        );
        assert_eq!(other_serial(&umik2, "Umik-2_8199999-00"), None);
        for c in [Some(&umik1), Some(&plain), None] {
            assert!(!ask("UMIK-2", c));
        }
    }

    #[test]
    fn digital_room_caps_a_high_measuring_level() {
        let mut base = MeasureRequest::new("o", "i");
        base.level_dbfs = base.ceiling_dbfs - 4.0;
        let quiet = LevelReading {
            bands: vec![(1_000.0, 50.0)],
            calibrated: true,
        };
        let (db, by) = pre_ceiling(Some(&quiet), &base);
        assert!(db.iter().all(|d| (d - 4.0).abs() < 1e-9));
        assert!(by.iter().all(|b| *b == HeldBy::Digital));
        let f = SweepFilter {
            filters: vec![],
            gain_db: -6.0,
        };
        assert_eq!(lift_db(&base, &f, &[]), 0.0);
        assert_eq!(lift_db(&base, &f, &vec![f64::NAN; db.len()]), 0.0);
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            base.level_dbfs = bad;
            assert_eq!(digital_db(&base), 0.0);
        }
    }

    #[test]
    fn hold_filter_keeps_held_bands_down() {
        let base = MeasureRequest::new("o", "i");
        let n = push::centres().len();
        let mut want = vec![9.0; n];
        let b = Limits::new().band_of(200.0);
        want[b] = 3.0;
        want[b + 1] = 3.0;
        let f = hold_filter(&base, 9.0, &want);
        let d = drive_db(&base, Some(&f), 9.0);
        for i in 0..n {
            assert!(d[i] <= want[i] + 0.05, "band {i}: {} > {}", d[i], want[i]);
        }
        // Far from the held bands the sweep plays at the full step.
        assert!(d[Limits::new().band_of(2_000.0)] > 8.9);
    }
}
