//! The listening spots of a scenario (SPEC §3), the live status of a spot being
//! measured (built from the spot engine's events), and what is kept per spot.

use crate::plot::MeasuredCurve;
use flatfield_audio::spot::{Phase, SpotEvent, SpotResult, TOGETHER_LABEL};
use flatfield_cal::Calibration;
use flatfield_dsp::deconv::Ir;
use flatfield_dsp::repeats::{self, CombineConfig, Verdict};
use flatfield_dsp::sweep::{Sweep, SweepParams};
use flatfield_dsp::timing::{self, RefParams, StimulusPlan, TimingConfig};
use flatfield_session::{CaptureKind, SessionCapture};
use std::sync::Arc;

/// Which ear a spot is around.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ear {
    Left,
    Right,
}

/// One listening spot: where the mic goes, in words and for the drawing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spot {
    pub ear: Ear,
    /// Plain words after "mic at your left ear", e.g. ", 10 cm forward".
    pub offset: &'static str,
    /// Offset from the ear for the top-down drawing, cm: x outward from the
    /// head, y toward the screen.
    pub out_cm: f32,
    pub forward_cm: f32,
    /// Share of the correction solve (any positive scale; see [`NEAR_WEIGHT`]).
    pub weight: f64,
}

impl Spot {
    /// "mic at your left ear, 10 cm forward".
    #[must_use]
    pub fn describe(&self) -> String {
        let ear = match self.ear {
            Ear::Left => "left",
            Ear::Right => "right",
        };
        format!("mic at your {ear} ear{}", self.offset)
    }
}

/// Solve weight of a spot 10 cm from an ear, against 1 at the ear: the correction is
/// made for the ears first; the nearby spots only guard against small head movement
/// (owner 2026-12-02; chosen from his session, docs/findings/2026-12-02-spot-weights.md).
pub const NEAR_WEIGHT: f64 = 0.25;

const fn spot(ear: Ear, offset: &'static str, out_cm: f32, forward_cm: f32) -> Spot {
    let at_ear = offset.is_empty();
    Spot {
        ear,
        offset,
        out_cm,
        forward_cm,
        weight: if at_ear { 1.0 } else { NEAR_WEIGHT },
    }
}

/// Solve weight of the spot at `index` (0-based) in [`LAPTOP_SPOTS`]; 1 past its end.
#[must_use]
pub fn spot_weight(index: usize) -> f64 {
    LAPTOP_SPOTS.get(index).map_or(1.0, |s| s.weight)
}

/// Solve weights of the measured spots, in order, missing spots left out.
#[must_use]
pub fn measured_weights(spots: &[Option<SpotMeasurement>]) -> Vec<f64> {
    spots
        .iter()
        .enumerate()
        .filter(|(_, s)| s.is_some())
        .map(|(i, _)| spot_weight(i))
        .collect()
}

/// Laptop: a small grid around each ear (SPEC §3: 8–12 spots, ±10–15 cm). Four
/// per ear: at the ear, 10 cm toward the screen, 10 cm back, 10 cm out to the side.
pub const LAPTOP_SPOTS: [Spot; 8] = [
    spot(Ear::Left, "", 0.0, 0.0),
    spot(Ear::Left, ", 10 cm forward", 0.0, 10.0),
    spot(Ear::Left, ", 10 cm back", 0.0, -10.0),
    spot(Ear::Left, ", 10 cm out to the side", 10.0, 0.0),
    spot(Ear::Right, "", 0.0, 0.0),
    spot(Ear::Right, ", 10 cm forward", 0.0, 10.0),
    spot(Ear::Right, ", 10 cm back", 0.0, -10.0),
    spot(Ear::Right, ", 10 cm out to the side", 10.0, 0.0),
];

/// One sweep's dot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dot {
    Waiting,
    Playing,
    /// Played, not checked yet.
    Recorded,
    Kept,
    /// Spoiled by a noise and measured again.
    Retaken,
}

/// The sweeps of one speaker (or of all of them together).
#[derive(Clone, Debug, PartialEq)]
pub struct TargetDots {
    /// Engine label: "Left", "Right" or [`TOGETHER_LABEL`].
    pub label: String,
    pub dots: Vec<Dot>,
}

