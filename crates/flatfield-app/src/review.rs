//! Review correction screen (SPEC §4 step 6, §7.1–7.3, §7.5, §7.5.1).
//!
//! Simple by default: the before/after graphs, one plain result line, and
//! nothing else. Every control lives behind one "Advanced settings"
//! disclosure button, with a "Reset to defaults" at the end of that section —
//! a person who never opens it can still measure, review and export.
//!
//! Shows one graph per speaker with what was measured (each spot as a faint line
//! plus the overall view), the target curve, and the predicted result with the
//! correction. The four plain-language controls ("Bass", "Treble tilt",
//! "Maximum boost", "Correct up to"), latency as a fixed fact ("No added
//! delay"), the channel-mode choice in plain words with a one-line
//! explanation each, and the filter list per speaker are all inside the
//! Advanced section.
//!
//! The optimizer runs on a background thread so the UI never blocks (`frame_cost.rs`).
//! While a solve is in flight, the previous curves remain visible and the top card
//! shows a spinner with "Working out your correction…". Knob drags are debounced and trigger a solve only after
//! settling. The Advanced filter list is held back until the landed solve
//! matches the chosen channel mode, so the other mode's per-channel values
//! are never shown as current.

use crate::chart::{FrequencyChart, Header, Line};
use crate::icons::paint_status_dot;
use crate::plot::{NEARFIELD_F1_HZ, PlotPoint};
use crate::spots::SpotMeasurement;
use crate::theme::{
    CARD_GUTTER, CARD_PADDING, MIN_HIT_TARGET, RADIUS_CARD, RADIUS_CHIP, SPACE_MD, SPACE_SM,
    SPACE_XS, Tokens, heading_style,
};
use egui::{
    Align, Color32, CornerRadius, Frame, Layout, Margin, RichText, Slider, Stroke, TextStyle, vec2,
};
use flatfield_audio::spot::TOGETHER_LABEL;
use flatfield_cal::Calibration;
use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::correction::{ChannelMode, Constraints, Correction};
use flatfield_dsp::curves::HouseCurve;
use flatfield_dsp::optimize::{
    Engine, Ideal, LINK_HZ, REPEAT_FLOOR_DB, Realized, Stop, balance_pairs_partly_until,
    balance_pairs_until, ideal_until, never, realize_for, realize_until, solve_from,
};
use flatfield_dsp::push::{self, Limits};
use flatfield_dsp::target::{ChannelMeasurements, ChannelRegion, Rules, Target, grid, prepare};
use flatfield_export::Profile;
use flatfield_session::model::ScenarioKind;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What every screen says while the correction is being worked out.
pub(crate) const WORKING_TITLE: &str = "Working out your correction…";
/// Height of the row holding a working state, the same when nothing is running.
pub(crate) const WORK_ROW_H: f32 = 36.0;

/// Spinner, what is happening, and one plain line about it.
pub(crate) fn working_label(ui: &mut egui::Ui, tokens: &Tokens, title: &str, detail: &str) {
    ui.add(egui::Spinner::new().size(22.0).color(tokens.accent_text));
    ui.add_space(SPACE_XS);
    ui.label(
        RichText::new(title)
            .text_style(heading_style())
            .color(tokens.accent_text),
    );
    ui.add_space(SPACE_SM);
    ui.add(
        egui::Label::new(
            RichText::new(detail)
                .text_style(TextStyle::Small)
                .color(tokens.text),
        )
        .truncate(),
    );
}

/// Debounce window after a slider drag before launching a background solve.
pub const DEBOUNCE_MS: u64 = 120;

/// The house curve chosen on Review, as stored in `decisions.json` (SPEC §5.5, §7.1).
/// Sessions saved before house curves name `nearfield` and `room`: they open as the
/// Laptop and Harman room curves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetPreset {
    #[default]
    #[serde(alias = "nearfield")]
    Laptop,
    Flat,
    #[serde(alias = "room")]
    HarmanRoom,
    Bk1974,
    GentleTilt,
    Car,
}

impl TargetPreset {
    /// The name the Laptop curve had before house curves (still used by older callers).
    #[allow(non_upper_case_globals)]
    pub const Nearfield: Self = Self::Laptop;

    #[must_use]
    pub const fn curve(self) -> HouseCurve {
        match self {
            Self::Laptop => HouseCurve::Laptop,
            Self::Flat => HouseCurve::Flat,
            Self::HarmanRoom => HouseCurve::HarmanRoom,
            Self::Bk1974 => HouseCurve::Bk1974,
            Self::GentleTilt => HouseCurve::GentleTilt,
            Self::Car => HouseCurve::Car,
        }
    }

    #[must_use]
    pub const fn from_curve(c: HouseCurve) -> Self {
        match c {
            HouseCurve::Laptop => Self::Laptop,
            HouseCurve::Flat => Self::Flat,
            HouseCurve::HarmanRoom => Self::HarmanRoom,
            HouseCurve::Bk1974 => Self::Bk1974,
            HouseCurve::GentleTilt => Self::GentleTilt,
            HouseCurve::Car => Self::Car,
        }
    }
}

/// The house curves offered for a scenario, its default first (SPEC "house curves", §3):
/// Laptop and legacy Desktop start from the Laptop curve, legacy Desktop workstation from
/// Flat, Stereo, legacy Stereo room and Home theater from Harman room, legacy Car and Van
/// from Car. Flat is always offered; each scenario leaves out the other scenarios' special
/// curve (no Car curve for Laptop or Stereo, and so on).
#[must_use]
pub fn curves_for(scenario: ScenarioKind) -> Vec<HouseCurve> {
    use HouseCurve::{Bk1974, Car, Flat, GentleTilt, HarmanRoom, Laptop};
    match scenario {
        ScenarioKind::Laptop | ScenarioKind::Desktop => {
            vec![Laptop, Flat, HarmanRoom, Bk1974, GentleTilt]
        }
        ScenarioKind::DesktopWorkstation => {
            vec![Flat, Laptop, HarmanRoom, Bk1974, GentleTilt]
        }
        ScenarioKind::Stereo | ScenarioKind::HomeTheater => {
            vec![HarmanRoom, Flat, Bk1974, GentleTilt, Laptop]
        }
        ScenarioKind::StereoRoom => {
            vec![HarmanRoom, Flat, Bk1974, GentleTilt]
        }
        ScenarioKind::Car | ScenarioKind::Van => vec![Car, Flat, HarmanRoom, Bk1974, GentleTilt],
    }
}

/// The scenario's default curve.
#[must_use]
pub fn default_curve(scenario: ScenarioKind) -> HouseCurve {
    curves_for(scenario)[0]
}

/// The single measured target curve's solve for one set of measurements and knobs,
/// filled in the background. Review locks to this curve and Export writes only this curve.
#[derive(Debug, Default)]
pub struct CurveSet {
    /// Monotonic id assigned when the set is created (never reused across clears).
    id: u64,
    /// The single active target curve being solved.
    pub order: Vec<HouseCurve>,
    /// The active target curve.
    pub recommended: Option<HouseCurve>,
    done: Mutex<BTreeMap<HouseCurve, SolvedReview>>,
    cancel: AtomicBool,
}

impl CurveSet {
    fn new(id: u64, order: Vec<HouseCurve>, recommended: HouseCurve) -> Self {
        Self {
            id,
            order,
            recommended: Some(recommended),
            ..Self::default()
        }
    }

    /// The solve for `curve`, once it is ready (its own `curves` field is empty).
    #[must_use]
    pub fn get(&self, curve: HouseCurve) -> Option<SolvedReview> {
        self.done.lock().ok()?.get(&curve).cloned()
    }

    #[must_use]
    pub fn is_ready(&self, curve: HouseCurve) -> bool {
        self.done.lock().is_ok_and(|d| d.contains_key(&curve))
    }

    /// Every curve in [`Self::order`] is solved.
    #[must_use]
    pub fn all_ready(&self) -> bool {
        self.done
            .lock()
            .is_ok_and(|d| self.order.iter().all(|c| d.contains_key(c)))
    }

    fn put(&self, s: SolvedReview) {
        if let Ok(mut d) = self.done.lock() {
            d.insert(s.decisions.target.curve(), s);
        }
    }
}

/// How the correction is shared between channels (`decisions.json`, SPEC §7.5.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelModeChoice {
    /// Independent below 500 Hz, shared above (default for stereo).
    #[default]
    Linked,
    /// Independent filters per speaker.
    PerSpeaker,
    /// One shared EQ applied to all speakers.
    SameForBoth,
}

impl ChannelModeChoice {
    pub const ALL: [Self; 3] = [Self::Linked, Self::PerSpeaker, Self::SameForBoth];

    /// Plain words a regular person understands (project rule: nothing
    /// confusing or ambiguous). The default says so in its name.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Linked => "Bass separate, treble shared (default)",
            Self::PerSpeaker => "Each speaker separately",
            Self::SameForBoth => "One correction for both speakers",
        }
    }

    /// One line under the choice saying what it means and when it's right.
    #[must_use]
    pub const fn explanation(self) -> &'static str {
        match self {
            Self::Linked => {
                "The usual choice: each speaker's bass is corrected on its own, \
                 and the treble correction is shared so the sound stays centered \
                 between the speakers."
            }
            Self::PerSpeaker => {
                "Every speaker gets its own full correction, bass and treble. \
                 Pick this when your speakers sound very different from each other."
            }
            Self::SameForBoth => {
                "Both speakers share the same single correction. Pick this when \
                 your player or app has only one EQ for everything."
            }
        }
    }

    #[must_use]
    pub fn to_dsp(self, channel_count: usize) -> ChannelMode {
        if channel_count <= 1 {
            return ChannelMode::PerChannel;
        }
        match self {
            Self::Linked => ChannelMode::LinkedHf { link_hz: LINK_HZ },
            Self::PerSpeaker => ChannelMode::PerChannel,
            Self::SameForBoth => ChannelMode::Global,
        }
    }
}

/// Serde-serializable user decisions on the Review screen (`decisions.json`, SPEC §5.5).
///
/// `bass_db` and `treble_tilt_db_per_oct` are adjustments added on top of the
/// selected house curve (`target`), both starting at `0.0`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Decisions {
    /// The setup determines the filter spacing independently of the chosen curve
    /// and any available room-free readings. Stored in the session manifest.
    #[serde(skip)]
    pub scenario: ScenarioKind,
    /// House curve (Laptop scenario default: `Laptop`).
    pub target: TargetPreset,
    /// Bass level shelf below 120 Hz on top of the curve, dB (`-6.0..=+6.0`, default 0).
    pub bass_db: f64,
    /// Treble tilt above 1 kHz on top of the curve, dB per octave (`-2.0..=+1.0`,
    /// default 0).
    pub treble_tilt_db_per_oct: f64,
    /// Maximum boost of the combined correction, dB (default `6.0`).
    pub max_boost_db: f64,
    /// Full correction upper limit, Hz (default `10_000.0`).
    pub correct_up_to_hz: f64,
    /// Channel mode selection (`Linked` by default for stereo).
    pub channel_mode: ChannelModeChoice,
    /// Each speaker's boost limits as the Measure loop measured them (empty: none
    /// measured; every band may be lifted to [`push::CEILING_DB`]). `max_boost_db` turns
    /// them down.
    pub proven: Vec<ProvenSpeaker>,
    /// True after a close-mic failure when the user chose "Continue without it".
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub close_mic_skipped: bool,
    /// The Measure loop is solving: each band may boost to its next try, not only to
    /// what is proven.
    #[serde(skip)]
    pub pushing: bool,
    /// The lowest frequency the measurements being solved were swept from, Hz
    /// ([`swept_from_hz`]): nothing below it was measured, so nothing there is
    /// corrected. 0: the current sweep's ([`NEARFIELD_F1_HZ`]).
    #[serde(skip)]
    pub swept_from_hz: f64,
    /// The measurements being solved are room-free from this frequency up
    /// ([`room_free_from_hz`]); `None`: in-room.
    #[serde(skip)]
    pub room_free_from_hz: Option<f64>,
}

/// One speaker's measured boost limits, as saved (`decisions.json`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProvenSpeaker {
    /// Engine label ("Left", "Right").
    pub label: String,
    /// What the bands' numbers mean ([`PROVEN_VERSION`]); 0 in files saved before it.
    #[serde(default)]
    pub version: u32,
    pub bands: Vec<ProvenBand>,
}

/// [`ProvenSpeaker::version`] of limits that are boosts over the rest of the sweep
/// ([`push`]). Files saved before it (version 0) kept levels over the plain sweep, held
/// by the room above the measuring level: the owner's session of 2026-12-07, measured
/// 1 dB under the output ceiling, saved "clean to +1.0 dB" for every band, and "distorts"
/// where a sweep 1 dB louder read distortion the plain sweep's noise had hidden. Neither
/// says anything about a lift played with the rest turned down, so such limits are
/// dropped when read.
pub const PROVEN_VERSION: u32 = 2;

/// One band of [`ProvenSpeaker`] (see [`push::Band`]).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProvenBand {
    pub hz: f64,
    pub clean_db: f64,
    #[serde(default)]
    pub bad_db: Option<f64>,
    /// "open", "ceiling", "distorts", "no_rise".
    pub why: ProvenWhy,
}

/// Why a band's boost stops ([`push::Why`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvenWhy {
    Open,
    Ceiling,
    Distorts,
    NoRise,
}

impl ProvenSpeaker {
    /// The limits as the DSP keeps them.
    #[must_use]
    pub fn limits(&self) -> Limits {
        let mut l = Limits::new();
        for b in &mut l.bands {
            if let Some(p) = self
                .bands
                .iter()
                .find(|p| (p.hz / b.hz).log2().abs() < 0.05)
            {
                b.clean_db = p.clean_db;
                b.bad_db = p.bad_db;
                b.stalled = false;
                b.why = match p.why {
                    ProvenWhy::Open => push::Why::Open,
                    ProvenWhy::Ceiling => push::Why::Ceiling,
                    ProvenWhy::Distorts => push::Why::Distorts,
                    ProvenWhy::NoRise => push::Why::NoRise,
                };
            }
        }
        l
    }

