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
    CARD_GUTTER, CARD_PADDING, MIN_HIT_TARGET, RADIUS_CHIP, SPACE_MD, SPACE_SM, SPACE_XS, Tokens,
    heading_style,
};
use crate::views::chrome::card_frame;
use crate::worker::Worker;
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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

mod page;
mod solve;
#[cfg(test)]
mod tests;

pub use page::*;
pub use solve::*;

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
pub(crate) const DEBOUNCE_MS: u64 = 120;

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
    #[serde(alias = "room", alias = "car")]
    HarmanRoom,
    Bk1974,
    GentleTilt,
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
        }
    }
}

/// The house curves offered for a scenario, its default first (SPEC §7.1).
#[must_use]
pub fn curves_for(scenario: ScenarioKind) -> Vec<HouseCurve> {
    use HouseCurve::{Bk1974, Flat, GentleTilt, HarmanRoom, Laptop};
    match scenario {
        ScenarioKind::Laptop => vec![Laptop, Flat, HarmanRoom, Bk1974, GentleTilt],
        ScenarioKind::Stereo | ScenarioKind::HomeTheater => {
            vec![HarmanRoom, Flat, Bk1974, GentleTilt, Laptop]
        }
        ScenarioKind::StereoRoom => vec![HarmanRoom, Flat, Bk1974, GentleTilt],
    }
}

/// The scenario's default curve.
#[must_use]
pub fn default_curve(scenario: ScenarioKind) -> HouseCurve {
    curves_for(scenario)[0]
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
    #[serde(skip)]
    pub has_subwoofer: bool,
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
        let correct_up_to_hz = if raw.correct_up_to_hz == 10_000.0 {
            FULL_RANGE_HZ
        } else {
            raw.correct_up_to_hz
        };
        let valid = raw.bass_db.is_finite()
            && (-24.0..=24.0).contains(&raw.bass_db)
            && raw.treble_tilt_db_per_oct.is_finite()
            && (-12.0..=12.0).contains(&raw.treble_tilt_db_per_oct)
            && raw.max_boost_db.is_finite()
            && (0.0..=30.0).contains(&raw.max_boost_db)
            && correct_up_to_hz.is_finite()
            && (100.0..=24_000.0).contains(&correct_up_to_hz)
            && raw.proven.len() <= 64
            && raw.proven.iter().all(|p| {
                p.bands.len() <= 256
                    && p.bands.iter().all(|b| {
                        b.hz.is_finite()
                            && b.hz > 0.0
                            && b.clean_db.is_finite()
                            && b.bad_db.is_none_or(f64::is_finite)
                    })
            });
        if !valid {
            return Err(serde::de::Error::custom("invalid saved settings"));
        }
        let (target, legacy) = match raw.target {
            RawTarget::Laptop => (TargetPreset::Laptop, false),
            RawTarget::Flat => (TargetPreset::Flat, false),
            RawTarget::HarmanRoom | RawTarget::Car => (TargetPreset::HarmanRoom, false),
            RawTarget::Bk1974 => (TargetPreset::Bk1974, false),
            RawTarget::GentleTilt => (TargetPreset::GentleTilt, false),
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
            correct_up_to_hz,
            channel_mode: raw.channel_mode,
            proven: raw
                .proven
                .into_iter()
                .filter(|p| p.version >= PROVEN_VERSION)
                .collect(),
            close_mic_skipped: raw.close_mic_skipped,
            has_subwoofer: false,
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
            has_subwoofer: false,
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
    /// Chart header: unweighted RMS distance from target over scored range (`NaN` if empty).
    pub miss_before_db: f64,
    pub miss_after_db: f64,
    pub scored_range: Option<(f64, f64)>,
    pub own_scored_range: Option<(f64, f64)>,
    /// Average distance from target before and after correction, and volume by format.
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
    pub(crate) primary_profile_id: String,
    /// Realized correction shown on Review (the PipeWire profile's limits).
    pub primary: Realized,
    pub(crate) easyeffects: Option<Realized>,
    pub exported_gain_db: f64,
    pub exported_gain_restored_db: f64,
    /// Plot data per speaker channel.
    pub speaker_plots: Vec<SpeakerReviewPlot>,
    /// Region-wide RMS error before correction across all channels and spots, dB.
    pub before_error_db: f64,
    /// Region-wide RMS error after correction across all channels and spots, dB.
    pub after_error_db: f64,
    /// Verdict sentence shown first at the top of Review.
    pub summary_sentence: String,
}

/// Session RMS distance from target across scored speakers (`(NaN, NaN)` if none).
#[must_use]
pub fn session_miss(plots: &[SpeakerReviewPlot]) -> (f64, f64) {
    let (mut b, mut a, mut n) = (0.0, 0.0, 0.0);
    for p in plots {
        if p.scored_range.is_some() && p.miss_before_db.is_finite() && p.miss_after_db.is_finite() {
            b += p.miss_before_db * p.miss_before_db;
            a += p.miss_after_db * p.miss_after_db;
            n += 1.0;
        }
    }
    if n == 0.0 {
        return (f64::NAN, f64::NAN);
    }
    ((b / n).sqrt(), (a / n).sqrt())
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
}

/// An in-flight solve. When its inputs change or Review is dropped, stop the worker.
struct PendingSolve {
    job: Worker<Option<SolvedReview>>,
    cancel: Arc<AtomicBool>,
}

impl Drop for PendingSolve {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// State of the Review screen.
pub struct ReviewState {
    decisions: Decisions,
    advanced_open: bool,
    solved: Option<SolvedReview>,
    pending: Option<PendingSolve>,
    /// The last solve died before it finished; Review offers Try again.
    failed: bool,
    /// Increases every time a solve lands on screen.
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
pub(crate) struct SolveKey {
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