/// What the spot being measured is doing now, in plain words and numbers.
#[derive(Clone, Debug, PartialEq)]
pub struct SpotStatus {
    /// "Starting in 3…", "Left speaker · sweep 2 of 3", "Checking the sweeps…".
    pub headline: String,
    /// Seconds left of the countdown, while counting down.
    pub countdown_s: Option<f64>,
    /// 0..1 through the sweep playing now.
    pub sweep_progress: f64,
    /// Frequency playing now.
    pub freq_hz: Option<f64>,
    /// Seconds left of the sweep playing now.
    pub sweep_left_s: Option<f64>,
    /// Seconds left for the whole spot.
    pub spot_left_s: f64,
    /// 0..1 for the whole spot.
    pub overall: f64,
    /// Loudest sample the mic heard in the latest block, dBFS.
    pub mic_peak_dbfs: Option<f64>,
    pub targets: Vec<TargetDots>,
    /// Why a sweep is being measured again, plainly.
    pub note: Option<String>,
    /// Events applied so far (tests).
    pub events: usize,
}

/// Plain name of an engine target label.
#[must_use]
pub fn speaker_name(label: &str) -> String {
    match label {
        TOGETHER_LABEL => "All speakers together".to_string(),
        "Speaker" => "Speaker".to_string(),
        l => format!("{l} speaker"),
    }
}

impl SpotStatus {
    /// Status before the first event: every planned sweep waiting.
    #[must_use]
    pub fn new(labels: &[String], repeats: usize, countdown_s: f64) -> Self {
        Self {
            headline: format!("Starting in {}…", countdown_s.ceil().max(0.0)),
            countdown_s: Some(countdown_s),
            sweep_progress: 0.0,
            freq_hz: None,
            sweep_left_s: None,
            spot_left_s: 0.0,
            overall: 0.0,
            mic_peak_dbfs: None,
            targets: labels
                .iter()
                .map(|l| TargetDots {
                    label: l.clone(),
                    dots: vec![Dot::Waiting; repeats],
                })
                .collect(),
            note: None,
            events: 0,
        }
    }

    fn dots_for(&mut self, label: &str, of: usize) -> Option<&mut Vec<Dot>> {
        let t = self.targets.iter_mut().find(|t| t.label == label)?;
        while t.dots.len() < of {
            t.dots.push(Dot::Waiting);
        }
        Some(&mut t.dots)
    }