    #[must_use]
    pub fn from_limits(label: &str, l: &Limits) -> Self {
        Self {
            label: label.to_string(),
            version: PROVEN_VERSION,
            bands: l
                .bands
                .iter()
                .map(|b| ProvenBand {
                    hz: b.hz,
                    clean_db: b.clean_db,
                    bad_db: b.bad_db,
                    why: match b.why {
                        push::Why::Open => ProvenWhy::Open,
                        push::Why::Ceiling => ProvenWhy::Ceiling,
                        push::Why::Distorts => ProvenWhy::Distorts,
                        push::Why::NoRise => ProvenWhy::NoRise,
                    },
                })
                .collect(),
        }
    }

    /// Whether any band was measured through a boost.
    #[must_use]
    pub fn measured(&self) -> bool {
        self.bands
            .iter()
            .any(|b| b.clean_db > 0.0 || b.bad_db.is_some())
    }
}

impl<'de> Deserialize<'de> for Decisions {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum RawTarget {
            Laptop,
            Flat,
            HarmanRoom,
            Bk1974,
            GentleTilt,
            Car,
            Nearfield,
            Room,
        }

        #[derive(Deserialize)]
        struct RawDecisions {
            target: RawTarget,
            bass_db: f64,
            treble_tilt_db_per_oct: f64,
            max_boost_db: f64,
            correct_up_to_hz: f64,
            channel_mode: ChannelModeChoice,
            #[serde(default)]
            proven: Vec<ProvenSpeaker>,
            #[serde(default)]
            close_mic_skipped: bool,
        }

        let raw = RawDecisions::deserialize(deserializer)?;
        let (target, legacy) = match raw.target {
            RawTarget::Laptop => (TargetPreset::Laptop, false),
            RawTarget::Flat => (TargetPreset::Flat, false),
            RawTarget::HarmanRoom => (TargetPreset::HarmanRoom, false),
            RawTarget::Bk1974 => (TargetPreset::Bk1974, false),
            RawTarget::GentleTilt => (TargetPreset::GentleTilt, false),
            RawTarget::Car => (TargetPreset::Car, false),
            // Pre-house-curve files stored the preset's tilt/bass in these knobs;
            // reset them to 0 so the house curve is not double-applied.
            RawTarget::Nearfield => (TargetPreset::Laptop, true),
            RawTarget::Room => (TargetPreset::HarmanRoom, true),
        };
        Ok(Self {
            scenario: ScenarioKind::Laptop,
            target,
            bass_db: if legacy { 0.0 } else { raw.bass_db },
            treble_tilt_db_per_oct: if legacy {
                0.0
            } else {
                raw.treble_tilt_db_per_oct
            },
            max_boost_db: raw.max_boost_db,
            // 10 kHz was the default every session saved before 2026-12-07, never a
            // choice: it reads as the full range.
            correct_up_to_hz: if raw.correct_up_to_hz == 10_000.0 {
                FULL_RANGE_HZ
            } else {
                raw.correct_up_to_hz
            },
            channel_mode: raw.channel_mode,
            proven: raw
                .proven
                .into_iter()
                .filter(|p| p.version >= PROVEN_VERSION)
                .collect(),
            close_mic_skipped: raw.close_mic_skipped,
            pushing: false,
            swept_from_hz: 0.0,
            room_free_from_hz: None,
        })
    }
}

impl Default for Decisions {
    fn default() -> Self {
        Self::for_scenario(ScenarioKind::Laptop)
    }
}

/// "Correct up to" at its default: the top of the range, Hz.
pub const FULL_RANGE_HZ: f64 = 20_000.0;

impl Decisions {
    /// The starting point for a scenario: its default curve, both knobs at zero.
    #[must_use]
    pub fn for_scenario(scenario: ScenarioKind) -> Self {
        Self {
            scenario,
            target: TargetPreset::from_curve(default_curve(scenario)),
            bass_db: 0.0,
            treble_tilt_db_per_oct: 0.0,
            // As far as each speaker proves it can go.
            max_boost_db: push::CEILING_DB,
            correct_up_to_hz: FULL_RANGE_HZ,
            channel_mode: ChannelModeChoice::Linked,
            proven: Vec::new(),
            close_mic_skipped: false,
            pushing: false,
            swept_from_hz: 0.0,
            room_free_from_hz: None,
        }
    }

    #[must_use]
    pub fn to_target(&self) -> Target {
        Target {
            curve: self.target.curve(),
            bass_db: self.bass_db,
            tilt_db_per_octave: self.treble_tilt_db_per_oct,
        }
    }

    /// The rules without measured limits: every band may be lifted to `max_boost_db`
    /// ([`push::CEILING_DB`] unless the person turned it down). No smaller number stands
    /// in for a measurement (owner 2026-12-07); the preamp keeps the exact preset under
    /// full scale and the loudness line says what the lift costs.
    #[must_use]
    pub fn to_rules(&self) -> Rules {
        Rules {
            boost_cap_db: self.max_boost_db.min(push::CEILING_DB),
            low_limit_hz: self.swept_from_hz.max(NEARFIELD_F1_HZ),
            // The whole range the speaker plays unless the person turned it down: up to
            // the top of the grid, less only what measured too quiet to trust (owner
            // 2026-12-07). Nothing is "broad only".
            upper_limit_hz: Some(self.correct_up_to_hz),
            broad_above_limit: false,
            room_free_from_hz: self.room_free_from_hz,
            // Archived setups used the same spacing as Laptop. Keep their filters
            // reproducible even when the saved target is a room curve.
            ..if self.scenario == ScenarioKind::Stereo {
                Rules::room()
            } else {
                Rules::nearfield()
            }
        }
    }

    /// The rules for `channels`: with measured limits, each band's own limit (its next
    /// try while the Measure loop is [`Self::pushing`]; a band nothing failed in may be
    /// lifted to [`push::CEILING_DB`]), all turned down by `max_boost_db`.
    #[must_use]
    pub fn rules_for(&self, channels: &[ChannelMeasurements]) -> Rules {
        let mut r = self.to_rules();
        if !self.pushing && !self.proven.iter().any(ProvenSpeaker::measured) {
            return r;
        }
        let freqs = grid();
        r.boost_cap_db = self.max_boost_db;
        r.boost_db = Some(
            channels
                .iter()
                .map(|ch| self.limits_for(&ch.name).grid(&freqs, self.pushing))
                .collect(),
        );
        r
    }

    /// Speaker `label`'s measured limits (nothing measured: [`Limits::new`]).
    #[must_use]
    pub fn limits_for(&self, label: &str) -> Limits {
        self.proven
            .iter()
            .find(|p| p.label == label)
            .map_or_else(Limits::new, ProvenSpeaker::limits)
    }

    /// Keep `proven` as the measured limits; `pushing` while the Measure loop solves.
    pub fn set_proven(&mut self, proven: &[(String, Limits)], pushing: bool) {
        for (label, l) in proven {
            let p = ProvenSpeaker::from_limits(label, l);
            match self.proven.iter_mut().find(|x| x.label == *label) {
                Some(x) => *x = p,
                None => self.proven.push(p),
            }
        }
        self.pushing = pushing;
    }
}

/// The lowest frequency every measured spot in `spots` was swept from, Hz, when that is
/// above [`NEARFIELD_F1_HZ`] (sessions saved before the 10 Hz sweep start at 50 Hz);
/// otherwise 0, as in untouched [`Decisions`].
#[must_use]
pub fn swept_from_hz(spots: &[Option<SpotMeasurement>]) -> f64 {
    let from = spots
        .iter()
        .flatten()
        .flat_map(|m| &m.curves)
        .map(|c| c.curve.f_lo)
        .fold(0.0, f64::max);
    if from > NEARFIELD_F1_HZ { from } else { 0.0 }
}

/// The frequency from which every speaker reading in `spots` is room-free (a laptop,
/// [`crate::plot::MeasuredCurve::from_ir_room_free`]): the highest of their gate limits; `None` when
/// any reading keeps the room, or there is none.
#[must_use]
pub fn room_free_from_hz(spots: &[Option<SpotMeasurement>]) -> Option<f64> {
    let mut from: Option<f64> = None;
    for c in spots.iter().flatten().flat_map(|m| &m.curves) {
        if c.label == TOGETHER_LABEL {
            continue;
        }
        let lo = c.curve.room_free_from_hz?;
        from = Some(from.map_or(lo, |f| f.max(lo)));
    }
    from
}

/// Precomputed plot curves for one speaker on Review.
#[derive(Clone, Debug)]
pub struct SpeakerReviewPlot {
    /// Plain channel name ("Left", "Right", or "Speaker").
    pub name: String,
    /// "Left speaker".
    pub title: String,
    /// The chart's id, `review:<name>` (see [`crate::chart::painted`]).
    pub chart_id: String,
    /// Each measured spot's level-normalized curve (`f >= 50 Hz`).
    pub spot_curves: Vec<Vec<PlotPoint>>,
    /// Spatial power average across all measured spots (`f >= 50 Hz`).
    pub overall_measured: Vec<PlotPoint>,
    /// Target curve (`f >= 50 Hz`).
    pub target_curve: Vec<PlotPoint>,
    /// Predicted response after applying the correction to the overall measured curve (`f >= 50 Hz`).
    pub predicted_curve: Vec<PlotPoint>,
    /// Lowest and highest spot curve per point (empty with one spot).
    pub spread_min: Vec<PlotPoint>,
    pub spread_max: Vec<PlotPoint>,
    /// Ranges (Hz) too quiet to measure at some spot: hatched, nothing drawn there.
    pub quiet: Vec<(f64, f64)>,
    /// The correction's filters without preamp and trim (`f >= 50 Hz`).
    pub correction: Vec<PlotPoint>,
    /// The speaker's playable low edge (its 20 dB evidence point), Hz: the corrected range
    /// starts here.
    pub lf_cutoff_hz: f64,
    /// Upper frequency limit of full correction, Hz.
    pub upper_limit_hz: f64,
    /// The top of the range the speaker plays ([`ChannelRegion::hf_cutoff_hz`]), Hz.
    pub high_edge_hz: f64,
    /// RMS error vs target before correction, dB.
    pub error_before_db: f64,
    /// RMS error vs target after correction, dB.
    pub error_after_db: f64,
    /// Chart header: unweighted RMS distance of the spot average from the target over
    /// the corrected range (low end to "Correct up to"), before and after, dB.
    pub miss_before_db: f64,
    pub miss_after_db: f64,
    /// "Closer to the curve: 2.5 → 1.4 dB · 5.0 dB quieter".
    pub loudness: String,
    /// The most lift each band of the played range was measured clean at
    /// (`push::Band::clean_db`; log10 Hz, dB): the correction strip's limit line.
    pub proven: Vec<PlotPoint>,
}

/// Complete solved correction bundle produced on the background worker thread.
#[derive(Clone, Debug)]
pub struct SolvedReview {
    pub decisions: Decisions,
    pub spot_count: usize,
    pub freqs: Vec<f64>,
    pub regions: Vec<ChannelRegion>,
    pub ideal: Ideal,
    /// Pre-pair-balancing `(regions, ideal)` kept so [`realize_one_eq`] and `Global`
    /// export profiles match `ChannelModeChoice::SameForBoth` identically.
    pub unpaired: Option<Arc<(Vec<ChannelRegion>, Ideal)>>,
    /// The channel mode this solve used.
    pub mode: ChannelMode,
    /// Which solve this is (increases with every solve); Export uses it to know
    /// when its per-app numbers are out of date.
    pub generation: u64,
    /// Id of the export profile `primary` was realized for.
    pub primary_profile_id: String,
    /// Realized correction shown on Review (the PipeWire profile's limits).
    pub primary: Realized,
    /// Plot data per speaker channel.
    pub speaker_plots: Vec<SpeakerReviewPlot>,
    /// Region-wide RMS error before correction across all channels and spots, dB.
    pub before_error_db: f64,
    /// Region-wide RMS error after correction across all channels and spots, dB.
    pub after_error_db: f64,
    /// Summary sentence shown at the top of Review.
    pub summary_sentence: String,
    /// Every curve's solve for the same measurements and knobs (empty inside the set's
    /// own entries).
    pub curves: Arc<CurveSet>,
}

/// A session's one distance from its target, before and after, dB: each speaker's
/// header number ([`SpeakerReviewPlot::miss_before_db`], `miss_after_db`), RMS over the
/// speakers. Review's summary, Measure and the session list all show this.
#[must_use]
pub fn session_miss(plots: &[SpeakerReviewPlot]) -> (f64, f64) {
    let n = plots.len().max(1) as f64;
    let rms = |f: fn(&SpeakerReviewPlot) -> f64| {
        (plots.iter().map(|p| f(p).powi(2)).sum::<f64>() / n).sqrt()
    };
    (rms(|p| p.miss_before_db), rms(|p| p.miss_after_db))
}

impl SolvedReview {
    /// [`session_miss`] of this solve.
    #[must_use]
    pub fn session_miss(&self) -> (f64, f64) {
        session_miss(&self.speaker_plots)
    }

    /// The house curve this solve aims at.
    #[must_use]
    pub fn curve(&self) -> HouseCurve {
        self.decisions.target.curve()
    }

    /// The solve for `curve` from the same set: this one for its own curve (so a
    /// refined copy keeps its refined correction), else the set's, once ready.
    #[must_use]
    pub fn for_curve(&self, curve: HouseCurve) -> Option<SolvedReview> {
        if curve == self.curve() {
            return Some(self.clone());
        }
        self.curves.get(curve)
    }
}

/// State of the Review screen.
pub struct ReviewState {
    decisions: Decisions,
    advanced_open: bool,
    solved: Option<SolvedReview>,
    /// The curve set being filled (or filled) for the current measurements and knobs.
    set: Option<Arc<CurveSet>>,
    /// Monotonic id for the next curve set started.
    next_set_id: u64,
    /// Which set id and curve `solved` was landed from.
    landed: Option<(u64, HouseCurve)>,
    /// Increases every time a different solve lands on screen (a new set or a switch).
    generation: u64,
    /// Background solves started (one per change of measurements, target, or knobs).
    solves_started: usize,
    /// Fingerprint of the measured spots + calibration + decisions last queued or solved.
    last_key: Option<SolveKey>,
    /// Set by `notify_measurements_changed` so `poll` re-checks measurements even mid-solve.
    measurements_dirty: bool,
    /// When a knob was last dragged; once settled (or released), a solve starts.
    debounce_until: Option<Instant>,
    /// Artificial delay for testing responsiveness while a solve is running.
    solve_delay_ms: u64,
    /// How long a dragged knob must rest before a solve starts.
    debounce_ms: u64,
}

