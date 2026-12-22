//! The listening spots of a scenario (SPEC §3), the live status of a spot being
//! measured (built from the spot engine's events), and what is kept per spot.

use crate::plot::MeasuredCurve;
use flatfield_audio::spot::{Phase, SpotEvent, SpotResult, TOGETHER_LABEL};
use flatfield_cal::Calibration;
use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::deconv::Ir;
use flatfield_dsp::refine::remove;
use flatfield_dsp::repeats::{self, CombineConfig, Verdict};
use flatfield_dsp::sweep::{Sweep, SweepParams};
use flatfield_dsp::timing::{
    self, ChannelMeasurement, RefParams, StimulusPlan, TimingConfig, TimingError,
};
use flatfield_session::{CaptureKind, ScenarioKind, SessionCapture, SpotSpec};
use std::sync::Arc;

/// One take: its sweep's lowest frequency (Hz) and what the timing search made of it.
type Analysed = (f64, Result<ChannelMeasurement, TimingError>);

/// Which ear a spot is around, or the middle of the head.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ear {
    Left,
    Right,
    /// The centre-of-head spot (a spot, not an ear).
    Centre,
}

/// One listening spot: where the mic goes, in words and for the drawing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spot {
    pub ear: Ear,
    /// Plain words after "mic at your left ear" (empty for the current spots).
    pub offset: &'static str,
    /// Offset from the ear for the top-down drawing, cm: x outward from the
    /// head, y toward the screen.
    pub out_cm: f32,
    pub forward_cm: f32,
    /// Share of the correction solve (any positive scale; ears 1.0, centre
    /// [`CENTRE_WEIGHT`]).
    pub weight: f64,
}

impl Spot {
    /// "mic at your left ear", "mic where the middle of your head is, facing
    /// the screen".
    #[must_use]
    pub fn describe(&self) -> String {
        match self.ear {
            Ear::Centre => "mic where the middle of your head is, facing the screen".to_string(),
            ear @ (Ear::Left | Ear::Right) => {
                let side = if ear == Ear::Left { "left" } else { "right" };
                format!("mic at your {side} ear{}", self.offset)
            }
        }
    }
}

/// Solve weight of the centre-of-head spot against 1 at each ear: the ears are
/// the standard listener positions and dominate the solve; the centre spot
/// only guards against narrow one-point peaks (owner 2026-12-02).
pub const CENTRE_WEIGHT: f64 = 0.5;

/// Solve weight of a spot 10 cm from an ear in [`LEGACY_LAPTOP_SPOTS`] against
/// 1 at the ear: kept so saved 8-spot sessions solve with their own weights.
pub const NEAR_WEIGHT: f64 = 0.25;

const fn spot(ear: Ear, weight: f64) -> Spot {
    Spot {
        ear,
        offset: "",
        out_cm: 0.0,
        forward_cm: 0.0,
        weight,
    }
}

const fn legacy_spot(ear: Ear, offset: &'static str, out_cm: f32, forward_cm: f32) -> Spot {
    let at_ear = offset.is_empty();
    Spot {
        ear,
        offset,
        out_cm,
        forward_cm,
        weight: if at_ear { 1.0 } else { NEAR_WEIGHT },
    }
}

/// Laptop: three spots — at your left ear, at your right ear, and where the
/// middle of your head is (owner 2026-12-02: "Yes add a center of head spot to
/// make it three please"). The ears are the standard listener positions and
/// weigh most; the centre spot guards against narrow one-point peaks.
pub const LAPTOP_SPOTS: [Spot; 3] = [
    spot(Ear::Left, 1.0),
    spot(Ear::Right, 1.0),
    spot(Ear::Centre, CENTRE_WEIGHT),
];

/// Legacy laptop table (8 spots, four around each ear): kept so saved 8-spot
/// sessions solve with their own weights, spot words and diagram.
pub const LEGACY_LAPTOP_SPOTS: [Spot; 8] = [
    legacy_spot(Ear::Left, "", 0.0, 0.0),
    legacy_spot(Ear::Left, ", 10 cm forward", 0.0, 10.0),
    legacy_spot(Ear::Left, ", 10 cm back", 0.0, -10.0),
    legacy_spot(Ear::Left, ", 10 cm out to the side", 10.0, 0.0),
    legacy_spot(Ear::Right, "", 0.0, 0.0),
    legacy_spot(Ear::Right, ", 10 cm forward", 0.0, 10.0),
    legacy_spot(Ear::Right, ", 10 cm back", 0.0, -10.0),
    legacy_spot(Ear::Right, ", 10 cm out to the side", 10.0, 0.0),
];

/// Seats describe places to listen, never coordinates in an assumed room.
/// A single listener gets the two ear readings and a lower-weight center guard.
pub fn stereo_plan(seats: usize) -> Vec<SpotSpec> {
    let count = if seats == 1 { 3 } else { seats };
    (1..=count)
        .map(|index| {
            let seat = if seats == 1 { 1 } else { index };
            let (label, weight) = if seats == 1 {
                let spot = [
                    ("Mic at your left ear", 1.0),
                    ("Mic at head center", CENTRE_WEIGHT),
                    ("Mic at your right ear", 1.0),
                ][index - 1];
                (spot.0.to_owned(), spot.1)
            } else {
                (format!("Seat {seat}, mic at head center"), 1.0)
            };
            SpotSpec {
                index,
                label,
                seat: Some(format!("Seat {seat}")),
                weight,
                offset_cm: None,
            }
        })
        .collect()
}