    /// Apply one engine event.
    pub fn apply(&mut self, e: &SpotEvent) {
        self.events += 1;
        self.overall = e.overall;
        self.spot_left_s = e.total_remaining_s;
        if e.input_peak_dbfs.is_some() {
            self.mic_peak_dbfs = e.input_peak_dbfs;
        }
        let sweep_line = |e: &SpotEvent| {
            format!(
                "{} · sweep {} of {}",
                speaker_name(&e.target),
                e.repeat,
                e.of
            )
        };
        match &e.phase {
            Phase::Plan { total_s, .. } => self.spot_left_s = *total_s,
            Phase::StartDelay { remaining_s } => {
                self.countdown_s = Some(*remaining_s);
                self.headline = format!("Starting in {}…", remaining_s.ceil().max(1.0));
            }
            Phase::TimingChirp => {
                self.countdown_s = None;
                self.headline = sweep_line(e);
                self.sweep_progress = 0.0;
                self.freq_hz = None;
                self.mark_playing(e);
            }
            Phase::Sweep {
                freq_hz,
                progress,
                remaining_s,
                ..
            } => {
                self.countdown_s = None;
                self.headline = sweep_line(e);
                self.sweep_progress = *progress;
                self.freq_hz = Some(*freq_hz);
                self.sweep_left_s = Some(*remaining_s);
                self.mark_playing(e);
            }
            Phase::Analyzing => {
                self.headline = format!("Checking the {} sweeps…", speaker_name(&e.target));
                self.sweep_left_s = None;
                self.freq_hz = None;
            }
            Phase::Verdicts(takes) => {
                if let Some(dots) = self.dots_for(&e.target, takes.len()) {
                    for (d, t) in dots.iter_mut().zip(takes) {
                        *d = match t.verdict {
                            Verdict::Kept => Dot::Kept,
                            Verdict::Spoiled { .. } => Dot::Retaken,
                        };
                    }
                }
                let spoiled: Vec<String> = takes
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| matches!(t.verdict, Verdict::Spoiled { .. }))
                    .map(|(i, _)| (i + 1).to_string())
                    .collect();
                if !spoiled.is_empty() {
                    let which = if spoiled.len() == 1 {
                        format!("sweep {}", spoiled[0])
                    } else {
                        format!("sweeps {}", spoiled.join(" and "))
                    };
                    self.note = Some(format!(
                        "{}: a noise spoiled {which}, so it was left out",
                        speaker_name(&e.target)
                    ));
                }
            }
            Phase::Retake { .. } => {
                let _ = self.dots_for(&e.target, e.of);
                // The plain line names the spoiled sweeps (from the verdicts).
                let which = self
                    .targets
                    .iter()
                    .find(|t| t.label == e.target)
                    .map(|t| {
                        t.dots
                            .iter()
                            .enumerate()
                            .filter(|(_, d)| **d == Dot::Retaken)
                            .map(|(i, _)| (i + 1).to_string())
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let which = if which.len() > 1 {
                    format!("sweeps {}", which.join(" and "))
                } else {
                    format!("sweep {}", which.first().map_or("", String::as_str))
                };
                self.note = Some(format!("A noise spoiled {which} — measuring again"));
            }
            Phase::Done => {
                self.headline = "Spot done".to_string();
                self.countdown_s = None;
                self.sweep_left_s = None;
                self.freq_hz = None;
                self.sweep_progress = 1.0;
                self.overall = 1.0;
                self.spot_left_s = 0.0;
            }
        }
    }

    fn mark_playing(&mut self, e: &SpotEvent) {
        let k = e.repeat;
        if k == 0 {
            return;
        }
        // Only one sweep plays at a time: earlier ones of every speaker are
        // recorded (judged once the speaker's sweeps are checked).
        for t in &mut self.targets {
            for d in &mut t.dots {
                if *d == Dot::Playing {
                    *d = Dot::Recorded;
                }
            }
        }
        if let Some(dots) = self.dots_for(&e.target, e.of.max(k))
            && matches!(dots[k - 1], Dot::Waiting | Dot::Recorded)
        {
            dots[k - 1] = Dot::Playing;
        }
    }
}

/// One speaker's combined curve at a spot.
#[derive(Clone, Debug)]
pub struct SpeakerCurve {
    /// Engine label ("Left", "Right", [`TOGETHER_LABEL`]).
    pub label: String,
    pub curve: MeasuredCurve,
    /// The combined impulse response the curve was read from (uncalibrated); Refine
    /// predicts the corrected measurement from it. `None` for derived curves.
    pub ir: Option<Arc<Ir>>,
}

/// What is kept from one spot (in memory until sessions are saved).
#[derive(Clone, Debug)]
pub struct SpotMeasurement {
    pub curves: Vec<SpeakerCurve>,
    /// Final dots, for the record.
    pub targets: Vec<TargetDots>,
}

impl SpotMeasurement {
    /// Curves from the engine's per-speaker combined responses (call on a
    /// worker thread: the windowing and smoothing take milliseconds).
    #[must_use]
    pub fn from_result(r: &SpotResult, cal: Option<&Calibration>) -> Self {
        let curves = r
            .channels
            .iter()
            .chain(r.together.as_ref())
            .map(|t| SpeakerCurve {
                label: t.label.clone(),
                curve: MeasuredCurve::from_ir(&t.combined.ir, cal),
                ir: Some(Arc::new(t.combined.ir.clone())),
            })
            .collect();
        let targets = r
            .channels
            .iter()
            .chain(r.together.as_ref())
            .map(|t| TargetDots {
                label: t.label.clone(),
                dots: t
                    .combined
                    .takes
                    .iter()
                    .map(|k| match k.verdict {
                        Verdict::Kept => Dot::Kept,
                        Verdict::Spoiled { .. } => Dot::Retaken,
                    })
                    .collect(),
            })
            .collect();
        Self { curves, targets }
    }