/// Fingerprint of everything the solve reads, so Review re-solves only when the
/// correction would change: the user's decisions (including target curve), every
/// channel's curves (all grid points, exact `f64` bits — no sampling), which spots
/// are present, and the whole calibration table (all rows, not one sampled frequency).
#[derive(Clone, Debug, PartialEq)]
struct SolveKey {
    decisions: Decisions,
    spot_count: usize,
    cal_present: bool,
    /// Hash of every channel's name, spot presence, weights and full curves,
    /// plus every calibration row.
    inputs: u64,
}

impl Default for ReviewState {
    fn default() -> Self {
        Self::new()
    }
}

impl ReviewState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            decisions: Decisions::default(),
            advanced_open: false,
            solved: None,
            set: None,
            next_set_id: 1,
            landed: None,
            generation: 0,
            solves_started: 0,
            last_key: None,
            measurements_dirty: false,
            debounce_until: None,
            solve_delay_ms: 0,
            debounce_ms: DEBOUNCE_MS,
        }
    }

    #[must_use]
    pub fn decisions(&self) -> &Decisions {
        &self.decisions
    }

    pub fn set_decisions(&mut self, mut decisions: Decisions) {
        decisions.scenario = self.decisions.scenario;
        self.decisions = decisions;
        self.debounce_until = None;
    }

    #[must_use]
    /// The curve shown is still being worked out (or a dragged knob has not settled).
    pub fn is_solving(&self) -> bool {
        // Until the selected curve's solve from the current set is the one on screen.
        self.debounce_until.is_some()
            || self
                .set
                .as_ref()
                .is_some_and(|s| self.landed != Some((s.id, self.decisions.target.curve())))
    }

    /// Every offered curve is solved for the current measurements and knobs.
    #[must_use]
    pub fn all_curves_ready(&self) -> bool {
        !self.is_solving() && self.set.as_ref().is_some_and(|s| s.all_ready())
    }

    /// How many background solves have started (one per set of measurements and knobs,
    /// covering every curve). Picking a curve never adds one.
    #[must_use]
    pub fn solves_started(&self) -> usize {
        self.solves_started
    }

    /// The curves offered, the scenario default first.
    #[must_use]
    pub fn curves(&self) -> Vec<HouseCurve> {
        curves_for(self.decisions.scenario)
    }

    /// Whether `curve`'s solve is ready to show.
    #[must_use]
    pub fn is_curve_ready(&self, curve: HouseCurve) -> bool {
        self.set.as_ref().is_some_and(|s| s.is_ready(curve))
    }

    /// The scenario whose curves Review offers.
    #[must_use]
    pub fn scenario(&self) -> ScenarioKind {
        self.decisions.scenario
    }

    /// Set the scenario: offers its curves and, when it changes, selects its default.
    pub fn set_scenario(&mut self, scenario: ScenarioKind) {
        if scenario != self.decisions.scenario {
            self.set_scenario_keep_target(scenario);
            self.decisions.target = TargetPreset::from_curve(default_curve(scenario));
        }
    }

    /// Update the scenario without altering the already-locked measured target curve.
    pub fn set_scenario_keep_target(&mut self, scenario: ScenarioKind) {
        if scenario != self.decisions.scenario {
            self.decisions.scenario = scenario;
            self.debounce_until = None;
        }
    }

    /// Select the target curve up front on What you're tuning (before measuring).
    pub fn set_target_curve(&mut self, curve: HouseCurve) {
        let preset = TargetPreset::from_curve(curve);
        if self.decisions.target != preset {
            self.decisions.target = preset;
            self.debounce_until = None;
        }
    }

    /// Put the selected curve's solve on screen once the set has it.
    fn land_selected(&mut self) {
        let Some(set) = &self.set else {
            return;
        };
        let want = self.decisions.target.curve();
        let id = (set.id, want);
        if self.landed == Some(id) {
            return;
        }
        if let Some(mut res) = set.get(want) {
            self.generation += 1;
            res.generation = self.generation;
            res.curves = Arc::clone(set);
            self.solved = Some(res);
            self.landed = Some(id);
        }
    }

    #[must_use]
    pub fn solved(&self) -> Option<&SolvedReview> {
        self.solved.as_ref()
    }

    /// Set an extra worker delay in milliseconds (used by tests to verify UI responsiveness while solving).
    pub fn set_solve_delay_ms(&mut self, ms: u64) {
        self.solve_delay_ms = ms;
    }

    /// Set how long a dragged knob must rest before a solve starts (tests use a long one).
    pub fn set_debounce_ms(&mut self, ms: u64) {
        self.debounce_ms = ms;
    }

    /// Invalidate cached solve when measurements or calibration change.
    pub fn notify_measurements_changed(&mut self) {
        self.debounce_until = None;
        self.measurements_dirty = true;
    }

    /// Poll the background solve and start one when measurements, calibration, target
    /// curve, or settled knobs changed. Only the single active target curve is solved.
    pub fn poll(
        &mut self,
        ctx: &egui::Context,
        spots: &[Option<SpotMeasurement>],
        spot_weights: &[f64],
        cal: Option<&Calibration>,
    ) {
        self.decisions.swept_from_hz = swept_from_hz(spots);
        self.decisions.room_free_from_hz = room_free_from_hz(spots);
        self.land_selected();
        let filling = self.set.as_ref().is_some_and(|s| !s.all_ready());
        if filling {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        let selected_ready = !self.is_solving();
        let want = self.decisions.target.curve();
        let curve_missing = self.set.as_ref().is_none_or(|s| !s.order.contains(&want));
        let state_changed = self.measurements_dirty
            || curve_missing
            || spots.iter().all(Option::is_none)
            || self
                .last_key
                .as_ref()
                .is_none_or(|k| k.decisions != self.decisions);
        if filling && !selected_ready && self.debounce_until.is_none() && !state_changed {
            // The shown curve is on its way and nothing in Review's inputs changed:
            // rebuilding the inputs every frame would cost allocations for nothing;
            // the frame it lands on re-checks them.
            return;
        }
        self.measurements_dirty = false;

        let channels = build_channel_measurements(spots, spot_weights, cal);
        if channels.is_empty() {
            self.cancel_set();
            self.solved = None;
            self.set = None;
            self.landed = None;
            self.last_key = None;
            return;
        }
        let solver_channels = build_solver_channel_measurements(spots, spot_weights, cal);

        if let Some(until) = self.debounce_until {
            let now = Instant::now();
            if now < until {
                ctx.request_repaint_after(until.saturating_duration_since(now));
                return;
            }
            self.debounce_until = None;
        }

        let key = make_solve_key(&self.decisions, &solver_channels, cal);
        if curve_missing || self.last_key.as_ref() != Some(&key) {
            self.cancel_set();
            self.start_solve(ctx, key, channels, solver_channels);
        }
    }

    /// Stop the set being filled.
    fn cancel_set(&self) {
        if let Some(set) = &self.set {
            set.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn start_solve(
        &mut self,
        ctx: &egui::Context,
        key: SolveKey,
        channels: Vec<ChannelMeasurements>,
        solver_channels: Vec<ChannelMeasurements>,
    ) {
        self.solves_started += 1;
        self.last_key = Some(key);
        // Solve ONLY the single active target curve: never background-solve unmeasured curves.
        let want = self.decisions.target.curve();
        let set_id = self.next_set_id;
        self.next_set_id += 1;
        let set = Arc::new(CurveSet::new(set_id, vec![want], want));
        self.set = Some(Arc::clone(&set));
        let decisions = self.decisions.clone();
        let delay_ms = self.solve_delay_ms;
        let ctx_clone = ctx.clone();

        std::thread::spawn(move || {
            lower_thread_priority();
            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            if set.cancel.load(Ordering::Relaxed) {
                return;
            }
            let Some(s) = compute_solve_with_solver_until(
                &decisions,
                &channels,
                &solver_channels,
                None,
                REPEAT_FLOOR_DB,
                &|| set.cancel.load(Ordering::Relaxed),
            ) else {
                return;
            };
            // The new numbers' glyphs are drawn here, off the UI thread, so the
            // frame the solve lands on only lays them out.
            for sp in &s.speaker_plots {
                if let Some(h) = speaker_chart(sp, s.curve().name()).header {
                    h.prewarm(&ctx_clone);
                }
            }
            set.put(s);
            ctx_clone.request_repaint();
        });
    }

    /// Draw the Review screen content. Returns `true` when the user clicked
    /// "Change target & re-measure". (`_cal` is not read while drawing; the
    /// parameter keeps the call site in `app.rs` stable.)
    pub fn draw(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        tokens: &Tokens,
        spots: &[Option<SpotMeasurement>],
        _cal: Option<&Calibration>,
        compact: bool,
    ) -> bool {
        let pad = if compact { 12 } else { CARD_PADDING as i8 };
        let measured_count = spots.iter().flatten().count();
        if measured_count == 0 {
            card_frame(tokens, pad).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_min_height(160.0);
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("Nothing measured yet. Measure a spot first.")
                            .color(tokens.text_muted),
                    );
                });
            });
            return false;
        }

        // The background solve is polled once per frame in
        // `FlatfieldApp::poll_background`, before drawing; not again here.
        let solving = self.is_solving();
        let gutter = if compact { 12.0 } else { CARD_GUTTER };

        // Locked target curve banner with a button to change target & re-measure.
        let change_target = self.draw_locked_target_row(ui, tokens, pad, compact);

        // The before/after graphs, one card per speaker, full width.
        if let Some(solved) = &self.solved {
            let curve = solved.curve().name();
            for (idx, sp) in solved.speaker_plots.iter().enumerate() {
                if idx > 0 {
                    ui.add_space(gutter);
                }
                draw_speaker_graph_card(ui, tokens, sp, pad, curve);
            }
        } else {
            card_frame(tokens, pad).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_min_height(260.0);
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("The graphs appear here when it's ready.")
                            .color(tokens.text_muted),
                    );
                });
            });
        }

        // One plain result line. While a solve runs it becomes the working
        // state; the row keeps its height either way, so nothing below moves.
        ui.add_space(SPACE_SM);
        ui.allocate_ui_with_layout(
            vec2(ui.available_width(), WORK_ROW_H),
            Layout::left_to_right(Align::Center),
            |ui| {
                if solving {
                    let detail = if self.solved.is_some() {
                        "The graphs show the last result until it's ready."
                    } else {
                        "This can take a few seconds."
                    };
                    working_label(ui, tokens, WORKING_TITLE, detail);
                } else {
                    let headline = match &self.solved {
                        Some(s) => s.summary_sentence.clone(),
                        None => format!("Your {}", spot_noun(measured_count)),
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(headline)
                                .text_style(heading_style())
                                .color(tokens.text),
                        )
                        .truncate(),
                    );
                }
            },
        );

        // One text-style disclosure button: everything else lives behind it.
        ui.add_space(SPACE_XS);
        let adv_text = if self.advanced_open {
            "Advanced settings ▼"
        } else {
            "Advanced settings ▶"
        };
        let adv_btn = egui::Button::new(RichText::new(adv_text).color(tokens.accent_text))
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::NONE)
            .min_size(vec2(0.0, MIN_HIT_TARGET));
        if ui.add(adv_btn).clicked() {
            self.advanced_open = !self.advanced_open;
            ctx.request_repaint();
        }

        // The Advanced section: the controls unchanged, then the channel mode
        // and filter list, then one way back to the starting point.
        if self.advanced_open {
            ui.add_space(SPACE_XS);
            self.draw_controls_card(ui, ctx, tokens, pad);
            ui.add_space(gutter);
            self.draw_advanced_card(ui, ctx, tokens, pad);
            ui.add_space(SPACE_SM);
            let mut defaults = Decisions::for_scenario(self.decisions.scenario);
            // The measured target curve and where the sweep started belong to the
            // measurement, not to Review's Advanced knob overrides.
            defaults.target = self.decisions.target;
            defaults.swept_from_hz = self.decisions.swept_from_hz;
            defaults.room_free_from_hz = self.decisions.room_free_from_hz;
            let at_defaults = self.decisions == defaults;
            let reset_btn =
                egui::Button::new("Reset to defaults").min_size(vec2(140.0, MIN_HIT_TARGET));
            if ui.add_enabled(!at_defaults, reset_btn).clicked() {
                self.set_decisions(defaults);
                ctx.request_repaint();
            }
        }
        change_target
    }

    /// Shows the locked, empirically measured target curve and a button to return to
    /// "What you're tuning" to pick a different target curve and re-measure.
    fn draw_locked_target_row(
        &self,
        ui: &mut egui::Ui,
        tokens: &Tokens,
        pad: i8,
        compact: bool,
    ) -> bool {
        let active = self
            .solved
            .as_ref()
            .map(SolvedReview::curve)
            .unwrap_or_else(|| self.decisions.target.curve());
        let title = format!("Target: {} — measured & verified", active.name());
        let desc = format!("{}: {}.", active.name(), active.sounds_like());
        let mut change_clicked = false;
        let narrow = compact || ui.available_width() < 640.0;

        card_frame(tokens, pad.min(14)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let btn = || {
                egui::Button::new("Change target & re-measure").min_size(vec2(0.0, MIN_HIT_TARGET))
            };
            if narrow {
                ui.horizontal_wrapped(|ui| {
                    paint_status_dot(ui, 7.0, tokens.ok);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&title)
                                .text_style(heading_style())
                                .color(tokens.text),
                        )
                        .wrap(),
                    );
                });
                ui.add_space(2.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(&desc)
                            .text_style(TextStyle::Small)
                            .color(tokens.text_muted),
                    )
                    .wrap(),
                );
                ui.add_space(SPACE_XS);
                if ui.add(btn()).clicked() {
                    change_clicked = true;
                }
            } else {
                ui.horizontal(|ui| {
                    paint_status_dot(ui, 7.0, tokens.ok);
                    ui.label(
                        RichText::new(&title)
                            .text_style(heading_style())
                            .color(tokens.text),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add(btn()).clicked() {
                            change_clicked = true;
                        }
                    });
                });
                ui.add_space(2.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(&desc)
                            .text_style(TextStyle::Small)
                            .color(tokens.text_muted),
                    )
                    .wrap(),
                );
            }
        });
        ui.add_space(SPACE_SM);
        change_clicked
    }

    fn draw_controls_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        tokens: &Tokens,
        pad: i8,
    ) {
        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Sound adjustments")
                    .text_style(heading_style())
                    .color(tokens.text),
            );
            ui.add_space(SPACE_SM);

            let mut changed = false;
            let mut dragging = false;
            // Sliders fill the column (the value readout sits above, not beside them).
            ui.spacing_mut().slider_width = (ui.available_width() - 8.0).max(120.0);

            // 1. Bass (± dB)
            let bass_lbl = ui
                .horizontal(|ui| {
                    let lbl = ui.label(RichText::new("Bass").color(tokens.text));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{:+.1} dB", self.decisions.bass_db))
                                .monospace()
                                .color(tokens.text),
                        );
                    });
                    lbl
                })
                .inner;
            let bass_resp = ui
                .add(
                    Slider::new(&mut self.decisions.bass_db, -6.0..=6.0)
                        .step_by(0.5)
                        .show_value(false),
                )
                .labelled_by(bass_lbl.id);
            changed |= bass_resp.changed();
            dragging |= bass_resp.dragged();
            ui.label(
                RichText::new("Adds to or trims lows below 120 Hz, on top of the selected sound.")
                    .text_style(TextStyle::Small)
                    .color(tokens.text_muted),
            );

            ui.add_space(SPACE_SM);

            // 2. Treble tilt (dB per octave)
            let tilt_lbl = ui
                .horizontal(|ui| {
                    let lbl = ui.label(RichText::new("Treble tilt").color(tokens.text));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "{:+.1} dB/oct",
                                self.decisions.treble_tilt_db_per_oct
                            ))
                            .monospace()
                            .color(tokens.text),
                        );
                    });
                    lbl
                })
                .inner;
            let tilt_resp = ui
                .add(
                    Slider::new(&mut self.decisions.treble_tilt_db_per_oct, -2.0..=1.0)
                        .step_by(0.1)
                        .show_value(false),
                )
                .labelled_by(tilt_lbl.id);
            changed |= tilt_resp.changed();
            dragging |= tilt_resp.dragged();
            ui.label(
                RichText::new(
                    "Gentle slope above 1 kHz, on top of the selected sound (negative is warmer).",
                )
                .text_style(TextStyle::Small)
                .color(tokens.text_muted),
            );

            ui.add_space(SPACE_SM);

            // 3. Maximum boost (dB, default 6)
            let boost_lbl = ui
                .horizontal(|ui| {
                    let lbl = ui.label(RichText::new("Maximum boost").color(tokens.text));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{:.1} dB", self.decisions.max_boost_db))
                                .monospace()
                                .color(tokens.text),
                        );
                    });
                    lbl
                })
                .inner;
            let boost_resp = ui
                .add(
                    Slider::new(&mut self.decisions.max_boost_db, 0.0..=12.0)
                        .step_by(0.5)
                        .show_value(false),
                )
                .labelled_by(boost_lbl.id);
            changed |= boost_resp.changed();
            dragging |= boost_resp.dragged();
            ui.label(
                RichText::new("Limits how hard quiet frequencies are pushed.")
                    .text_style(TextStyle::Small)
                    .color(tokens.text_muted),
            );

            ui.add_space(SPACE_SM);

            // 4. Correct up to (Hz)
            let up_lbl = ui
                .horizontal(|ui| {
                    let lbl = ui.label(RichText::new("Correct up to").color(tokens.text));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{:.0} Hz", self.decisions.correct_up_to_hz))
                                .monospace()
                                .color(tokens.text),
                        );
                    });
                    lbl
                })
                .inner;
            let up_resp = ui
                .add(
                    Slider::new(&mut self.decisions.correct_up_to_hz, 500.0..=20_000.0)
                        .logarithmic(true)
                        .step_by(100.0)
                        .show_value(false),
                )
                .labelled_by(up_lbl.id);
            changed |= up_resp.changed();
            dragging |= up_resp.dragged();
            ui.label(
                RichText::new("Nothing above this is corrected.")
                    .text_style(TextStyle::Small)
                    .color(tokens.text_muted),
            );

            ui.add_space(SPACE_MD);

            // Latency fact (fixed at "No added delay" for now, shown as a fact, not a knob).
            Frame::new()
                .fill(tokens.surface_input)
                .stroke(Stroke::new(1.0, tokens.border))
                .corner_radius(CornerRadius::same(RADIUS_CHIP))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Latency")
                                .text_style(TextStyle::Small)
                                .color(tokens.text_muted),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new("No added delay")
                                    .text_style(TextStyle::Small)
                                    .color(tokens.text),
                            );
                        });
                    });
                });

            if changed {
                if dragging {
                    self.debounce_until =
                        Some(Instant::now() + Duration::from_millis(self.debounce_ms));
                } else {
                    self.debounce_until = None;
                }
                ctx.request_repaint();
            } else if !dragging && self.debounce_until.is_some() {
                // Drag just released: settle immediately so tests and users don't wait extra.
                self.debounce_until = None;
                ctx.request_repaint();
            }
        });
    }

    fn draw_advanced_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        tokens: &Tokens,
        pad: i8,
    ) {
        // The landed solve is only shown as current when it matches the
        // chosen mode: right after a mode change, showing the other mode's
        // per-channel values reads as broken (owner report 2026-12-02).
        let list_current = self
            .solved
            .as_ref()
            .is_some_and(|s| s.decisions.channel_mode == self.decisions.channel_mode);

        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Correction details")
                    .text_style(heading_style())
                    .color(tokens.text),
            );
            ui.add_space(SPACE_SM);

            ui.label(
                RichText::new("How should the correction be shared between your speakers?")
                    .color(tokens.text),
            );
            ui.add_space(SPACE_SM);
            for mode in ChannelModeChoice::ALL {
                let selected = self.decisions.channel_mode == mode;
                if ui.selectable_label(selected, mode.label()).clicked()
                    && self.decisions.channel_mode != mode
                {
                    self.decisions.channel_mode = mode;
                    self.debounce_until = None;
                    ctx.request_repaint();
                }
                ui.label(
                    RichText::new(mode.explanation())
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                );
                ui.add_space(SPACE_XS);
            }

            ui.add_space(SPACE_XS);
            if !list_current {
                ui.label(
                    RichText::new("Working out the correction for this choice…")
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                );
                return;
            }
            let Some(solved) = &self.solved else {
                return;
            };
            let corr = &solved.primary.correction;
            ui.label(
                RichText::new(format!("Preamp: {:+.1} dB", corr.preamp_db))
                    .monospace()
                    .color(tokens.text_muted),
            );
            ui.add_space(SPACE_XS);

            ui.columns(corr.channels.len().max(1), |cols| {
                for (ci, ch) in corr.channels.iter().enumerate() {
                    let col = &mut cols[ci];
                    col.label(
                        RichText::new(format!(
                            "{} speaker ({} filters, trim {:+.1} dB)",
                            ch.name,
                            corr.filters_for(ci).len(),
                            ch.gain_db
                        ))
                        .strong()
                        .color(tokens.text),
                    );
                    col.add_space(4.0);
                    for (fi, spec) in corr.filters_for(ci).iter().enumerate() {
                        col.label(
                            RichText::new(format_filter_line(fi + 1, *spec))
                                .text_style(TextStyle::Small)
                                .monospace()
                                .color(tokens.text_muted),
                        );
                    }
                }
            });
        });
    }
}