/// Match a saved session's manifest spot labels against the current 3-spot
/// table and the legacy 8-spot table. Returns `None` when neither matches.
#[must_use]
pub fn spot_table_for(labels: &[String]) -> Option<&'static [Spot]> {
    [&LAPTOP_SPOTS[..], &LEGACY_LAPTOP_SPOTS[..]]
        .into_iter()
        .find(|table| {
            table.len() == labels.len() && table.iter().zip(labels).all(|(s, l)| s.describe() == *l)
        })
}

/// Solve weight of the spot at `index` (0-based) in `table`; 1.0 past its end
/// (or when `table` is empty).
#[must_use]
pub fn spot_weight(table: &[Spot], index: usize) -> f64 {
    table.get(index).map_or(1.0, |s| s.weight)
}

/// Solve weights for `count` spot slots using `table` (1.0 past its end).
#[must_use]
pub fn spot_weights(table: &[Spot], count: usize) -> Vec<f64> {
    (0..count).map(|i| spot_weight(table, i)).collect()
}

/// Plain description of spot `index` (0-based): from `table` when it has an
/// entry, else the session's stored manifest label, else `"spot N"`.
#[must_use]
pub fn spot_label(table: &[Spot], stored: &[String], index: usize) -> String {
    if let Some(s) = table.get(index) {
        return s.describe();
    }
    if let Some(l) = stored.get(index)
        && !l.is_empty()
    {
        return l.clone();
    }
    format!("spot {}", index + 1)
}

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
    /// The target playing now ("Left", "All together"; empty before the first sweep).
    pub target: String,
    /// The sweep just played is being analysed (nothing plays).
    pub analyzing: bool,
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
            target: String::new(),
            analyzing: false,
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
        if !e.target.is_empty() {
            self.target.clone_from(&e.target);
        }
        self.analyzing = matches!(e.phase, Phase::Analyzing);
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
            // Sweep 0 is the short check that sets the level (the close-mic step).
            Phase::TimingChirp if e.repeat == 0 => {
                self.countdown_s = None;
                self.headline = format!("{} · checking the level…", speaker_name(&e.target));
                self.freq_hz = None;
            }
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
    /// The combined impulse response the curve was read from (uncalibrated). `None`
    /// for derived curves.
    pub ir: Option<Arc<Ir>>,
}

/// What is kept from one spot (in memory until sessions are saved).
#[derive(Clone, Debug)]
pub struct SpotMeasurement {
    pub curves: Vec<SpeakerCurve>,
    /// Final dots, for the record.
    pub targets: Vec<TargetDots>,
}

pub(crate) type CaptureSetup = (f64, Sweep, Vec<f64>, StimulusPlan, Vec<f64>);

/// Unpack one stored capture's stimulus, timing reference, plan and trimmed audio.
#[must_use]
pub(crate) fn capture_setup(cap: &SessionCapture) -> Option<CaptureSetup> {
    let stim = cap.entry.stimulus?;
    let sweep_params = SweepParams::from(stim.sweep);
    let sweep = Sweep::new(sweep_params);
    let ref_params = RefParams::from(stim.timing_ref);
    let reference = ref_params.signal();
    let plan = StimulusPlan::new(1, 0, 0, &sweep, &ref_params, stim.tail_s);
    let start = cap.entry.playback_start_sample.min(cap.samples.len());
    let trimmed: Vec<f64> = cap.samples[start..].iter().map(|&s| f64::from(s)).collect();
    Some((sweep_params.f1, sweep, reference, plan, trimmed))
}