    /// Rebuild a spot's combined speaker curves from raw saved `.flatfield`
    /// captures (SPEC §4, §5.5: derived data is a cache, rebuilt on open using
    /// the exact same analysis path the Measure step uses).
    #[must_use]
    pub fn from_captures(
        spot_index: usize,
        captures: &[SessionCapture],
        cal: Option<&Calibration>,
    ) -> Option<Self> {
        let mut target_order: Vec<String> = Vec::new();
        for cap in captures {
            if cap.entry.spot_index == Some(spot_index)
                && matches!(
                    cap.entry.kind,
                    CaptureKind::ChannelSweep | CaptureKind::TogetherSweep
                )
                && !target_order.contains(&cap.entry.target_label)
            {
                target_order.push(cap.entry.target_label.clone());
            }
        }
        if target_order.is_empty() {
            return None;
        }

        let timing_cfg = TimingConfig::default();
        let mut curves = Vec::new();
        let mut targets = Vec::new();

        for label in target_order {
            let mut takes: Vec<&SessionCapture> = captures
                .iter()
                .filter(|c| {
                    c.entry.spot_index == Some(spot_index)
                        && c.entry.target_label == label
                        && matches!(
                            c.entry.kind,
                            CaptureKind::ChannelSweep | CaptureKind::TogetherSweep
                        )
                })
                .collect();
            takes.sort_by_key(|c| c.entry.take);

            let mut irs = Vec::new();
            let mut f_lo = crate::plot::NEARFIELD_F1_HZ;
            for cap in &takes {
                let Some(stim) = cap.entry.stimulus else {
                    continue;
                };
                let sweep_params = SweepParams::from(stim.sweep);
                f_lo = sweep_params.f1;
                let sweep = Sweep::new(sweep_params);
                let ref_params = RefParams::from(stim.timing_ref);
                let reference = ref_params.signal();
                let plan = StimulusPlan::new(1, 0, 0, &sweep, &ref_params, stim.tail_s);
                let start = cap.entry.playback_start_sample.min(cap.samples.len());
                let trimmed: Vec<f64> =
                    cap.samples[start..].iter().map(|&s| f64::from(s)).collect();
                if let Ok(analysis) =
                    timing::analyze(&trimmed, &plan, &sweep, &reference, &timing_cfg)
                {
                    irs.push(analysis.ir);
                }
            }
            if irs.is_empty() {
                continue;
            }
            let combined = repeats::combine(&irs, &CombineConfig::default());
            curves.push(SpeakerCurve {
                label: label.clone(),
                curve: MeasuredCurve::from_ir_band(&combined.ir, cal, f_lo),
                ir: Some(Arc::new(combined.ir)),
            });
            targets.push(TargetDots {
                label,
                dots: combined
                    .takes
                    .iter()
                    .map(|k| match k.verdict {
                        Verdict::Kept => Dot::Kept,
                        Verdict::Spoiled { .. } => Dot::Retaken,
                    })
                    .collect(),
            });
        }

        if curves.is_empty() {
            None
        } else {
            Some(Self { curves, targets })
        }
    }
}

/// Per-frequency mean (in dB) of curves on the same grid, with `cal` applied.
#[must_use]
pub fn average_curve(
    curves: &[&MeasuredCurve],
    cal: Option<&Calibration>,
) -> Option<MeasuredCurve> {
    let first = curves.first()?;
    let mut out = (*first).clone();
    for (i, v) in out.uncalibrated_db.iter_mut().enumerate() {
        *v = curves.iter().map(|c| c.uncalibrated_db[i]).sum::<f64>() / curves.len() as f64;
    }
    out.apply_calibration(cal);
    Some(out)
}

/// Largest left/right difference from 300 Hz to 10 kHz, dB.
#[must_use]
pub fn max_difference_db(a: &MeasuredCurve, b: &MeasuredCurve) -> f64 {
    let (lo, hi) = (300f64.log10(), 10_000f64.log10());
    a.points
        .iter()
        .zip(&b.points)
        .filter(|(p, _)| p.x >= lo && p.x <= hi)
        .map(|(p, q)| (p.y - q.y).abs())
        .fold(0.0, f64::max)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flatfield_dsp::repeats::TakeReport;

    fn ev(target: &str, repeat: usize, of: usize, phase: Phase) -> SpotEvent {
        SpotEvent {
            target: target.into(),
            repeat,
            of,
            phase,
            input_peak_dbfs: Some(-20.0),
            overall: 0.5,
            total_remaining_s: 30.0,
        }
    }

    fn take(spoiled: bool) -> TakeReport {
        TakeReport {
            noise_db: -60.0,
            arrival: 0.0,
            deviation_db: 0.0,
            verdict: if spoiled {
                Verdict::Spoiled { excess_db: 20.0 }
            } else {
                Verdict::Kept
            },
        }
    }

    #[test]
    fn events_drive_countdown_labels_and_dots() {
        let labels = vec!["Left".to_string(), "Right".to_string()];
        let mut s = SpotStatus::new(&labels, 3, 3.0);
        s.apply(&ev("Left", 1, 3, Phase::StartDelay { remaining_s: 2.4 }));
        assert_eq!(s.headline, "Starting in 3…");
        s.apply(&ev(
            "Left",
            2,
            3,
            Phase::Sweep {
                freq_hz: 1000.0,
                progress: 0.4,
                elapsed_s: 2.0,
                remaining_s: 3.0,
            },
        ));
        assert_eq!(s.headline, "Left speaker · sweep 2 of 3");
        assert_eq!(s.targets[0].dots[1], Dot::Playing);
        s.apply(&ev(
            "Left",
            3,
            3,
            Phase::Verdicts(vec![take(false), take(true), take(false)]),
        ));
        assert_eq!(s.targets[0].dots[1], Dot::Retaken);
        s.apply(&ev(
            "Left",
            3,
            4,
            Phase::Retake {
                reason: String::new(),
            },
        ));
        assert_eq!(s.targets[0].dots.len(), 4);
        assert_eq!(
            s.note.as_deref(),
            Some("A noise spoiled sweep 2 — measuring again")
        );
    }

    #[test]
    fn spot_words() {
        assert_eq!(LAPTOP_SPOTS[0].describe(), "mic at your left ear");
        assert_eq!(
            LAPTOP_SPOTS[5].describe(),
            "mic at your right ear, 10 cm forward"
        );
    }

    /// Owner 2026-12-02: correct for the ears first. Each at-ear spot holds over half
    /// of its ear's solve weight (all spots weighed 1.0 before: a 25% share), and the
    /// solve input Review builds carries each measured spot's weight, a missing spot
    /// left out.
    #[test]
    fn ear_spots_dominate_the_solve() {
        for ear in [Ear::Left, Ear::Right] {
            let of_ear: Vec<&Spot> = LAPTOP_SPOTS.iter().filter(|s| s.ear == ear).collect();
            let total: f64 = of_ear.iter().map(|s| s.weight).sum();
            let at_ear = of_ear
                .iter()
                .find(|s| s.offset.is_empty())
                .expect("a spot at the ear")
                .weight;
            // The at-ear spot outweighs its three nearby spots together.
            assert!(
                at_ear / total > 0.5,
                "{ear:?} ear spot holds {:.0}% of its ear's weight",
                100.0 * at_ear / total
            );
        }
        let freqs = flatfield_dsp::target::grid();
        let curve = crate::plot::MeasuredCurve {
            uncalibrated_db: vec![0.0; freqs.len()],
            freqs_hz: freqs,
            points: Vec::new(),
            y_min: -30.0,
            y_max: 10.0,
            calibrated: false,
            f_lo: crate::plot::NEARFIELD_F1_HZ,
        };
        let mut spots: Vec<Option<SpotMeasurement>> = (0..LAPTOP_SPOTS.len())
            .map(|_| {
                Some(SpotMeasurement {
                    curves: vec![SpeakerCurve {
                        label: "Left".into(),
                        curve: curve.clone(),
                        ir: None,
                    }],
                    targets: Vec::new(),
                })
            })
            .collect();
        spots[1] = None;
        let ch = crate::review::build_channel_measurements(&spots, None);
        let want: Vec<f64> = LAPTOP_SPOTS
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != 1)
            .map(|(_, s)| s.weight)
            .collect();
        assert_eq!(ch[0].weights, want);
        assert_eq!(measured_weights(&spots), want);
    }