fn draw_speaker_graph_card(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    sp: &SpeakerReviewPlot,
    pad: i8,
    curve: &str,
) {
    card_frame(tokens, pad).show(ui, |ui| {
        ui.set_width(ui.available_width());
        crate::chart::speaker_card(ui, tokens, sp, curve, None);
    });
}

/// "Left speaker"; a lone speaker is just "Speaker".
#[must_use]
pub fn speaker_title(name: &str) -> String {
    if name == "Speaker" {
        "Speaker".to_string()
    } else {
        format!("{name} speaker")
    }
}

/// Review's chart for one speaker (`docs/charts.md` §12): its id is `review:<name>`.
pub(crate) fn speaker_chart<'a>(sp: &'a SpeakerReviewPlot, curve: &'a str) -> FrequencyChart<'a> {
    // Where the lines start: nothing below the measurements' sweep is drawn.
    let from = sp
        .target_curve
        .first()
        .map_or(NEARFIELD_F1_HZ, |p| 10f64.powf(p.x));
    let low = sp.lf_cutoff_hz.max(from);
    let (lo, hi) = (low.log10(), sp.upper_limit_hz.log10());
    let inside = || {
        sp.correction
            .iter()
            .filter(move |p| p.x >= lo - 1e-9 && p.x <= hi + 1e-9)
    };
    let cut = inside()
        .min_by(|a, b| a.y.total_cmp(&b.y))
        .map_or((0.0, 1_000.0), |p| (p.y, 10f64.powf(p.x)));
    let lift = inside()
        .max_by(|a, b| a.y.total_cmp(&b.y))
        .map(|p| (p.y, 10f64.powf(p.x)));
    FrequencyChart {
        id: sp.chart_id.as_str(),
        f_lo: from,
        plays: Some((low, sp.high_edge_hz)),
        proven: &sp.proven,
        // Shaded only when the person turned the range down under where it plays.
        broad_above: (sp.upper_limit_hz < sp.high_edge_hz * 0.99).then_some(sp.upper_limit_hz),
        spread: (!sp.spread_min.is_empty()).then_some((&sp.spread_min, &sp.spread_max)),
        quiet: &sp.quiet,
        lines: vec![
            (Line::Before, &sp.overall_measured),
            (Line::Target, &sp.target_curve),
            (Line::After, &sp.predicted_curve),
        ],
        correction: Some(&sp.correction),
        header: Some(Header {
            title: sp.title.as_str(),
            curve,
            before_db: sp.miss_before_db,
            after_db: sp.miss_after_db,
            range: (low, sp.upper_limit_hz),
            cut,
            lift,
            plays: (low, sp.high_edge_hz),
        }),
        ..FrequencyChart::default()
    }
}

fn format_filter_line(index: usize, spec: FilterSpec) -> String {
    let (kind, (f0, q), gain) = match spec {
        FilterSpec::Peaking { f0, q, gain_db } => ("Bell", (f0, q), gain_db),
        FilterSpec::LowShelf { f0, q, gain_db } => ("Low shelf", (f0, q), gain_db),
        FilterSpec::HighShelf { f0, q, gain_db } => ("High shelf", (f0, q), gain_db),
        other => ("Filter", other.f0_q(), other.gain_db()),
    };
    format!(
        "#{index:02}  {kind:<10} {:>6.0} Hz  {:>+5.1} dB  Q {:.2}",
        f0, gain, q
    )
}

fn spot_noun(count: usize) -> String {
    if count == 1 {
        "1 spot".to_string()
    } else {
        format!("{count} spots")
    }
}

/// Build plain `ChannelMeasurements` from the measured spots for each individual speaker
/// channel (excluding `TOGETHER_LABEL`), weighting each spot by `spot_weights` (1.0 past
/// its end). Never includes `model_adjust_db`: used for display ("before").
pub fn build_channel_measurements(
    spots: &[Option<SpotMeasurement>],
    spot_weights: &[f64],
    cal: Option<&Calibration>,
) -> Vec<ChannelMeasurements> {
    build_channels_inner(spots, spot_weights, cal, false)
}

/// As [`build_channel_measurements`], applying each spot's saved `model_adjust_db` for
/// the correction solver only so reopening a session gives the same correction while
/// Review and Measure draw the plain measurement.
pub fn build_solver_channel_measurements(
    spots: &[Option<SpotMeasurement>],
    spot_weights: &[f64],
    cal: Option<&Calibration>,
) -> Vec<ChannelMeasurements> {
    build_channels_inner(spots, spot_weights, cal, true)
}

fn build_channels_inner(
    spots: &[Option<SpotMeasurement>],
    spot_weights: &[f64],
    cal: Option<&Calibration>,
    include_model_adjust: bool,
) -> Vec<ChannelMeasurements> {
    let freqs = grid();
    let mut labels: Vec<String> = Vec::new();
    for m in spots.iter().flatten() {
        for c in &m.curves {
            if c.label != TOGETHER_LABEL && !labels.contains(&c.label) {
                labels.push(c.label.clone());
            }
        }
    }

    labels
        .into_iter()
        .filter_map(|label| {
            let mut positions = Vec::new();
            let mut weights = Vec::new();
            for (i, m) in spots
                .iter()
                .enumerate()
                .filter_map(|(i, m)| m.as_ref().map(|m| (i, m)))
            {
                if let Some(sc) = m.curves.iter().find(|c| c.label == label)
                    && sc.curve.uncalibrated_db.len() == freqs.len()
                {
                    let raw_db = if include_model_adjust {
                        sc.curve.solver_uncalibrated_db()
                    } else {
                        sc.curve.uncalibrated_db.clone()
                    };
                    // Too quiet to measure: NaN, which the solve neither aims at nor
                    // corrects (flatfield_dsp::target::prepare).
                    let calibrated: Vec<f64> = freqs
                        .iter()
                        .zip(&raw_db)
                        .enumerate()
                        .map(|(i, (&f, &raw))| match cal {
                            _ if sc.curve.is_quiet(i) => f64::NAN,
                            Some(c) => c.apply_db(f, raw),
                            None => raw,
                        })
                        .collect();
                    positions.push(calibrated);
                    weights.push(spot_weights.get(i).copied().unwrap_or(1.0));
                }
            }
            if positions.is_empty() {
                return None;
            }
            Some(ChannelMeasurements {
                name: label,
                positions,
                weights,
            })
        })
        .collect()
}

/// Build the solve fingerprint: every input [`compute_solve`] reads besides the
/// decisions — per channel, its name, which spots are present, the position
/// weights, and every grid point of every spot's curve (exact `f64` bits via
/// [`f64::to_bits`], so identical data always gives the identical key and any
/// re-measure, at any frequency, changes it) — plus every row of the
/// calibration table (frequency, dB, phase). The calibration is hashed as
/// loaded rather than sampled, so a file that differs anywhere re-solves
/// instead of trusting a fingerprint that may have missed the difference.
///
/// Cheap on purpose: `poll` rebuilds this on the UI thread. One FNV-1a word per
/// value; a two-spot stereo session is ~2k words and builds in microseconds
/// (measured in the `solve_key_cost` test).
fn make_solve_key(
    decisions: &Decisions,
    channels: &[ChannelMeasurements],
    cal: Option<&Calibration>,
) -> SolveKey {
    let spot_count = channels.first().map_or(0, |c| c.positions.len());
    let mut inputs = FNV_OFFSET_BASIS;
    mix_word(&mut inputs, channels.len() as u64);
    for ch in channels {
        mix_word(&mut inputs, ch.positions.len() as u64);
        mix_word(&mut inputs, ch.weights.len() as u64);
        for position in &ch.positions {
            mix_word(&mut inputs, position.len() as u64);
            for &db in position {
                mix_word(&mut inputs, db.to_bits());
            }
        }
        for &w in &ch.weights {
            mix_word(&mut inputs, w.to_bits());
        }
        for &b in ch.name.as_bytes() {
            mix_word(&mut inputs, b as u64);
        }
    }
    if let Some(c) = cal {
        mix_word(&mut inputs, c.points.len() as u64);
        for p in &c.points {
            mix_word(&mut inputs, p.freq_hz.to_bits());
            mix_word(&mut inputs, p.db.to_bits());
            mix_word(&mut inputs, p.phase_deg.map_or(0, f64::to_bits));
        }
    }
    SolveKey {
        decisions: decisions.clone(),
        spot_count,
        cal_present: cal.is_some(),
        inputs,
    }
}