/// Median clock drift (ppm) across every sweep capture in a session that holds both
/// timing references. Every take in the session is analysed on this one shared clock.
#[must_use]
pub fn session_drift_ppm(captures: &[SessionCapture]) -> f64 {
    let timing_cfg = TimingConfig::default();
    timing::median_drift(
        captures
            .iter()
            .filter(|c| {
                !c.entry.close_mic
                    && matches!(
                        c.entry.kind,
                        CaptureKind::ChannelSweep | CaptureKind::TogetherSweep
                    )
            })
            .filter_map(|cap| {
                let (_, sweep, reference, plan, x) = capture_setup(cap)?;
                timing::estimate_drift(&x, &plan, &reference, sweep.params.fs, &timing_cfg).ok()
            }),
    )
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
        let mut by_label: Vec<(String, Vec<&SessionCapture>)> = Vec::new();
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
            by_label.push((label, takes));
        }
        // One shared clock value (median over the session's takes) for every take,
        // including takes whose end reference was cut off.
        let ppm = session_drift_ppm(captures);
        let analysed: Vec<Vec<Option<Analysed>>> = by_label
            .iter()
            .map(|(_, takes)| {
                takes
                    .iter()
                    .map(|cap| {
                        let (f1, sweep, reference, plan, x) = capture_setup(cap)?;
                        Some((
                            f1,
                            timing::analyze_with_drift(
                                &x,
                                &plan,
                                &sweep,
                                &reference,
                                &timing_cfg,
                                ppm,
                            ),
                        ))
                    })
                    .collect()
            })
            .collect();

        let clipped = |cap: &SessionCapture| {
            cap.entry.timing.as_ref().is_some_and(|t| t.clipping)
                || cap.samples.iter().any(|&s| s.abs() >= 0.999)
        };
        let mut curves = Vec::new();
        let mut targets = Vec::new();
        for ((label, takes), row) in by_label.into_iter().zip(analysed) {
            let mut irs = Vec::new();
            let mut levels = Vec::new();
            let mut f_lo = crate::plot::NEARFIELD_F1_HZ;
            let base_level = takes
                .iter()
                .filter(|c| !clipped(c))
                .find_map(|c| c.entry.stimulus)
                .map(|s| s.effective_level_dbfs);
            for (cap, a) in takes.iter().zip(row) {
                if clipped(cap) {
                    continue;
                }
                let Some((f1, res)) = a else {
                    continue;
                };
                f_lo = f1.max(crate::plot::NEARFIELD_F1_HZ);
                if let Ok(analysis) = res {
                    // Track both correction attenuation and sweep level changes so louder
                    // rounds never falsely mark earlier quieter rounds spoiled.
                    let lift = cap
                        .entry
                        .stimulus
                        .zip(base_level)
                        .map_or(0.0, |(s, b)| s.effective_level_dbfs - b);
                    let cfg = CombineConfig::default();
                    let (ir, level) = match &cap.entry.played_through {
                        Some(p) => {
                            let f: Vec<FilterSpec> =
                                p.filters.iter().map(|&x| FilterSpec::from(x)).collect();
                            let level = repeats::played_level_db(
                                &f,
                                p.gain_db,
                                analysis.ir.fs,
                                cfg.band_hz,
                            );
                            (remove(&analysis.ir, &f, p.gain_db), level + lift)
                        }
                        None => (analysis.ir, lift),
                    };
                    irs.push(ir);
                    levels.push(level);
                }
            }
            if irs.is_empty() {
                continue;
            }
            let combined = repeats::combine_played(&irs, &levels, &CombineConfig::default());
            let mut curve = MeasuredCurve::from_ir_band(&combined.ir, cal, f_lo);
            // What the Measure loop's model added to this speaker's estimate, as saved
            // with its last sweep: the same curve the loop's correction was solved from.
            if let Some(adjust) = takes
                .iter()
                .rev()
                .filter(|cap| !cap.entry.spoiled)
                .find_map(|cap| cap.entry.model_adjust_db.as_ref())
            {
                curve.adjust(adjust);
            }
            curves.push(SpeakerCurve {
                label: label.clone(),
                curve,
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

/// The close-mic bass joined onto an ear-position curve (owner 2026-12-05: the mic about
/// 2 cm in front of each speaker, where its bass stands ~28 dB higher over the room's
/// noise). The nearfield reading is the speaker's own low-frequency output, free of the
/// room, wherever the wavelength is large next to the driver (Keele, "Low-Frequency
/// Loudspeaker Assessment by Nearfield Sound-Pressure Measurement", JAES 22(3), 1974); the
/// two are spliced where both are valid and level-matched in the overlap (D'Appolito,
/// *Testing Loudspeakers*, 1998).
///
/// The crossover `fc` is the lowest grid frequency, at or above the ear curve's room-free
/// limit and at most [`CLOSE_MIC_MAX_HZ`], from which one octave up is measured (≥ 10 dB
/// over the noise) in both. The close-mic level is matched to the ear's by their mean dB
/// difference over that octave, then the two cross-fade over it (smoothstep in log f).
/// Below `fc` the close-mic reading stands, its own too-quiet points still marked. `None`
/// when no such octave exists (the ear curve is returned unchanged by the caller).
#[must_use]
pub fn join_close_mic(
    ear: &MeasuredCurve,
    close: &MeasuredCurve,
    cal: Option<&Calibration>,
) -> Option<(MeasuredCurve, f64)> {
    let f = &ear.freqs_hz;
    if close.freqs_hz != *f {
        return None;
    }
    let from = ear.room_free_from_hz.unwrap_or(ear.f_lo).max(close.f_lo);
    let clean = |i: usize| !ear.is_quiet(i) && !close.is_quiet(i);
    let start = f.iter().position(|&x| x >= from)?;
    let fc_i = (start..f.len())
        .take_while(|&i| f[i] <= CLOSE_MIC_MAX_HZ)
        .find(|&i| {
            let top = f[i] * 2.0;
            (i..f.len()).take_while(|&j| f[j] <= top).all(clean)
        })?;
    let fc = f[fc_i];
    let octave: Vec<usize> = (fc_i..f.len()).take_while(|&j| f[j] <= fc * 2.0).collect();
    let offset = octave
        .iter()
        .map(|&j| ear.uncalibrated_db[j] - close.uncalibrated_db[j])
        .sum::<f64>()
        / octave.len() as f64;
    let mut out = ear.clone();
    for i in 0..f.len() {
        let t = ((f[i] / fc).log2()).clamp(0.0, 1.0);
        let w = t * t * (3.0 - 2.0 * t);
        let near = close.uncalibrated_db[i] + offset;
        out.uncalibrated_db[i] = w * ear.uncalibrated_db[i] + (1.0 - w) * near;
        if f[i] < fc && out.quiet.len() == f.len() {
            out.quiet[i] = close.is_quiet(i);
        }
    }
    out.f_lo = ear.f_lo.min(close.f_lo);
    out.apply_calibration(cal);
    Some((out, fc))
}

/// Check whether a close-mic curve agrees with a speaker's ear spots over the
/// join range (up to at least 2 kHz) within the spots' own ear-to-ear spread.
#[must_use]
pub fn close_mic_agrees(ears: &[&MeasuredCurve], close: &MeasuredCurve) -> bool {
    if ears.is_empty() {
        return true;
    }
    let f = &ears[0].freqs_hz;
    let fcs: Vec<f64> = ears
        .iter()
        .filter_map(|e| join_close_mic(e, close, None).map(|x| x.1))
        .collect();
    if fcs.is_empty() {
        return false;
    }
    let lo = fcs.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = 2_000.0f64.max(fcs.iter().copied().fold(0.0f64, f64::max) * 2.0);
    let idx: Vec<usize> = (0..f.len())
        .filter(|&i| {
            f[i] >= lo && f[i] <= hi && !close.is_quiet(i) && ears.iter().any(|e| !e.is_quiet(i))
        })
        .collect();
    if idx.is_empty() {
        return false;
    }
    let aligned: Vec<Vec<f64>> = ears
        .iter()
        .map(|e| {
            let valid: Vec<usize> = idx.iter().copied().filter(|&i| !e.is_quiet(i)).collect();
            let off = if valid.is_empty() {
                0.0
            } else {
                valid
                    .iter()
                    .map(|&i| e.uncalibrated_db[i] - close.uncalibrated_db[i])
                    .sum::<f64>()
                    / valid.len() as f64
            };
            idx.iter()
                .map(|&i| {
                    if e.is_quiet(i) {
                        f64::NAN
                    } else {
                        e.uncalibrated_db[i] - off
                    }
                })
                .collect()
        })
        .collect();
    let (mut sq_avg, mut sq_spread, mut n) = (0.0f64, 0.0f64, 0usize);
    for (k, &i) in idx.iter().enumerate() {
        let vals: Vec<f64> = aligned
            .iter()
            .map(|a| a[k])
            .filter(|v| v.is_finite())
            .collect();
        if vals.is_empty() {
            continue;
        }
        n += 1;
        let emin = vals.iter().copied().fold(f64::INFINITY, f64::min);
        let emax = vals.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let emean = vals.iter().sum::<f64>() / vals.len() as f64;
        sq_avg += (close.uncalibrated_db[i] - emean).powi(2);
        sq_spread += (emax - emin).powi(2);
    }
    if n == 0 {
        return false;
    }
    let rms_avg = (sq_avg / n as f64).sqrt();
    let rms_spread = (sq_spread / n as f64).sqrt();
    rms_avg <= rms_spread + 2.2
}

/// Each speaker's close-mic bass curve from a session's close-mic captures
/// ([`flatfield_session::CaptureEntry::close_mic`]); the latest take of a speaker wins.
#[must_use]
pub fn close_mic_curves(
    captures: &[SessionCapture],
    cal: Option<&Calibration>,
) -> Vec<SpeakerCurve> {
    let ppm = session_drift_ppm(captures);
    let timing_cfg = TimingConfig::default();
    let mut out: Vec<SpeakerCurve> = Vec::new();
    for cap in captures.iter().filter(|c| {
        c.entry.close_mic
            && !c.entry.spoiled
            && !c.entry.timing.as_ref().is_some_and(|t| t.clipping)
            && !c.samples.iter().any(|&s| s.abs() >= 0.999)
    }) {
        let Some((f1, sweep, reference, plan, x)) = capture_setup(cap) else {
            continue;
        };
        let Ok(a) = timing::analyze_with_drift(&x, &plan, &sweep, &reference, &timing_cfg, ppm)
        else {
            continue;
        };
        let curve = MeasuredCurve::from_ir_band(&a.ir, cal, f1.max(crate::plot::NEARFIELD_F1_HZ));
        out.retain(|c| c.label != cap.entry.target_label);
        out.push(SpeakerCurve {
            label: cap.entry.target_label.clone(),
            curve,
            ir: Some(Arc::new(a.ir)),
        });
    }
    out
}

/// Whether any speaker curve of `spots` is too quiet to measure somewhere in the bass
/// (below 500 Hz): Measure then asks for the close-mic sweeps (a laptop).
#[must_use]
pub fn bass_too_quiet(spots: &[Option<SpotMeasurement>]) -> bool {
    spots.iter().flatten().any(|m| {
        m.curves
            .iter()
            .filter(|c| c.label != TOGETHER_LABEL)
            .any(|c| {
                c.curve
                    .freqs_hz
                    .iter()
                    .enumerate()
                    .any(|(i, &f)| f >= c.curve.f_lo && f < 500.0 && c.curve.is_quiet(i))
            })
    })
}

/// The highest crossover the close-mic bass is joined at, Hz: a laptop driver (≈ 1–2 cm)
/// is still small next to the wavelength there (ka ≈ 0.1–0.2), so the nearfield reading
/// is its whole output (Keele 1974 asks ka < 1).
pub const CLOSE_MIC_MAX_HZ: f64 = 1_000.0;

impl SpotMeasurement {
    /// Saved setups predating Stereo kept the original ungated six-cycle reading
    /// from `from_captures`. Reuse it on reopen and when resuming a measurement.
    #[must_use]
    pub fn for_scenario(
        self,
        kind: ScenarioKind,
        close: &[SpeakerCurve],
        cal: Option<&Calibration>,
    ) -> Self {
        match kind {
            ScenarioKind::Laptop => self.for_setup(true, close, cal),
            ScenarioKind::Stereo => self.for_setup(false, close, cal),
            _ => self,
        }
    }

    /// This spot's curves for the setup: a laptop's room-free
    /// ([`MeasuredCurve::from_ir_room_free`]) with each speaker's close-mic bass joined
    /// below ([`join_close_mic`]); Stereo keeps the room with the 15-cycle
    /// room FDW ([`MeasuredCurve::from_ir_room`], owner 2026-12-05: "laptop room-free,
    /// other setups keep the room; their room bass is what needs fixing").
    #[must_use]
    pub fn for_setup(
        mut self,
        laptop: bool,
        close: &[SpeakerCurve],
        cal: Option<&Calibration>,
    ) -> Self {
        for sc in &mut self.curves {
            let Some(ir) = &sc.ir else { continue };
            // The Measure loop's adjustment stays with the curve through the re-read,
            // except across bands replaced or cross-faded by close-mic bass (`< 2 * fc`).
            let mut adjust = std::mem::take(&mut sc.curve.adjust_db);
            let (curve, joined_fc) =
                setup_curve_joined(ir, &sc.label, sc.curve.f_lo, laptop, close, cal);
            sc.curve = curve;
            if let Some(fc) = joined_fc {
                let centres = flatfield_dsp::push::centres();
                for (v, &c) in adjust.iter_mut().zip(&centres) {
                    if c < 2.0 * fc {
                        *v = 0.0;
                    }
                }
            }
            sc.curve.adjust(&adjust);
        }
        self
    }
}

/// Like [`setup_curve`], also returning the close-mic crossover frequency `fc` when
/// [`join_close_mic`] replaced the bass below it.
#[must_use]
fn setup_curve_joined(
    ir: &Ir,
    label: &str,
    f_lo: f64,
    laptop: bool,
    close: &[SpeakerCurve],
    cal: Option<&Calibration>,
) -> (MeasuredCurve, Option<f64>) {
    if !laptop {
        return (MeasuredCurve::from_ir_room(ir, cal, f_lo), None);
    }
    let c = MeasuredCurve::from_ir_room_free(ir, cal, f_lo);
    match close
        .iter()
        .find(|x| x.label == label)
        .and_then(|near| join_close_mic(&c, &near.curve, cal))
    {
        Some((joined, fc)) => (joined, Some(fc)),
        None => (c, None),
    }
}

/// The reading of speaker `label`'s IR that the setup corrects from, as Review, the
/// export and the Measure loop all read it: a laptop's room-free
/// ([`MeasuredCurve::from_ir_room_free`]) with the speaker's close-mic bass joined below
/// ([`join_close_mic`]); any other setup's in-room 15-cycle FDW ([`MeasuredCurve::from_ir_room`]).
#[must_use]
pub fn setup_curve(
    ir: &Ir,
    label: &str,
    f_lo: f64,
    laptop: bool,
    close: &[SpeakerCurve],
    cal: Option<&Calibration>,
) -> MeasuredCurve {
    setup_curve_joined(ir, label, f_lo, laptop, close, cal).0
}

/// Weighted seat power average after mid-band alignment
/// ([`flatfield_dsp::target::seat_average`]), with `cal` applied.
#[must_use]
pub fn average_curve(
    curves: &[(&MeasuredCurve, f64)],
    cal: Option<&Calibration>,
) -> Option<MeasuredCurve> {
    let mut out = curves.first()?.0.clone();
    let n = out.freqs_hz.len();
    let positions: Vec<Vec<f64>> = curves
        .iter()
        .map(|(c, _)| {
            (0..n)
                .map(|i| {
                    if c.is_quiet(i) {
                        f64::NAN
                    } else {
                        c.uncalibrated_db[i]
                    }
                })
                .collect()
        })
        .collect();
    let weights: Vec<f64> = curves.iter().map(|(_, w)| *w).collect();
    let (_, _, avg_db) = flatfield_dsp::target::seat_average(&out.freqs_hz, &positions, &weights);
    out.quiet = (0..n)
        .map(|i| curves.iter().any(|(c, _)| c.is_quiet(i)))
        .collect();
    for (i, v) in out.uncalibrated_db.iter_mut().enumerate() {
        if avg_db[i].is_finite() {
            *v = avg_db[i];
        }
    }
    out.adjust_db.clear();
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
        assert_eq!(LAPTOP_SPOTS[1].describe(), "mic at your right ear");
        assert_eq!(
            LAPTOP_SPOTS[2].describe(),
            "mic where the middle of your head is, facing the screen"
        );
    }

    /// Owner 2026-12-02: correct for the ears first. Each ear spot outweighs
    /// the centre spot (the ears are the standard listener positions; the
    /// centre only guards against narrow one-point peaks), and the solve
    /// input Review builds carries each measured spot's weight, with a missing
    /// spot left out.
    #[test]
    fn ear_spots_dominate_the_solve() {
        let (left, right, centre) = (
            LAPTOP_SPOTS[0].weight,
            LAPTOP_SPOTS[1].weight,
            LAPTOP_SPOTS[2].weight,
        );
        assert!(left > centre, "left ear outweighs the centre spot");
        assert!(right > centre, "right ear outweighs the centre spot");
        assert!(
            left + right > centre * 2.0,
            "the ears together dominate the solve"
        );
        let freqs = flatfield_dsp::target::grid();
        let curve = crate::plot::MeasuredCurve {
            uncalibrated_db: vec![0.0; freqs.len()],
            freqs_hz: freqs,
            points: Vec::new(),
            calibrated: false,
            f_lo: crate::plot::NEARFIELD_F1_HZ,
            quiet: Vec::new(),
            room_free_from_hz: None,
            adjust_db: Vec::new(),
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
        let table_weights = spot_weights(&LAPTOP_SPOTS, spots.len());
        let ch = crate::review::build_channel_measurements(&spots, &table_weights, None);
        let want: Vec<f64> = LAPTOP_SPOTS
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != 1)
            .map(|(_, s)| s.weight)
            .collect();
        assert_eq!(ch[0].weights, want);
    }

    #[test]
    fn spot_table_lookup_matches_current_legacy_or_neither() {
        let current: Vec<String> = LAPTOP_SPOTS.iter().map(Spot::describe).collect();
        assert_eq!(spot_table_for(&current), Some(&LAPTOP_SPOTS[..]));
        assert_eq!(spot_weights(&LAPTOP_SPOTS, 3), vec![1.0, 1.0, 0.5]);

        let legacy: Vec<String> = LEGACY_LAPTOP_SPOTS.iter().map(Spot::describe).collect();
        assert_eq!(spot_table_for(&legacy), Some(&LEGACY_LAPTOP_SPOTS[..]));
        assert_eq!(
            spot_weights(&LEGACY_LAPTOP_SPOTS, 8),
            vec![1.0, 0.25, 0.25, 0.25, 1.0, 0.25, 0.25, 0.25]
        );

        let custom = vec!["driver seat".to_string(), "passenger seat".to_string()];
        assert_eq!(spot_table_for(&custom), None);
        assert_eq!(spot_weights(&[], custom.len()), vec![1.0, 1.0]);
        assert_eq!(spot_label(&[], &custom, 0), "driver seat");
        assert_eq!(spot_label(&[], &custom, 1), "passenger seat");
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
        let labels: Vec<String> = opened
            .session
            .manifest
            .spots
            .iter()
            .map(|s| s.label.clone())
            .collect();
        let table = spot_table_for(&labels).unwrap_or(&[]);
        let n_spots = opened.session.manifest.spots.len().max(LAPTOP_SPOTS.len());
        let spots: Vec<Option<SpotMeasurement>> = (1..=n_spots)
            .map(|i| SpotMeasurement::from_captures(i, &opened.session.captures, cal.as_ref()))
            .collect();
        assert!(spots.iter().all(Option::is_some), "every spot measured");
        let weights = spot_weights(table, spots.len());
        let mut text = String::new();
        for ch in crate::review::build_channel_measurements(&spots, &weights, cal.as_ref()) {
            writeln!(text, "channel {} {}", ch.name, ch.positions.len()).unwrap();
            for p in &ch.positions {
                let cells: Vec<String> = p.iter().map(|x| format!("{x:e}")).collect();
                writeln!(text, "{}", cells.join(" ")).unwrap();
            }
        }
        std::fs::write(out, text).expect("write dump");
    }

    fn synth_capture(take: usize, spoiled: bool, adjust: Option<Vec<f64>>) -> SessionCapture {
        const FS: f64 = 48_000.0;
        const PRE: usize = 4_096;
        let mut sp = SweepParams::laptop(FS);
        sp.amplitude = 0.28;
        let sweep = Sweep::new(sp);
        let mut rp = RefParams::default_at(FS);
        rp.amplitude = 0.28;
        let reference = rp.signal();
        let tail_s = 1.25;
        let plan = StimulusPlan::new(1, 0, 0, &sweep, &rp, tail_s);
        let stim = plan.render(&sweep, &reference).remove(0);
        let mut sys = flatfield_dsp::sim::SimSystem::laptop(FS);
        sys.latency_s = 0.05;
        sys.snr_db = Some(70.0);
        sys.seed = take as u64;
        let y = sys.run(&stim, plan.len + (0.6 * FS) as usize);
        let mut samples = vec![0.0f32; PRE];
        samples.extend(y.iter().map(|&v| v as f32));
        let mut entry = flatfield_session::CaptureEntry::sweep(
            1,
            "Left",
            vec![0],
            take,
            48_000,
            flatfield_session::StimulusParams::standard(sp, rp, tail_s, -11.0, -10.0),
        );
        entry.playback_start_sample = PRE;
        entry.spoiled = spoiled;
        entry.model_adjust_db = adjust;
        SessionCapture::new(entry, samples)
    }

    #[test]
    fn spoiled_take_model_adjust_is_ignored() {
        let centres = flatfield_dsp::push::centres();
        let mut bogus = vec![0.0; centres.len()];
        for (v, &c) in bogus.iter_mut().zip(&centres) {
            if (100.0..=220.0).contains(&c) {
                *v = 25.0;
            }
        }
        let clean = vec![synth_capture(1, false, None)];
        let with_spoiled = vec![
            synth_capture(1, false, None),
            synth_capture(2, true, Some(bogus)),
        ];
        let base = SpotMeasurement::from_captures(1, &clean, None).expect("clean");
        let got = SpotMeasurement::from_captures(1, &with_spoiled, None).expect("with spoiled");
        assert!(
            got.curves[0].curve.adjust_db.is_empty(),
            "spoiled take's model_adjust_db must be ignored, got {:?}",
            got.curves[0].curve.adjust_db
        );
        for (i, (&a, &b)) in base.curves[0]
            .curve
            .uncalibrated_db
            .iter()
            .zip(&got.curves[0].curve.uncalibrated_db)
            .enumerate()
        {
            assert!(
                (a - b).abs() < 1.0,
                "spoiled take shifted curve at {} Hz: {a:.2} vs {b:.2}",
                base.curves[0].curve.freqs_hz[i]
            );
        }
    }

    #[test]
    fn close_mic_bass_is_not_corrupted_by_ear_model_adjust() {
        const FS: f64 = 48_000.0;
        let mut sp = SweepParams::laptop(FS);
        sp.amplitude = 0.28;
        let sweep = Sweep::new(sp);
        let rp = RefParams::default_at(FS);
        let reference = rp.signal();
        let plan = StimulusPlan::new(1, 0, 0, &sweep, &rp, 1.25);
        let stim = plan.render(&sweep, &reference).remove(0);

        // Ear sweep with noisy sub-bass (high-passed at 350 Hz + room noise) so join_close_mic engages.
        let mut ear_sys = flatfield_dsp::sim::SimSystem::laptop(FS);
        ear_sys.speaker = flatfield_dsp::biquad::Cascade::from_specs(
            &[flatfield_dsp::biquad::FilterSpec::Highpass {
                f0: 350.0,
                q: 0.707,
            }],
            FS,
        );
        ear_sys.gain *= 0.25;
        ear_sys.snr_db = Some(35.0);
        ear_sys.seed = 11;
        let ear_y = ear_sys.run(&stim, plan.len + (0.6 * FS) as usize);
        let ear_ir = timing::analyze(&ear_y, &plan, &sweep, &reference, &TimingConfig::default())
            .expect("ear ir")
            .ir;

        // Clean close-mic sweep.
        let mut near_sys = flatfield_dsp::sim::SimSystem::laptop(FS);
        near_sys.speaker = ear_sys.speaker.clone();
        near_sys.room_modes = flatfield_dsp::biquad::Cascade::default();
        near_sys.gain *= 6.0;
        near_sys.snr_db = Some(70.0);
        near_sys.seed = 12;
        let near_y = near_sys.run(&stim, plan.len + (0.6 * FS) as usize);
        let near_ir = timing::analyze(&near_y, &plan, &sweep, &reference, &TimingConfig::default())
            .expect("near ir")
            .ir;
        let near_curve = SpeakerCurve {
            label: "Left".into(),
            curve: MeasuredCurve::from_ir_band(&near_ir, None, crate::plot::NEARFIELD_F1_HZ),
            ir: Some(Arc::new(near_ir)),
        };

        let ear_room_free =
            MeasuredCurve::from_ir_room_free(&ear_ir, None, crate::plot::NEARFIELD_F1_HZ);
        let (_, fc) = join_close_mic(&ear_room_free, &near_curve.curve, None)
            .expect("join_close_mic must find a crossover");

        let centres = flatfield_dsp::push::centres();
        let mut adjust = vec![0.0; centres.len()];
        for (v, &c) in adjust.iter_mut().zip(&centres) {
            if c < fc {
                *v = 14.69;
            } else if c < 2.0 * fc {
                *v = 8.06;
            } else if (900.0..=1_100.0).contains(&c) {
                *v = 2.5;
            }
        }

        let base_curve = MeasuredCurve::from_ir_band(&ear_ir, None, crate::plot::NEARFIELD_F1_HZ);
        let mut adj_curve = base_curve.clone();
        adj_curve.adjust(&adjust);

        let spot_base = SpotMeasurement {
            curves: vec![SpeakerCurve {
                label: "Left".into(),
                curve: base_curve,
                ir: Some(Arc::new(ear_ir.clone())),
            }],
            targets: Vec::new(),
        }
        .for_setup(true, std::slice::from_ref(&near_curve), None);

        let spot_adj = SpotMeasurement {
            curves: vec![SpeakerCurve {
                label: "Left".into(),
                curve: adj_curve,
                ir: Some(Arc::new(ear_ir)),
            }],
            targets: Vec::new(),
        }
        .for_setup(true, &[near_curve], None);

        let b = &spot_base.curves[0].curve;
        let a = &spot_adj.curves[0].curve;
        let a_solver = a.solver_uncalibrated_db();
        let b_solver = b.solver_uncalibrated_db();
        for (i, &f) in b.freqs_hz.iter().enumerate() {
            // DSP-8: displayed plain measurement must never be altered by model_adjust_db.
            assert!(
                (a.uncalibrated_db[i] - b.uncalibrated_db[i]).abs() < 1e-6,
                "plain measurement at {f:.1} Hz was altered by model_adjust_db: {:.2} vs {:.2}",
                a.uncalibrated_db[i],
                b.uncalibrated_db[i]
            );
            if f < fc {
                assert!(
                    (a_solver[i] - b_solver[i]).abs() < 1e-6,
                    "close-mic bass at {f:.1} Hz (< fc={fc:.1}) was corrupted: {:.2} vs {:.2}",
                    a_solver[i],
                    b_solver[i]
                );
            }
            if f <= 1.5 * fc {
                assert!(
                    (a_solver[i] - b_solver[i]).abs() < 1e-6,
                    "close-mic blend at {f:.1} Hz (< 2*fc={:.1}) was corrupted: {:.2} vs {:.2}",
                    2.0 * fc,
                    a_solver[i],
                    b_solver[i]
                );
            }
            if (985.0..=1_015.0).contains(&f) && 2.0 * fc < 900.0 {
                assert!(
                    (a_solver[i] - b_solver[i] - 2.5).abs() < 0.2,
                    "ear-band adjustment above join at {f:.1} Hz should be kept for solver: {:.2} vs {:.2}",
                    a_solver[i] - b_solver[i],
                    2.5
                );
            }
        }
    }

    /// DSP-8: identical audio with vs without `model_adjust_db` must produce the exact
    /// same plain `MeasuredCurve` and Review "before" curve, while the solved correction
    /// reflects `model_adjust_db` so reopening a session keeps its correction.
    #[test]
    fn model_adjust_keeps_before_curve_plain_and_steers_solver() {
        let centres = flatfield_dsp::push::centres();
        let mut adj = vec![0.0; centres.len()];
        for (a, &hz) in adj.iter_mut().zip(&centres) {
            if (3_000.0..=5_500.0).contains(&hz) {
                *a = 4.0;
            }
        }

        let plain_caps = vec![synth_capture(1, false, None)];
        let adj_caps = vec![synth_capture(1, false, Some(adj))];
        let plain_spot = SpotMeasurement::from_captures(1, &plain_caps, None).expect("plain");
        let adj_spot = SpotMeasurement::from_captures(1, &adj_caps, None).expect("adj");

        // 1. Plain MeasuredCurve is bit-identical.
        assert_eq!(
            plain_spot.curves[0].curve.uncalibrated_db,
            adj_spot.curves[0].curve.uncalibrated_db
        );
        assert_eq!(
            plain_spot.curves[0].curve.points,
            adj_spot.curves[0].curve.points
        );

        // 2. Review's "before" curve is identical, while its correction reflects the model.
        let decisions = crate::review::Decisions::for_scenario(ScenarioKind::Laptop);
        let solve = |spot: &SpotMeasurement| {
            let spots = [Some(spot.clone())];
            let display = crate::review::build_channel_measurements(&spots, &[1.0], None);
            let solver = crate::review::build_solver_channel_measurements(&spots, &[1.0], None);
            crate::review::compute_solve_with_solver_until(
                &decisions,
                &display,
                &solver,
                None,
                flatfield_dsp::optimize::REPEAT_FLOOR_DB,
                &|| false,
            )
            .expect("solved")
        };
        let s_plain = solve(&plain_spot);
        let s_adj = solve(&adj_spot);
        let before_diff = s_plain.speaker_plots[0]
            .overall_measured
            .iter()
            .zip(&s_adj.speaker_plots[0].overall_measured)
            .map(|(a, b)| (a.y - b.y).abs())
            .fold(0.0f64, f64::max);
        assert!(
            before_diff < 1e-9,
            "Review before curve changed by {before_diff:.6} dB under model_adjust_db"
        );
        let freqs = flatfield_dsp::target::grid();
        let i4k = freqs.partition_point(|&f| f < 4_000.0);
        let shape_at = |s: &crate::review::SolvedReview| {
            let c = &s.primary.correction;
            c.response_db(0, 48_000.0, &freqs)[i4k] - (c.preamp_db + c.channels[0].gain_db)
        };
        let c_plain = shape_at(&s_plain);
        let c_adj = shape_at(&s_adj);
        assert!(
            c_plain - c_adj > 2.0,
            "solver correction must reflect +4 dB model_adjust_db: plain={c_plain:.2}, adj={c_adj:.2}"
        );
    }

    /// DSP-18: `spots::average_curve` uses the exact same mid-band-normalized weighted
    /// power average as `flatfield_dsp::target::seat_average` and Review.
    #[test]
    fn average_curve_uses_same_seat_power_average_as_target_and_review() {
        let freqs = flatfield_dsp::target::grid();
        let n = freqs.len();
        let mk = |vals: Vec<f64>| {
            let mut c = MeasuredCurve {
                freqs_hz: freqs.clone(),
                uncalibrated_db: vals,
                points: Vec::new(),
                calibrated: false,
                f_lo: crate::plot::NEARFIELD_F1_HZ,
                quiet: vec![false; n],
                room_free_from_hz: None,
                adjust_db: Vec::new(),
            };
            c.apply_calibration(None);
            c
        };
        let a = mk(freqs
            .iter()
            .map(|&f| if f < 500.0 { -12.0 } else { 0.0 })
            .collect());
        let b = mk(vec![0.0; n]);
        let avg = average_curve(&[(&a, 1.0), (&b, 1.0)], None).expect("avg");
        let i100 = freqs.partition_point(|&f| f < 100.0);
        let i1k = freqs.partition_point(|&f| f < 1_000.0);
        let want100 = 10.0 * ((10f64.powf(-1.2) + 1.0) / 2.0).log10();
        assert!(
            (avg.uncalibrated_db[i100] - want100).abs() < 1e-6,
            "100 Hz: {} vs {want100}",
            avg.uncalibrated_db[i100]
        );
        assert!(avg.uncalibrated_db[i1k].abs() < 1e-6);
    }
}