    /// Writes a saved session's optimizer input (spots in order, calibration applied,
    /// exactly as Review builds it) for the `optimize::tests::session_analysis` studies:
    /// `FLATFIELD_SESSION=<copy of a .flatfield> FLATFIELD_SESSION_DUMP=<out>`.
    #[test]
    #[ignore = "needs a session (FLATFIELD_SESSION, FLATFIELD_SESSION_DUMP)"]
    fn dump_session_for_analysis() {
        use std::fmt::Write as _;
        let path = std::env::var("FLATFIELD_SESSION").expect("set FLATFIELD_SESSION");
        let out = std::env::var("FLATFIELD_SESSION_DUMP").expect("set FLATFIELD_SESSION_DUMP");
        let opened = flatfield_session::Session::open(&path).expect("open session");
        let cal = opened
            .session
            .calibration
            .as_ref()
            .and_then(|c| c.active_calibration().ok().flatten());
        let spots: Vec<Option<SpotMeasurement>> = (1..=LAPTOP_SPOTS.len())
            .map(|i| SpotMeasurement::from_captures(i, &opened.session.captures, cal.as_ref()))
            .collect();
        assert!(spots.iter().all(Option::is_some), "every spot measured");
        let mut text = String::new();
        for ch in crate::review::build_channel_measurements(&spots, cal.as_ref()) {
            writeln!(text, "channel {} {}", ch.name, ch.positions.len()).unwrap();
            for p in &ch.positions {
                let cells: Vec<String> = p.iter().map(|x| format!("{x:e}")).collect();
                writeln!(text, "{}", cells.join(" ")).unwrap();
            }
        }
        std::fs::write(out, text).expect("write dump");
    }
}