/// FNV-1a 64-bit offset basis and prime: a cheap, exact word mix (one
/// xor-multiply per value) with good avalanche over the key's few thousand words.
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x100_0000_01b3;

/// Fold one `u64` word into the running hash.
#[inline]
fn mix_word(h: &mut u64, word: u64) {
    *h = (*h ^ word).wrapping_mul(FNV_PRIME);
}

/// Run the optimizer for `decisions` and `channels`: the ideal correction, then its
/// realization under the PipeWire profile's limits, which is what Review shows.
/// (Other apps' limits are realized on demand by [`realize_profiles`].)
#[must_use]
/// Whose filter arithmetic `profile`'s fit predicts with: EasyEffects' own for its
/// presets, the textbook sections for every other format.
fn engine_of(profile: &Profile) -> Engine {
    if profile.format == flatfield_export::FormatId::Easyeffects {
        Engine::EasyEffects
    } else {
        Engine::Textbook
    }
}

pub fn compute_solve(decisions: &Decisions, channels: &[ChannelMeasurements]) -> SolvedReview {
    compute_solve_until(decisions, channels, &never).expect("a solve that never stops ends")
}

/// [`compute_solve`] that gives up as soon as `stop` returns true (checked inside the
/// solver's iteration loops, so a solve nobody waits for ends within milliseconds);
/// `None` when it gave up.
#[must_use]
pub fn compute_solve_until(
    decisions: &Decisions,
    channels: &[ChannelMeasurements],
    stop: Stop<'_>,
) -> Option<SolvedReview> {
    compute_solve_from_until(decisions, channels, None, REPEAT_FLOOR_DB, stop)
}

/// [`compute_solve_until`] starting from `previous`, the last round's correction for
/// these speakers and this output (the Measure loop's solves): it is kept exactly
/// unless it now passes a limit or the new fit is closer to the curve by more than
/// `floor_db`, the measured repeatability ([`flatfield_dsp::repeats::floor_db`]; see
/// [`flatfield_dsp::optimize::solve_from`]). A `previous` for other speakers is
/// ignored and the solve is cold.
#[must_use]
pub fn compute_solve_from_until(
    decisions: &Decisions,
    channels: &[ChannelMeasurements],
    previous: Option<&Realized>,
    floor_db: f64,
    stop: Stop<'_>,
) -> Option<SolvedReview> {
    compute_solve_with_solver_until(decisions, channels, channels, previous, floor_db, stop)
}

/// Like [`compute_solve_from_until`], solving from `solver_channels` (which may carry
/// `model_adjust_db` from the Measure loop) while drawing the "before" plots and scores
/// from `display_channels` (the plain measurement).
#[must_use]
pub fn compute_solve_with_solver_until(
    decisions: &Decisions,
    display_channels: &[ChannelMeasurements],
    solver_channels: &[ChannelMeasurements],
    previous: Option<&Realized>,
    floor_db: f64,
    stop: Stop<'_>,
) -> Option<SolvedReview> {
    let freqs = grid();
    let target = decisions.to_target();
    let rules = decisions.rules_for(solver_channels);
    let mut regions = prepare(&freqs, solver_channels, &target, &rules);
    if stop() {
        return None;
    }
    let mut id = ideal_until(&freqs, &regions, stop)?;

    let mode = decisions.channel_mode.to_dsp(regions.len());
    let profiles =
        flatfield_export::list_profiles().unwrap_or_else(|_| flatfield_export::builtin_profiles());
    let primary_profile = profiles
        .iter()
        .find(|p| p.id == PRIMARY_PROFILE_ID)
        .or(profiles.first())
        .cloned()
        .unwrap_or_else(|| flatfield_export::builtin_profiles().remove(0));
    let bank = &primary_profile.constraints;
    let eff_mode = effective_mode(bank, mode);
    let balance = !decisions.pushing && eff_mode != ChannelMode::Global && regions.len() >= 2;
    let unpaired = balance.then(|| Arc::new((regions.clone(), id.clone())));
    let mut pair_note = None;
    if let Some(base) = &unpaired {
        balance_pairs_until(&freqs, &mut regions, &mut id, eff_mode, stop)?;
        // Matched to each other, a pair must still end no further from the curve than
        // with no correction, on Review's own number. If full matching would, the most
        // matching that does not is used, and Review says so; if none does, the full
        // matching stays and Review names the speaker that holds the pair back.
        let miss = |regs: &[ChannelRegion], curves: Option<&[Vec<f64>]>| {
            pair_miss_db(
                &freqs,
                display_channels,
                regs,
                curves,
                decisions.correct_up_to_hz,
            )
        };
        let before = miss(&regions, None);
        if miss(&regions, Some(&id.curves_db)) > before {
            let weakest = weakest_of_pairs(&freqs, display_channels, &regions, &base.1, decisions);
            let mut partly = None;
            for share in [0.5, 0.0] {
                let (mut r, mut i) = (base.0.clone(), base.1.clone());
                balance_pairs_partly_until(&freqs, &mut r, &mut i, eff_mode, share, stop)?;
                if miss(&r, Some(&i.curves_db)) <= before {
                    partly = Some((r, i));
                    break;
                }
            }
            pair_note = Some(if let Some((r, i)) = partly {
                (regions, id) = (r, i);
                format!(
                    "Your speakers are matched only partly: matching them fully to {weakest} \
                     would leave them further from your target than no correction."
                )
            } else {
                format!(
                    "{} holds the pair back: matched to it, your speakers end further from \
                     your target than with no correction.",
                    capitalized(&weakest)
                )
            });
        }
    }
    let engine = engine_of(&primary_profile);
    let primary = match previous {
        Some(p)
            if p.channels.len() == regions.len()
                && p.correction.channels.len() == regions.len()
                && p.correction.mode == eff_mode =>
        {
            solve_from(
                p, floor_db, &freqs, &regions, &id, bank, eff_mode, engine, stop,
            )?
        }
        _ => realize_for(&freqs, &regions, &id, bank, eff_mode, engine, stop)?,
    };

    let fs = bank.sample_rate;

    let zero_corr = vec![0.0; freqs.len()];
    let mut speaker_plots = Vec::with_capacity(regions.len());
    let mut before_sq_sum = 0.0;
    let mut after_sq_sum = 0.0;

    for (ci, reg) in regions.iter().enumerate() {
        if stop() {
            return None;
        }
        let err_before = reg.rms_error_db(&zero_corr);
        let err_after = primary
            .channels
            .get(ci)
            .map_or(err_before, |r| r.error_vs_target_db);
        before_sq_sum += err_before * err_before;
        after_sq_sum += err_after * err_after;

        let sp = build_speaker_plot(
            &freqs,
            &display_channels[ci],
            reg,
            &primary.correction,
            ci,
            fs,
            decisions.correct_up_to_hz,
            err_before,
            err_after,
        );
        let sp = with_loudness_and_proven(
            sp,
            reg,
            &decisions.limits_for(&display_channels[ci].name),
            primary.correction.preamp_db,
        );
        speaker_plots.push(sp);
    }

    let nch = regions.len().max(1) as f64;
    let before_error_db = (before_sq_sum / nch).sqrt();
    let after_error_db = (after_sq_sum / nch).sqrt();
    let spot_count = display_channels.first().map_or(0, |c| c.positions.len());

    let (miss_before, miss_after) = session_miss(&speaker_plots);
    let mut summary_sentence = format!(
        "Across your {}: {}.",
        spot_noun(spot_count),
        crate::chart::miss_words(miss_before, miss_after)
    );
    if let Some(note) = pair_note {
        summary_sentence = format!("{summary_sentence} {note}");
    }

    Some(SolvedReview {
        decisions: decisions.clone(),
        spot_count,
        freqs,
        regions,
        ideal: id,
        unpaired,
        mode,
        generation: 0,
        primary_profile_id: primary_profile.id.clone(),
        primary,
        speaker_plots,
        before_error_db,
        after_error_db,
        summary_sentence,
        curves: Arc::default(),
    })
}

/// Review's session number ([`session_miss`]) for `regions` with each speaker corrected
/// by `curves` (dB, preamp and trims left out; `None`: uncorrected), dB.
fn pair_miss_db(
    freqs: &[f64],
    channels: &[ChannelMeasurements],
    regions: &[ChannelRegion],
    curves: Option<&[Vec<f64>]>,
    upper_limit_hz: f64,
) -> f64 {
    let sq: f64 = regions
        .iter()
        .zip(channels)
        .enumerate()
        .map(|(ci, (reg, ch))| {
            let mut curve = seat_curve_db(freqs, ch, reg);
            if let Some(c) = curves {
                for (x, d) in curve.iter_mut().zip(&c[ci]) {
                    *x += d;
                }
            }
            miss_db(freqs, ch, reg, &curve, upper_limit_hz).powi(2)
        })
        .sum();
    (sq / regions.len().max(1) as f64).sqrt()
}

/// The speaker of each matched pair that would end further from the curve on its own
/// (`alone`: the unmatched ideal), as "the right speaker" (several joined by "and").
fn weakest_of_pairs(
    freqs: &[f64],
    channels: &[ChannelMeasurements],
    regions: &[ChannelRegion],
    alone: &Ideal,
    decisions: &Decisions,
) -> String {
    let names: Vec<&str> = regions.iter().map(|r| r.name.as_str()).collect();
    let alone_miss = |k: usize| {
        let (ch, reg) = (&channels[k], &regions[k]);
        let mut curve = seat_curve_db(freqs, ch, reg);
        for (x, d) in curve.iter_mut().zip(&alone.curves_db[k]) {
            *x += d;
        }
        miss_db(freqs, ch, reg, &curve, decisions.correct_up_to_hz)
    };
    flatfield_dsp::target::symmetric_pairs(&names)
        .into_iter()
        .map(|(a, b)| {
            let k = if alone_miss(a) >= alone_miss(b) { a } else { b };
            format!("the {} speaker", names[k].to_lowercase())
        })
        .collect::<Vec<_>>()
        .join(" and ")
}

fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// Make the calling thread (and the threads it spawns) yield to the UI thread: the
/// optimizer uses every core for seconds, and the window must stay smooth meanwhile.
pub fn lower_thread_priority() {
    #[cfg(target_os = "linux")]
    // SAFETY: `setpriority` only changes the scheduling niceness of the calling
    // thread (who = 0 with PRIO_PROCESS is the calling thread on Linux); it touches
    // no memory. A failure just leaves the priority unchanged.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
    }
}

/// Id of the export profile Review shows (built into Linux, works with every app).
pub const PRIMARY_PROFILE_ID: &str = "pipewire";

/// The mode an output can actually do: a single shared EQ when it has no per-channel filters.
fn effective_mode(c: &Constraints, mode: ChannelMode) -> ChannelMode {
    if c.per_channel {
        mode
    } else {
        ChannelMode::Global
    }
}

/// Realize the solved ideal under each profile's own limits (SPEC §7.5 steps 2–4). Profiles
/// with identical limits share one realization, and the profile Review already shows
/// reuses it — and so does every profile with its limits, so a fine-tuned (Refine)
/// correction goes into all of them, never a fresh one beside it. Heavy (seconds): run it
/// off the UI thread.
#[must_use]
pub fn realize_profiles(solved: &SolvedReview, profiles: &[Profile]) -> BTreeMap<String, Realized> {
    realize_profiles_until(solved, profiles, &never).expect("a fit that never stops ends")
}

/// [`realize_profiles`] that gives up as soon as `stop` returns true (checked before each
/// profile and inside the solver's iteration loops); `None` when it gave up.
#[must_use]
pub fn realize_profiles_until(
    solved: &SolvedReview,
    profiles: &[Profile],
    stop: Stop<'_>,
) -> Option<BTreeMap<String, Realized>> {
    let mut cache: Vec<(Constraints, ChannelMode, Engine, Realized)> = profiles
        .iter()
        .filter(|p| p.id == solved.primary_profile_id)
        .map(|p| {
            (
                p.constraints.clone(),
                effective_mode(&p.constraints, solved.mode),
                engine_of(p),
                solved.primary.clone(),
            )
        })
        .collect();
    let mut out = BTreeMap::new();
    for prof in profiles {
        if stop() {
            return None;
        }
        let mode = effective_mode(&prof.constraints, solved.mode);
        let engine = engine_of(prof);
        let found = if prof.id == solved.primary_profile_id {
            Some(solved.primary.clone())
        } else {
            cache
                .iter()
                .find(|(c, m, e, _)| c == &prof.constraints && *m == mode && *e == engine)
                .map(|(_, _, _, r)| r.clone())
        };
        let realized = match found {
            Some(r) => r,
            None => {
                let (regs, ideal) = if mode == ChannelMode::Global
                    && let Some(u) = &solved.unpaired
                {
                    (&u.0[..], &u.1)
                } else {
                    (&solved.regions[..], &solved.ideal)
                };
                let r = realize_for(
                    &solved.freqs,
                    regs,
                    ideal,
                    &prof.constraints,
                    mode,
                    engine,
                    stop,
                )?;
                cache.push((prof.constraints.clone(), mode, engine, r.clone()));
                r
            }
        };
        out.insert(prof.id.clone(), realized);
    }
    Some(out)
}

/// One EQ for every speaker, under each profile's own limits (keyed by profile id), for
/// players and apps that have a single EQ for everything: the correction Review shows for
/// "One correction for both speakers" (one filter set fitted jointly to every speaker's
/// measurements, from the same ideal; when `solved` already is that mode, its own possibly
/// fine-tuned correction), made into a single EQ by [`one_eq`]. `None` for one speaker.
/// Heavy (one realization per distinct set of limits): run it off the UI thread.
#[must_use]
pub fn realize_one_eq(
    solved: &SolvedReview,
    profiles: &[Profile],
) -> Option<BTreeMap<String, Correction>> {
    realize_one_eq_until(solved, profiles, &never).expect("a fit that never stops ends")
}

/// [`realize_one_eq`] that gives up as soon as `stop` returns true; the outer `None` when
/// it gave up.
#[must_use]
pub fn realize_one_eq_until(
    solved: &SolvedReview,
    profiles: &[Profile],
    stop: Stop<'_>,
) -> Option<Option<BTreeMap<String, Correction>>> {
    if stop() {
        return None;
    }
    if solved.regions.len() < 2 {
        return Some(None);
    }
    let joint = if solved.mode == ChannelMode::Global {
        solved.clone()
    } else {
        let bank = profiles
            .iter()
            .find(|p| p.id == solved.primary_profile_id)
            .map(|p| p.constraints.clone())
            .or_else(|| {
                flatfield_export::builtin_profiles()
                    .into_iter()
                    .find(|p| p.id == solved.primary_profile_id)
                    .map(|p| p.constraints)
            });
        let Some(bank) = bank else {
            return Some(None);
        };
        let (u_regs, u_ideal) = match &solved.unpaired {
            Some(u) => (u.0.clone(), u.1.clone()),
            None => (solved.regions.clone(), solved.ideal.clone()),
        };
        SolvedReview {
            mode: ChannelMode::Global,
            primary: realize_until(
                &solved.freqs,
                &u_regs,
                &u_ideal,
                &bank,
                ChannelMode::Global,
                stop,
            )?,
            regions: u_regs,
            ideal: u_ideal,
            ..solved.clone()
        }
    };
    Some(Some(
        realize_profiles_until(&joint, profiles, stop)?
            .into_iter()
            .map(|(id, r)| (id, one_eq(&r.correction)))
            .collect(),
    ))
}

/// `correction`'s shared EQ alone, the same on every channel: no per-channel level or
/// delay (a single EQ cannot carry them), and the preamp lowered by the largest level trim
/// it drops (trims are at most 0 dB), so it never rises above what the loudest-trimmed
/// channel played: never above 0 dB. Per-channel filters (none in a one-EQ solve) are
/// dropped.
#[must_use]
pub fn one_eq(correction: &Correction) -> Correction {
    let top = correction
        .channels
        .iter()
        .map(|c| c.gain_db)
        .fold(f64::NEG_INFINITY, f64::max);
    let mut c = correction.clone();
    c.mode = ChannelMode::Global;
    if top.is_finite() {
        c.preamp_db += top;
    }
    for ch in &mut c.channels {
        ch.gain_db = 0.0;
        ch.delay_ms = 0.0;
        ch.filters.clear();
    }
    c
}

/// The seat average Review draws ([`flatfield_dsp::target::seat_average`]), in the
/// frame of `reg.target_db`; NaN where any spot was too quiet.
fn seat_curve_db(freqs: &[f64], ch: &ChannelMeasurements, reg: &ChannelRegion) -> Vec<f64> {
    let (plain_anchor, _, avg) =
        flatfield_dsp::target::seat_average(freqs, &ch.positions, &reg.position_weights);
    let shift = plain_anchor - reg.anchor_db;
    avg.iter().map(|v| v - shift).collect()
}

/// Where Review starts drawing, Hz: nothing below the measurements' sweep was measured;
/// a point too quiet at any spot is drawn as such (hatched, no line). (`held`, not
/// `in_range`: what is under the playable low edge was measured and is drawn, shaded as
/// what the speaker cannot play.)
fn drawn_from_hz(freqs: &[f64], ch: &ChannelMeasurements, reg: &ChannelRegion) -> f64 {
    (0..freqs.len())
        .find(|&i| reg.held[i] || ch.positions.iter().any(|p| p[i].is_nan()))
        .map_or(NEARFIELD_F1_HZ, |i| freqs[i])
}

/// Review's header number for `curve` (a spot average, plus any correction): the
/// unweighted RMS distance from the target over the corrected range (the playable low
/// edge to `upper_limit_hz`, the points measured at every spot), on the solve's grid, dB.
fn miss_db(
    freqs: &[f64],
    ch: &ChannelMeasurements,
    reg: &ChannelRegion,
    curve: &[f64],
    upper_limit_hz: f64,
) -> f64 {
    let low = reg.playable_low_hz.max(drawn_from_hz(freqs, ch, reg));
    let up = upper_limit_hz.min(reg.hf_cutoff_hz);
    let d: Vec<f64> = (0..freqs.len())
        .filter(|&i| freqs[i] >= low && freqs[i] <= up && !curve[i].is_nan())
        .map(|i| curve[i] - reg.target_db[i])
        .collect();
    (d.iter().map(|v| v * v).sum::<f64>() / d.len().max(1) as f64).sqrt()
}

/// The one EQ a program that takes one EQ for both speakers is saved with: `raw` itself
/// when it is one EQ already ("One correction for both speakers"), else the joint one-EQ
/// fit `joint` the solver made for the program ([`realize_one_eq`]), else [`one_eq`] of
/// `raw`. Never a new fit, so it always exists and Save never refuses for it.
#[must_use]
pub fn one_eq_for_save(raw: &Correction, joint: Option<&Correction>) -> Correction {
    if flatfield_export::is_one_eq(raw) {
        return raw.clone();
    }
    joint.cloned().unwrap_or_else(|| one_eq(raw))
}

#[allow(clippy::too_many_arguments)]
fn build_speaker_plot(
    freqs: &[f64],
    ch: &ChannelMeasurements,
    reg: &ChannelRegion,
    corr: &Correction,
    ci: usize,
    fs: f64,
    upper_limit_hz: f64,
    error_before_db: f64,
    error_after_db: f64,
) -> SpeakerReviewPlot {
    let n = freqs.len();
    // The numbers and the range end where the speaker stops playing.
    let upper_limit_hz = upper_limit_hz.min(reg.hf_cutoff_hz);
    // One shared seat average everywhere: mid-band normalized positions and weighted
    // power average (`flatfield_dsp::target::seat_average`).
    let (plain_anchor, norm_positions, avg_db) =
        flatfield_dsp::target::seat_average(freqs, &ch.positions, &reg.position_weights);
    let quiet_at = |i: usize| avg_db[i].is_nan();
    let target_shift = plain_anchor - reg.anchor_db;
    let display_target_db: Vec<f64> = reg.target_db.iter().map(|t| t + target_shift).collect();

    // Correction curve without preamp/trim offset so predicted aligns with target_db.
    let offset = corr.preamp_db + corr.channels[ci].gain_db;
    let corr_db: Vec<f64> = corr
        .response_db(ci, fs, freqs)
        .into_iter()
        .map(|v| v - offset)
        .collect();

    // Above upper_limit_hz, if broad_above_limit is active, the optimizer fit against
    // octave-smoothed data; for display, `avg_db + corr_db` is the true predicted
    // spatially averaged response.
    let pred_db: Vec<f64> = avg_db.iter().zip(&corr_db).map(|(m, c)| m + c).collect();

    let from = drawn_from_hz(freqs, ch, reg);
    let to_pts = |curve: &[f64]| -> Vec<PlotPoint> {
        freqs
            .iter()
            .zip(curve)
            .filter(|&(&f, _)| f >= from)
            .map(|(&f, &db)| PlotPoint::new(f.log10(), db))
            .collect()
    };
    let spot_curves: Vec<Vec<PlotPoint>> = norm_positions.iter().map(|p| to_pts(p)).collect();
    let (spread_min, spread_max) = if norm_positions.len() > 1 {
        let pick = |f: fn(f64, f64) -> f64| -> Vec<f64> {
            (0..n)
                .map(|i| {
                    if quiet_at(i) {
                        return f64::NAN;
                    }
                    norm_positions.iter().map(|p| p[i]).reduce(f).unwrap_or(0.0)
                })
                .collect()
        };
        (to_pts(&pick(f64::min)), to_pts(&pick(f64::max)))
    } else {
        (Vec::new(), Vec::new())
    };

    // The header's numbers: unweighted RMS distance from the target over the corrected
    // range, on the solve's grid.
    let low = reg.playable_low_hz.max(from);
    let rms = |curve: &[f64]| -> f64 {
        let d: Vec<f64> = (0..n)
            .filter(|&i| freqs[i] >= low && freqs[i] <= upper_limit_hz && !quiet_at(i))
            .map(|i| curve[i] - display_target_db[i])
            .collect();
        (d.iter().map(|v| v * v).sum::<f64>() / d.len().max(1) as f64).sqrt()
    };

    let overall_measured = to_pts(&avg_db);
    SpeakerReviewPlot {
        name: ch.name.clone(),
        title: speaker_title(&ch.name),
        chart_id: format!("review:{}", ch.name),
        spot_curves,
        quiet: crate::chart::quiet_ranges(&overall_measured),
        overall_measured,
        target_curve: to_pts(&display_target_db),
        predicted_curve: to_pts(&pred_db),
        spread_min,
        spread_max,
        correction: to_pts(&corr_db),
        lf_cutoff_hz: reg.playable_low_hz,
        upper_limit_hz,
        high_edge_hz: reg.hf_cutoff_hz,
        error_before_db,
        error_after_db,
        miss_before_db: rms(&avg_db),
        miss_after_db: rms(&pred_db),
        loudness: String::new(),
        proven: Vec::new(),
    }
}

/// `sp` with its loudness line and the correction strip's proven-lift line over the
/// speaker's played range. `limits` are the speaker's measured boost limits, `preamp_db`
/// the correction's preamp.
fn with_loudness_and_proven(
    mut sp: SpeakerReviewPlot,
    reg: &ChannelRegion,
    limits: &Limits,
    preamp_db: f64,
) -> SpeakerReviewPlot {
    sp.loudness = format!(
        "Closer to the curve: {:.1} → {:.1} dB · {:.1} dB quieter",
        sp.miss_before_db,
        sp.miss_after_db,
        (-preamp_db).max(0.0)
    );
    let (lo, hi) = (reg.playable_low_hz, reg.hf_cutoff_hz);
    sp.proven = limits
        .bands
        .iter()
        .filter(|b| b.hz >= lo && b.hz <= hi)
        .map(|b| PlotPoint::new(b.hz.log10(), b.clean_db.max(0.0)))
        .collect();
    if sp.proven.iter().all(|p| p.y <= 0.0) {
        sp.proven.clear();
    }
    sp
}

/// Highest positive filter response gain (excluding preamp and level trim) across all channels, dB.
#[must_use]
pub fn max_filter_boost_db(corr: &Correction, fs: f64) -> f64 {
    let freqs = grid();
    let mut peak = f64::NEG_INFINITY;
    for ch in 0..corr.channels.len() {
        let offset = corr.preamp_db + corr.channels[ch].gain_db;
        for v in corr.response_db(ch, fs, &freqs) {
            peak = peak.max(v - offset);
        }
    }
    peak
}

fn card_frame(tokens: &Tokens, pad: i8) -> Frame {
    Frame::new()
        .fill(tokens.surface_card)
        .stroke(Stroke::new(1.0, tokens.border))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin::same(pad))
}

/// A prediction of each speaker's boost limits from stored sweeps (a reopened session,
/// where no new sweep can be played): per band, the median over that speaker's sweeps
/// of [`push::predicted_clean_db`] from the distortion each measured at the boost it
/// played. A band predicted under [`push::CEILING_DB`] is marked as distorting there.
/// Not a measurement: a new Measure run proves or disproves it.
#[must_use]
pub fn predict_proven(captures: &[flatfield_session::SessionCapture]) -> Vec<ProvenSpeaker> {
    use flatfield_dsp::biquad::Cascade;
    use flatfield_dsp::timing::{self, TimingConfig};
    use flatfield_session::CaptureKind;
    let centres = push::centres();
    let ppm = crate::spots::session_drift_ppm(captures);
    let timing_cfg = TimingConfig::default();
    let mut per: BTreeMap<String, Vec<Vec<f64>>> = BTreeMap::new();
    for cap in captures {
        if cap.entry.kind != CaptureKind::ChannelSweep {
            continue;
        }
        let Some((_, sweep, reference, plan, x)) = crate::spots::capture_setup(cap) else {
            continue;
        };
        let Ok(a) = timing::analyze_with_drift(&x, &plan, &sweep, &reference, &timing_cfg, ppm)
        else {
            continue;
        };
        let thd = push::band_thd(&a.ir, &a.full, &sweep, &centres);
        let played: Vec<f64> = match &cap.entry.played_through {
            Some(p) => {
                let f: Vec<FilterSpec> = p.filters.iter().map(|&x| FilterSpec::from(x)).collect();
                let c = Cascade::from_specs(&f, sweep.params.fs);
                centres
                    .iter()
                    .map(|&hz| 20.0 * c.response(hz).norm().max(1e-12).log10() + p.gain_db)
                    .collect()
            }
            None => vec![0.0; centres.len()],
        };
        per.entry(cap.entry.target_label.clone())
            .or_default()
            .push(push::predicted_clean_db(&centres, &played, &thd));
    }
    per.into_iter()
        .map(|(label, runs)| {
            let mut l = Limits::new();
            for (b, band) in l.bands.iter_mut().enumerate() {
                let mut v: Vec<f64> = runs.iter().map(|r| r[b]).collect();
                v.sort_by(f64::total_cmp);
                let m = v[v.len() / 2];
                band.clean_db = m;
                if m < push::CEILING_DB {
                    band.bad_db = Some(m);
                    band.why = push::Why::Distorts;
                } else {
                    band.why = push::Why::Ceiling;
                }
            }
            ProvenSpeaker::from_limits(&label, &l)
        })
        .collect()
}

#[cfg(test)]
pub(crate) use tests::pool_test_read;

#[cfg(test)]
mod tests {
    //! The solve key must fingerprint everything the solve reads. A real
    //! session re-measures one spot at a time, speakers differ per spot, and a
    //! loaded mic calibration can differ from another at any frequency: each of
    //! those must trigger a new solve, while identical inputs must never
    //! re-solve (`poll` runs this check every frame).

    use super::*;
    use crate::plot::MeasuredCurve;
    use crate::spots::SpeakerCurve;
    use flatfield_cal::CalPoint;
    use std::collections::HashMap;
    use std::hint::black_box;

    /// Full-grid dB curve: flat `base_db` plus a triangular bump of `bump_db`
    /// spread over `width_oct` octaves around `bump_hz` (in log-frequency, like
    /// the calibration's interpolation). `bump_db: 0.0` is a flat curve.
    fn db_curve(base_db: f64, bump_hz: f64, width_oct: f64, bump_db: f64) -> Vec<f64> {
        grid()
            .iter()
            .map(|&f| {
                let octaves = (f / bump_hz).log2().abs();
                let t = (1.0 - octaves / width_oct).max(0.0);
                base_db + bump_db * t
            })
            .collect()
    }

    /// A measured speaker curve on the full grid (`points` is only for plotting
    /// and the solve never reads it).
    fn measured(db: Vec<f64>) -> MeasuredCurve {
        MeasuredCurve {
            freqs_hz: grid(),
            uncalibrated_db: db,
            points: Vec::new(),
            calibrated: false,
            f_lo: NEARFIELD_F1_HZ,
            quiet: Vec::new(),
            room_free_from_hz: None,
            adjust_db: Vec::new(),
        }
    }

    /// One measured spot: the Left and Right speaker curves the engine labels.
    fn stereo_spot(left: Vec<f64>, right: Vec<f64>) -> SpotMeasurement {
        SpotMeasurement {
            curves: vec![
                SpeakerCurve {
                    label: "Left".to_string(),
                    curve: measured(left),
                    ir: None,
                },
                SpeakerCurve {
                    label: "Right".to_string(),
                    curve: measured(right),
                    ir: None,
                },
            ],
            targets: Vec::new(),
        }
    }

    /// A calibration straight from (freq, dB) rows, without going through parse.
    fn cal_rows(rows: &[(f64, f64)]) -> Calibration {
        Calibration {
            sens_factor_db: None,
            again_db: None,
            serial: None,
            points: rows.iter().map(|&(f, db)| CalPoint::new(f, db)).collect(),
            raw_text: String::new(),
        }
    }

    /// A flat calibration (identity), as a loaded mic file would look.
    fn flat_cal() -> Calibration {
        cal_rows(&[(20.0, 0.0), (20_000.0, 0.0)])
    }

    /// Two-spot stereo session: spot 1 is always flat, spot 2 takes these curves.
    fn two_spots(spot2_left: Vec<f64>, spot2_right: Vec<f64>) -> Vec<Option<SpotMeasurement>> {
        let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
        vec![
            Some(stereo_spot(flat(), flat())),
            Some(stereo_spot(spot2_left, spot2_right)),
        ]
    }

    /// The key for one session state.
    fn key_for(spots: &[Option<SpotMeasurement>], cal: Option<&Calibration>) -> SolveKey {
        let channels = build_channel_measurements(spots, &[], cal);
        make_solve_key(&Decisions::default(), &channels, cal)
    }

    /// (a) Re-measuring spot 2 with different data must change the key.
    #[test]
    fn remeasuring_spot_2_changes_the_key() {
        let cal = Some(flat_cal());
        let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
        let remeasured = || db_curve(80.0, 200.0, 0.5, 4.0);
        let before = two_spots(flat(), flat());
        let after = two_spots(remeasured(), remeasured());
        assert_ne!(
            key_for(&before, cal.as_ref()),
            key_for(&after, cal.as_ref()),
            "re-measuring spot 2 must trigger a new solve"
        );
    }

    /// (b) Changing only the second speaker must change the key.
    #[test]
    fn changing_only_the_second_speaker_changes_the_key() {
        let cal = Some(flat_cal());
        let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
        let bumped = || db_curve(80.0, 2_000.0, 0.5, -3.0);
        let before = vec![
            Some(stereo_spot(flat(), flat())),
            Some(stereo_spot(flat(), flat())),
        ];
        let after = vec![
            Some(stereo_spot(flat(), bumped())),
            Some(stereo_spot(flat(), bumped())),
        ];
        assert_ne!(
            key_for(&before, cal.as_ref()),
            key_for(&after, cal.as_ref()),
            "changing only the Right speaker must trigger a new solve"
        );
    }

    /// (c) A calibration differing only at its 100 Hz row must change the key.
    ///
    /// The bracketing rows at 99.3/100.4 Hz keep the difference inside
    /// (99.3, 100.4) Hz, where the analysis grid has no point (the nearest are
    /// 99.19 and 100.52 Hz), so even the calibrated curves coincide — this is
    /// the conservative whole-table rule: a loaded file that differs anywhere
    /// re-solves instead of trusting a sampled fingerprint.
    #[test]
    fn calibration_differing_only_at_100_hz_changes_the_key() {
        let cal_a = Some(cal_rows(&[
            (20.0, 0.0),
            (99.3, 0.0),
            (100.0, 0.0),
            (100.4, 0.0),
            (20_000.0, 0.0),
        ]));
        let cal_b = Some(cal_rows(&[
            (20.0, 0.0),
            (99.3, 0.0),
            (100.0, 3.0),
            (100.4, 0.0),
            (20_000.0, 0.0),
        ]));
        let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
        let spots = two_spots(flat(), flat());
        assert_ne!(
            key_for(&spots, cal_a.as_ref()),
            key_for(&spots, cal_b.as_ref()),
            "a calibration differing only at 100 Hz must trigger a new solve"
        );
    }

    /// The stale-correction case: a calibration whose difference lands strictly
    /// between the old key's sampled grid points (every 16th of 480; the band
    /// (103, 125) Hz contains grid points 114..=127 and no multiple of 16)
    /// changes the curves the solve reads, so it must change the key too.
    #[test]
    fn calibration_change_between_sampled_points_changes_key_and_solve_inputs() {
        let cal_a = Some(cal_rows(&[
            (20.0, 0.0),
            (103.0, 0.0),
            (110.0, 0.0),
            (125.0, 0.0),
            (20_000.0, 0.0),
        ]));
        let cal_b = Some(cal_rows(&[
            (20.0, 0.0),
            (103.0, 0.0),
            (110.0, 3.0),
            (125.0, 0.0),
            (20_000.0, 0.0),
        ]));
        let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
        let spots = two_spots(flat(), flat());

        // The calibrated curves the solve reads really do differ.
        let ch_a = build_channel_measurements(&spots, &[], cal_a.as_ref());
        let ch_b = build_channel_measurements(&spots, &[], cal_b.as_ref());
        assert_ne!(
            ch_a, ch_b,
            "the calibration difference must reach the solve inputs"
        );

        // … and the key must say so.
        assert_ne!(
            make_solve_key(&Decisions::default(), &ch_a, cal_a.as_ref()),
            make_solve_key(&Decisions::default(), &ch_b, cal_b.as_ref()),
            "a calibration change the old key sampled past must trigger a new solve"
        );
    }

    /// Re-measuring spot 1 must also change the key (the old key covered it;
    /// full coverage must keep covering it).
    #[test]
    fn remeasuring_spot_1_changes_the_key() {
        let cal = Some(flat_cal());
        let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
        let remeasured = || db_curve(80.0, 200.0, 0.5, 4.0);
        let before = two_spots(flat(), flat());
        let mut after = before.clone();
        after[0] = Some(stereo_spot(remeasured(), remeasured()));
        assert_ne!(
            key_for(&before, cal.as_ref()),
            key_for(&after, cal.as_ref()),
            "re-measuring spot 1 must trigger a new solve"
        );
    }

    /// Removing a spot must change the key: which spots are present is an input.
    #[test]
    fn removing_a_spot_changes_the_key() {
        let cal = Some(flat_cal());
        let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
        let two = two_spots(flat(), flat());
        let one = vec![two[0].clone(), None];
        assert_ne!(
            key_for(&two, cal.as_ref()),
            key_for(&one, cal.as_ref()),
            "removing a measured spot must trigger a new solve"
        );
    }

    /// (d) Identical inputs must give the identical key: no needless re-solves.
    #[test]
    fn identical_inputs_give_the_identical_key() {
        let cal = Some(flat_cal());
        let build = || {
            let bumpy = || db_curve(80.0, 300.0, 0.75, 2.5);
            (two_spots(bumpy(), bumpy()), cal.clone())
        };
        let (spots_a, cal_a) = build();
        let (spots_b, cal_b) = build();
        assert_eq!(
            key_for(&spots_a, cal_a.as_ref()),
            key_for(&spots_b, cal_b.as_ref()),
            "identical inputs must not re-solve"
        );
        // The common case: poll() rebuilds the key every frame on unchanged data.
        assert_eq!(
            key_for(&spots_a, cal_a.as_ref()),
            key_for(&spots_a.clone(), cal_a.as_ref()),
            "unchanged data must keep the identical key"
        );
    }

    /// End to end: after a solve lands, re-measuring spot 2 must start a new
    /// background solve and land it, while unchanged inputs must not.
    #[test]
    fn remeasured_spot_2_triggers_a_new_background_solve() {
        let _pool_guard = pool_test_read();
        let ctx = egui::Context::default();
        let cal = Some(flat_cal());
        let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
        let remeasured = || db_curve(80.0, 200.0, 0.5, 4.0);
        let spots_a = two_spots(flat(), flat());
        let spots_b = two_spots(remeasured(), remeasured());
        let mut rs = ReviewState::new();

        rs.poll(&ctx, &spots_a, &[], cal.as_ref());
        assert_eq!(rs.solves_started(), 1, "the first poll must start a solve");
        assert!(rs.is_solving(), "the solve just started is in flight");
        wait_until_solved(&mut rs, &ctx, &spots_a, cal.as_ref());
        assert_eq!(rs.solved().map(|s| s.generation), Some(1));

        // Unchanged inputs: no new solve.
        rs.poll(&ctx, &spots_a, &[], cal.as_ref());
        assert_eq!(rs.solves_started(), 1, "identical inputs must not re-solve");

        // Re-measured spot 2: a new solve must start and land.
        rs.poll(&ctx, &spots_b, &[], cal.as_ref());
        assert_eq!(
            rs.solves_started(),
            2,
            "re-measuring spot 2 must trigger a new solve"
        );
        assert!(rs.is_solving(), "the new solve is in flight");
        wait_until_solved(&mut rs, &ctx, &spots_b, cal.as_ref());
        assert_eq!(rs.solved().map(|s| s.generation), Some(2));
        let deadline = Instant::now() + Duration::from_secs(60);
        while !rs.all_curves_ready() {
            assert!(Instant::now() < deadline, "curves did not finish");
            rs.poll(&ctx, &spots_b, &[], cal.as_ref());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// CPU time of the calling thread, ms (0 where it cannot be read). Unlike the clock
    /// on the wall, a thread that gets no processor on a loaded machine does not age.
    fn thread_cpu_ms() -> f64 {
        #[cfg(target_os = "linux")]
        {
            let mut t = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: `clock_gettime` writes one `timespec` into `t`, which lives here.
            unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut t) };
            t.tv_sec as f64 * 1e3 + t.tv_nsec as f64 / 1e6
        }
        #[cfg(not(target_os = "linux"))]
        0.0
    }

    /// Most stop checks that may follow the one that first says "stop": one per other
    /// solver thread, and the checks on the way out.
    const MAX_CHECKS_AFTER_STOP: usize = 8;
    /// Most CPU time any solver thread may work between two of its stop checks, ms: what
    /// bounds the work left after a stop. Generous for a slow, busy processor.
    const MAX_CPU_BETWEEN_CHECKS_MS: f64 = 300.0;
    /// Only a guard against a hang: wall-clock time depends on what else is running.
    const HANG_GUARD: Duration = Duration::from_secs(5);

    /// Exclusive lock for tests that time `fit::pool()` worker CPU (`assert_stops_at_once`),
    /// so concurrent unit tests on the shared pool cannot inflate another thread's CPU gap.
    static POOL_TEST_GUARD: std::sync::RwLock<()> = std::sync::RwLock::new(());

    pub(crate) fn pool_test_read() -> std::sync::RwLockReadGuard<'static, ()> {
        POOL_TEST_GUARD.read().unwrap_or_else(|e| e.into_inner())
    }

    /// `run` stops where it is told to: counted in its own stop checks (the same every
    /// run), so the machine's load cannot change the verdict. First a full run counts the
    /// checks and the most CPU time between two; then the stop flag is set at chosen
    /// checks, early to last, and the run must give up with only a few checks after.
    fn assert_stops_at_once(what: &str, run: &(dyn Fn(Stop<'_>) -> bool + Sync)) {
        use std::sync::atomic::AtomicUsize;
        let _pool_guard = POOL_TEST_GUARD.write().unwrap_or_else(|e| e.into_inner());
        let last: Mutex<HashMap<std::thread::ThreadId, f64>> = Mutex::new(HashMap::new());
        let checks = AtomicUsize::new(0);
        let widest = Mutex::new(0.0f64);
        let caller = std::thread::current().id();
        last.lock().unwrap().insert(caller, thread_cpu_ms());
        assert!(
            run(&|| {
                checks.fetch_add(1, Ordering::SeqCst);
                let now = thread_cpu_ms();
                // Pooled worker threads carry CPU time from earlier tests, so measure
                // inter-check gaps from each thread's first check in this run (`caller`
                // is seeded above).
                if let Some(prev) = last
                    .lock()
                    .unwrap()
                    .insert(std::thread::current().id(), now)
                {
                    let mut w = widest.lock().unwrap();
                    *w = w.max(now - prev);
                }
                false
            }),
            "{what}: a run that is never stopped gives a result"
        );
        let tail = thread_cpu_ms() - last.lock().unwrap()[&caller];
        let total = checks.load(Ordering::SeqCst);
        let widest = widest.into_inner().unwrap().max(tail);
        println!(
            "{what}: {total} stop checks, at most {widest:.1} ms of CPU between two ({tail:.1} ms after the last)"
        );
        assert!(total >= 20, "{what}: only {total} stop checks");
        assert!(
            widest <= MAX_CPU_BETWEEN_CHECKS_MS,
            "{what}: {widest:.0} ms of CPU without looking at the stop flag"
        );
        for share in [0.05, 0.3, 0.6, 0.9, 1.0] {
            let at = ((total as f64 * share).round() as usize).clamp(1, total);
            let checks = AtomicUsize::new(0);
            let told = Mutex::new(None);
            let finished = run(&|| {
                let n = checks.fetch_add(1, Ordering::SeqCst) + 1;
                if n == at {
                    *told.lock().unwrap() = Some(Instant::now());
                }
                n >= at
            });
            let late = told.into_inner().unwrap().expect("stopped").elapsed();
            let after = checks.load(Ordering::SeqCst) - at;
            println!(
                "{what}: stopped at check {at} of {total}: {after} more checks, {:.1} ms",
                late.as_secs_f64() * 1e3
            );
            assert!(
                !finished,
                "{what}: stopped at check {at}, it still gave a result"
            );
            assert!(
                after <= MAX_CHECKS_AFTER_STOP,
                "{what}: stopped at check {at}, {after} more checks"
            );
            assert!(
                late < HANG_GUARD,
                "{what}: stopped at check {at}, took {late:?}"
            );
        }
    }

    fn stop_test_channels() -> (Decisions, Vec<ChannelMeasurements>) {
        let left = db_curve(80.0, 300.0, 1.5, 6.0);
        let right = db_curve(80.0, 3_000.0, 1.0, -5.0);
        let spots = two_spots(left, right);
        (
            Decisions::for_scenario(ScenarioKind::Laptop),
            build_channel_measurements(&spots, &[], Some(&flat_cal())),
        )
    }

    /// Stop ends a solve at its next check wherever it is (the ideal, the realization,
    /// the plots), and the stopped solve returns nothing.
    #[test]
    fn a_stopped_solve_ends_at_its_next_check() {
        let (d, channels) = stop_test_channels();
        assert_stops_at_once("solve", &|stop| {
            compute_solve_until(&d, &channels, stop).is_some()
        });
    }

    /// The Measure loop's solve: starting from the last round's correction keeps it
    /// exactly when the measurements moved by less than the repeatability floor
    /// (here a floor far over the change), even though a cold solve of the changed
    /// measurements fits something else.
    #[test]
    fn solve_from_the_last_correction_keeps_it_under_the_floor() {
        let _pool_guard = pool_test_read();
        let (d, channels) = stop_test_channels();
        let first = compute_solve(&d, &channels);
        let changed = build_channel_measurements(
            &two_spots(
                db_curve(80.0, 300.0, 1.5, 5.5),
                db_curve(80.0, 3_000.0, 1.0, -4.5),
            ),
            &[],
            Some(&flat_cal()),
        );
        let kept = compute_solve_from_until(&d, &changed, Some(&first.primary), 10.0, &never)
            .expect("solve");
        assert_eq!(
            kept.primary.correction, first.primary.correction,
            "under the floor the last correction is kept exactly"
        );
        let cold = compute_solve(&d, &changed);
        assert_ne!(
            cold.primary.correction, first.primary.correction,
            "a cold solve of the changed measurements moves"
        );
    }

    /// Export's fitting (every app's own limits, and the one EQ for both speakers) stops
    /// the same way (fault 43): before, nothing could stop it.
    #[test]
    fn a_stopped_export_fit_ends_at_its_next_check() {
        let (d, channels) = stop_test_channels();
        let solved = compute_solve(&d, &channels);
        let profiles = flatfield_export::builtin_profiles();
        assert_stops_at_once("one-EQ fit", &|stop| {
            realize_one_eq_until(&solved, &profiles, stop).is_some()
        });
        assert_stops_at_once("per-app fit", &|stop| {
            realize_profiles_until(&solved, &profiles, stop).is_some()
        });
    }

    /// Poll until the in-flight background solve has landed.
    fn wait_until_solved(
        rs: &mut ReviewState,
        ctx: &egui::Context,
        spots: &[Option<SpotMeasurement>],
        cal: Option<&Calibration>,
    ) {
        let deadline = Instant::now() + Duration::from_secs(600);
        while rs.is_solving() {
            assert!(
                Instant::now() < deadline,
                "background solve did not finish within 600 s"
            );
            rs.poll(ctx, spots, &[], cal);
            std::thread::sleep(Duration::from_millis(10));
        }
        // The finished solve is put on screen by the next poll.
        rs.poll(ctx, spots, &[], cal);
    }

    /// The key is rebuilt on the UI thread whenever `poll` runs, so its cost
    /// must stay far below a frame. Measures a two-spot stereo session
    /// (2 speakers x 2 spots x 480 grid points + a 5-row calibration).
    #[test]
    fn solve_key_cost_for_a_two_spot_stereo_session() {
        let cal = Some(flat_cal());
        let spots = two_spots(
            db_curve(80.0, 300.0, 0.75, 2.5),
            db_curve(80.0, 3_000.0, 0.75, -2.0),
        );
        let channels = build_channel_measurements(&spots, &[], cal.as_ref());
        let decisions = Decisions::default();

        let mut ns: Vec<f64> = Vec::with_capacity(1_000);
        for _ in 0..1_000 {
            let t0 = Instant::now();
            let key = make_solve_key(&decisions, &channels, cal.as_ref());
            ns.push(t0.elapsed().as_secs_f64() * 1e9);
            black_box(&key);
        }
        ns.sort_by(f64::total_cmp);
        let median = ns[ns.len() / 2];
        let p95 = ns[ns.len() * 95 / 100];
        println!(
            "SOLVE_KEY_COST two-spot stereo: median {median:.0} ns, p95 {p95:.0} ns per build"
        );
        assert!(
            median < 1_000_000.0,
            "key build costs {median:.0} ns, budget is 1 ms per frame"
        );
    }

    /// B2: When channels go empty, `landed` must be cleared so a subsequent solve
    /// never mistakes a new `CurveSet` for the old landed one.
    #[test]
    fn clearing_measurements_clears_landed_and_next_solve_lands() {
        let _pool_guard = pool_test_read();
        let ctx = egui::Context::default();
        let cal = Some(flat_cal());
        let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
        let spots = two_spots(flat(), flat());
        let mut rs = ReviewState::new();

        rs.poll(&ctx, &spots, &[], cal.as_ref());
        wait_until_solved(&mut rs, &ctx, &spots, cal.as_ref());
        assert!(rs.solved().is_some());
        assert!(rs.landed.is_some());

        // Clear all measurements (like clicking "New measurement").
        rs.poll(&ctx, &[], &[], cal.as_ref());
        assert!(rs.solved().is_none());
        assert!(rs.set.is_none());
        assert!(
            rs.landed.is_none(),
            "landed must be cleared when channels go empty"
        );

        // Start a fresh solve and verify it lands cleanly.
        rs.poll(&ctx, &spots, &[], cal.as_ref());
        assert!(rs.is_solving(), "new solve after clear must be solving");
        wait_until_solved(&mut rs, &ctx, &spots, cal.as_ref());
        assert_eq!(rs.solved().map(|s| s.generation), Some(2));
        let deadline = Instant::now() + Duration::from_secs(60);
        while !rs.all_curves_ready() {
            assert!(Instant::now() < deadline, "curves did not finish");
            rs.poll(&ctx, &spots, &[], cal.as_ref());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// B3: Selecting a curve outside the current set's `order` via `set_decisions`
    /// must start a solve and finish instead of deadlocking `is_solving() == true`.
    #[test]
    fn selecting_curve_outside_scenario_order_starts_solve_and_finishes() {
        let _pool_guard = pool_test_read();
        let ctx = egui::Context::default();
        let cal = Some(flat_cal());
        let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
        let spots = two_spots(flat(), flat());
        let mut rs = ReviewState::new();

        rs.poll(&ctx, &spots, &[], cal.as_ref());
        let deadline = Instant::now() + Duration::from_secs(60);
        while !rs.all_curves_ready() {
            assert!(Instant::now() < deadline, "initial curves did not finish");
            rs.poll(&ctx, &spots, &[], cal.as_ref());
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(rs.solves_started(), 1);

        let mut d = rs.decisions().clone();
        d.target = TargetPreset::Car;
        rs.set_decisions(d);
        rs.poll(&ctx, &spots, &[], cal.as_ref());
        assert_eq!(
            rs.solves_started(),
            2,
            "picking a curve missing from set.order must start a solve"
        );
        wait_until_solved(&mut rs, &ctx, &spots, cal.as_ref());
        assert!(!rs.is_solving());
        assert_eq!(rs.solved().map(SolvedReview::curve), Some(HouseCurve::Car));
        let deadline = Instant::now() + Duration::from_secs(60);
        while !rs.all_curves_ready() {
            assert!(Instant::now() < deadline, "curves did not finish");
            rs.poll(&ctx, &spots, &[], cal.as_ref());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// B4: Knob, channel-mode, reset, and scenario changes mid-solve must cancel the
    /// stale solve and start the new one immediately instead of waiting for curve 1.
    #[test]
    fn mid_solve_changes_cancel_stale_solve_at_once() {
        let _pool_guard = pool_test_read();
        let ctx = egui::Context::default();
        let cal = Some(flat_cal());
        let flat = || db_curve(80.0, 1_000.0, 1.0, 0.0);
        let spots = two_spots(flat(), flat());
        let mut rs = ReviewState::new();
        rs.set_solve_delay_ms(500);

        // Start solve 1 (in flight during delay).
        rs.poll(&ctx, &spots, &[], cal.as_ref());
        assert_eq!(rs.solves_started(), 1);
        assert!(rs.is_solving());
        let set1 = Arc::clone(rs.set.as_ref().expect("set 1"));

        // 1) Knob change mid-solve.
        let mut d = rs.decisions().clone();
        d.bass_db = 2.5;
        rs.set_decisions(d);
        rs.poll(&ctx, &spots, &[], cal.as_ref());
        assert!(
            set1.cancel.load(Ordering::Relaxed),
            "knob change mid-solve must cancel stale set at once"
        );
        assert_eq!(
            rs.solves_started(),
            2,
            "knob change mid-solve must start a new solve immediately"
        );
        let set2 = Arc::clone(rs.set.as_ref().expect("set 2"));

        // 2) Channel-mode change mid-solve.
        let mut d = rs.decisions().clone();
        d.channel_mode = ChannelModeChoice::PerSpeaker;
        rs.set_decisions(d);
        rs.poll(&ctx, &spots, &[], cal.as_ref());
        assert!(
            set2.cancel.load(Ordering::Relaxed),
            "channel-mode change mid-solve must cancel stale set at once"
        );
        assert_eq!(rs.solves_started(), 3);
        let set3 = Arc::clone(rs.set.as_ref().expect("set 3"));

        // 3) Reset mid-solve.
        rs.set_decisions(Decisions::for_scenario(ScenarioKind::Laptop));
        rs.poll(&ctx, &spots, &[], cal.as_ref());
        assert!(
            set3.cancel.load(Ordering::Relaxed),
            "reset mid-solve must cancel stale set at once"
        );
        assert_eq!(rs.solves_started(), 4);
        let set4 = Arc::clone(rs.set.as_ref().expect("set 4"));

        // 4) Scenario change mid-solve.
        rs.set_scenario(ScenarioKind::Car);
        rs.poll(&ctx, &spots, &[], cal.as_ref());
        assert!(
            set4.cancel.load(Ordering::Relaxed),
            "scenario change mid-solve must cancel stale set at once"
        );
        assert_eq!(rs.solves_started(), 5);
        // Cancel final delayed worker so the test finishes cleanly.
        rs.cancel_set();
    }

    /// N1: Legacy `decisions.json` with `"nearfield"` or `"room"` must reset bass and
    /// treble tilt knobs to 0 so the old tilt/bass is not double-applied on top of the
    /// house curve; current curve names keep their saved knobs.
    #[test]
    fn legacy_decisions_json_resets_moved_knobs_and_keeps_new_curves() {
        let legacy_nearfield = r#"{
            "target": "nearfield",
            "bass_db": 1.0,
            "treble_tilt_db_per_oct": -0.5,
            "max_boost_db": 4.5,
            "correct_up_to_hz": 8000.0,
            "channel_mode": "per_speaker"
        }"#;
        let d: Decisions = serde_json::from_str(legacy_nearfield).expect("parse nearfield");
        assert_eq!(d.target, TargetPreset::Laptop);
        assert_eq!(d.bass_db, 0.0, "legacy nearfield bass_db must reset to 0");
        assert_eq!(
            d.treble_tilt_db_per_oct, 0.0,
            "legacy nearfield treble_tilt must reset to 0"
        );
        assert_eq!(d.max_boost_db, 4.5);
        assert_eq!(d.correct_up_to_hz, 8000.0);
        assert_eq!(d.channel_mode, ChannelModeChoice::PerSpeaker);

        let legacy_room = r#"{
            "target": "room",
            "bass_db": 2.0,
            "treble_tilt_db_per_oct": -0.5,
            "max_boost_db": 3.0,
            "correct_up_to_hz": 10000.0,
            "channel_mode": "linked"
        }"#;
        let d: Decisions = serde_json::from_str(legacy_room).expect("parse room");
        assert_eq!(d.target, TargetPreset::HarmanRoom);
        assert_eq!(d.bass_db, 0.0, "legacy room bass_db must reset to 0");
        assert_eq!(
            d.treble_tilt_db_per_oct, 0.0,
            "legacy room treble_tilt must reset to 0"
        );

        let current_laptop = r#"{
            "target": "laptop",
            "bass_db": 2.0,
            "treble_tilt_db_per_oct": -0.5,
            "max_boost_db": 6.0,
            "correct_up_to_hz": 10000.0,
            "channel_mode": "linked"
        }"#;
        let d: Decisions = serde_json::from_str(current_laptop).expect("parse laptop");
        assert_eq!(d.target, TargetPreset::Laptop);
        assert_eq!(d.bass_db, 2.0);
        assert_eq!(d.treble_tilt_db_per_oct, -0.5);
    }

    /// B1 readiness: `set_scenario` accepts any `ScenarioKind` (preserving `StereoRoom`
    /// and `DesktopWorkstation` directly) and calling `set_scenario` before `set_decisions`
    /// keeps the loaded decisions while offering the scenario's curves.
    #[test]
    fn set_scenario_before_set_decisions_preserves_scenario_and_decisions() {
        let mut rs = ReviewState::new();
        rs.set_scenario(ScenarioKind::StereoRoom);
        assert_eq!(rs.scenario(), ScenarioKind::StereoRoom);
        assert_eq!(rs.decisions().target, TargetPreset::HarmanRoom);
        assert_eq!(rs.curves()[0], HouseCurve::HarmanRoom);

        let custom = Decisions {
            target: TargetPreset::Bk1974,
            bass_db: 1.5,
            ..Decisions::for_scenario(ScenarioKind::StereoRoom)
        };
        rs.set_decisions(custom.clone());
        assert_eq!(rs.scenario(), ScenarioKind::StereoRoom);
        assert_eq!(rs.decisions(), &custom);
    }
}
