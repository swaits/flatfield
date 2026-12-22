//! Main Flatfield eframe application: a visible path of steps (SPEC §4).
//!
//! The steps are listed in the left rail with checkmarks; each screen has one
//! thing to do and one primary "Next: …" button in the bottom bar. Back always
//! works, finished steps can be reopened, and Stop is visible whenever sound
//! can play.

use crate::export_step::ExportState;
use crate::measure_loop::LoopView;
use crate::review::{Decisions, ReviewState, SolvedReview};
use crate::spots::{
    LAPTOP_SPOTS, SpeakerCurve, Spot, SpotMeasurement, SpotStatus, average_curve, spot_weights,
};
use crate::sub::{self, MissingSub};
use crate::theme::{
    RAIL_COLLAPSE_BREAKPOINT, RAIL_COLLAPSED_WIDTH, RAIL_WIDTH, SPACE_MD, SPACE_SM, ThemeMode,
    apply_theme, apply_theme_to_ui_scaled, draw_focused_ring, install_fonts,
};
use crate::worker::Worker;
use egui::{Frame, Key, Margin, Rect, ScrollArea, pos2};
use flatfield_audio::spot::SpotEvent;
use flatfield_audio::{
    AudioError, Backend, Capture, DeviceInfo, Exclusive, LevelOutcome, LevelUpdate, MeasureError,
    StopHandle,
};
use flatfield_cal::{CalStore, Calibration, StoredCal};
use flatfield_session::{
    AutosaveSession, ChannelLayout, LevelRecord, RecentEntry, RecentSessions, ScenarioKind,
    SessionDevices, SessionError, SessionLock, SubwooferQuestion,
};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

pub mod connected;
pub(crate) mod devices;
pub(crate) mod steps;
#[cfg(test)]
mod tests;

pub use crate::session_io::session_filename_at;
use crate::session_io::*;
use crate::views::measure::level::*;
use devices::*;

pub use connected::{
    Connected, DeviceId, MicCalibration, NotReady, ReadyForLevel, ReadyToMeasure,
    level_reading_valid,
};

pub(crate) const MIN_LEVEL_DBFS: f64 = -80.0;
/// Countdown before the first sound at each spot (SPEC §4 step 5).
pub const DEFAULT_COUNTDOWN_S: f64 = 3.0;

/// Calibration state of a session opened from disk (strictly separate from the
/// connected microphone's calibration and `CalStore`).
#[derive(Clone, Debug)]
pub(crate) enum SessionCalibration {
    Calibrated(Calibration),
    Uncalibrated,
    Damaged(String),
}

impl SessionCalibration {
    pub(crate) fn cal(&self) -> Option<&Calibration> {
        match self {
            Self::Calibrated(c) => Some(c),
            Self::Uncalibrated | Self::Damaged(_) => None,
        }
    }
}

/// One screen of the path, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Home,
    Scenario,
    Connect,
    Level,
    Measure,
    Review,
    Export,
}

impl Screen {
    pub const ALL: [Self; 7] = [
        Self::Home,
        Self::Scenario,
        Self::Connect,
        Self::Level,
        Self::Measure,
        Self::Review,
        Self::Export,
    ];

    /// Name in the left rail.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Home => "Home",
            Self::Scenario => "What you're tuning",
            Self::Connect => "Connect",
            Self::Level => "Level",
            Self::Measure => "Measure",
            Self::Review => "Review",
            Self::Export => "Export",
        }
    }

    #[must_use]
    pub fn next(self) -> Option<Self> {
        let i = Self::ALL.iter().position(|s| *s == self)?;
        Self::ALL.get(i + 1).copied()
    }

    #[must_use]
    pub fn prev(self) -> Option<Self> {
        let i = Self::ALL.iter().position(|s| *s == self)?;
        i.checked_sub(1).map(|j| Self::ALL[j])
    }
}

/// What is being tuned (SPEC §3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    Laptop,
    Stereo,
    HomeTheater,
}

impl Scenario {
    pub const ALL: [Self; 2] = [Self::Laptop, Self::Stereo];

    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Laptop => "Laptop",
            Self::Stereo => "Stereo",
            Self::HomeTheater => "Home theater",
        }
    }

    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Laptop => "The speakers built into your laptop.",
            Self::Stereo => "Two speakers on a desk or in a room.",
            Self::HomeTheater => "Separate speakers or a soundbar.",
        }
    }

    #[must_use]
    pub const fn to_session_kind(self) -> ScenarioKind {
        match self {
            Self::Laptop => ScenarioKind::Laptop,
            Self::Stereo => ScenarioKind::Stereo,
            Self::HomeTheater => ScenarioKind::HomeTheater,
        }
    }

    #[must_use]
    pub const fn from_session_kind(k: ScenarioKind) -> Self {
        match k {
            ScenarioKind::Laptop => Self::Laptop,
            ScenarioKind::Stereo | ScenarioKind::StereoRoom => Self::Stereo,
            ScenarioKind::HomeTheater => Self::HomeTheater,
        }
    }
}

pub(crate) struct ActiveLevel {
    pub(crate) stop: StopHandle,
    pub(crate) latest: Arc<Mutex<Option<LevelUpdate>>>,
    pub(crate) done: Worker<Result<LevelOutcome, AudioError>>,
    /// Stopped because the person pressed Next; Stop sound or Esc clears it, even
    /// while the sound winds down (N1).
    pub(crate) continue_after: std::cell::Cell<bool>,
}

/// A spot being measured on a worker thread.
pub(crate) struct SpotRun {
    pub(crate) spot: usize,
    /// A close-mic bass sweep of this speaker, not a spot.
    pub(crate) close: Option<String>,
    /// The calibration active when this run started.
    pub(crate) cal: Option<Calibration>,
    pub(crate) stop: StopHandle,
    pub(crate) events: Receiver<SpotEvent>,
    pub(crate) outcome: Worker<Result<SpotMeasurement, MeasureError>>,
    pub(crate) save_error: Arc<OnceLock<SessionError>>,
    /// The level now being tried, once the run was not heard and is trying louder.
    pub(crate) louder: Louder,
    /// Its speakers or microphone vanished while it ran.
    pub(crate) lost: bool,
    /// The seconds left last shown: the time never counts up.
    pub(crate) eta: Mutex<f64>,
}

/// [`SpotRun::louder`].
pub(crate) type Louder = Arc<Mutex<Option<f64>>>;

/// Top-level `eframe::App` state.
pub struct FlatfieldApp {
    pub(crate) backend: Arc<dyn Backend>,
    pub(crate) is_fake_audio: bool,
    pub(crate) theme_mode: ThemeMode,
    pub(crate) text_scale: f32,
    pub(crate) devices: Vec<DeviceInfo>,
    /// Chosen output, microphone, that microphone's calibration, and checked level.
    pub(crate) connected: Connected,
    /// Calibration belonging strictly to an opened session (never the connected mic).
    pub(crate) session_calibration: Option<SessionCalibration>,
    /// Microphone plain name recorded in an opened session's manifest.
    pub(crate) session_mic_name: Option<String>,
    /// Cached close-mic score-change note for `review.solved().generation`.
    pub(crate) close_mic_note: (u64, Option<String>),
    /// True when `error_message` is a disconnected-device banner cleared on reconnect.
    pub(crate) disconnect_error: bool,
    pub(crate) cal_store: Option<CalStore>,
    /// Stored calibrations for the connected mic model, last used first.
    pub(crate) stored_cals: Vec<StoredCal>,
    pub(crate) error_message: Option<String>,
    pub(crate) pending_file_pick: Option<FilePickFuture>,
    pub(crate) pending_support_save: Option<support::SupportSaveFuture>,
    pub(crate) state_dir: Option<PathBuf>,
    pub(crate) last_crash: Option<String>,
    pub(crate) screen: Screen,
    /// The session's setup, exactly as saved (several kinds share a picker card).
    pub(crate) kind: ScenarioKind,
    /// Number of integrated subs. Only legacy files may leave this unknown.
    pub(crate) sub_count: Option<usize>,
    pub(crate) seats: usize,
    pub(crate) target_chosen: bool,
    /// Each spot's measured low end, Hz, for the missing-subwoofer check
    /// (precomputed with `overall`).
    pub(crate) spot_low_ends: Vec<Option<f64>>,
    /// True once a session has started ("New measurement" or opening a saved session).
    pub(crate) has_active_session: bool,
    pub(crate) scenario_confirmed: bool,
    pub(crate) connect_confirmed: bool,
    pub(crate) level_confirmed: bool,
    pub(crate) export_unlocked: bool,
    pub(crate) active_level: Option<ActiveLevel>,
    pub(crate) level_view: Option<LevelUpdate>,
    pub(crate) level_output_volume: Option<flatfield_audio::SinkGain>,
    /// What the last level sound was started on: its reading counts for nothing
    /// else. `None` once that reading is thrown away.
    pub(crate) level_heard: Option<ReadyForLevel>,
    /// Each speaker's safe ceiling, probed at the first spot measured after the Level
    /// step ([`crate::safe_level`]); a new level setting probes again.
    pub(crate) safe_ceiling: Option<Vec<crate::safe_level::Ceiling>>,
    pub(crate) level_note: Option<String>,
    /// Latest room-noise silence capture from Level, written into the autosave session.
    pub(crate) noise_capture: Option<Capture>,
    /// Result slot of a device enumeration running on a background thread.
    pub(crate) pending_devices: Option<Worker<Result<Vec<DeviceInfo>, AudioError>>>,
    /// Set by the hotplug watcher (or [`Self::notify_devices_changed`]) when
    /// USB audio devices appear or go away.
    pub(crate) devices_changed: Arc<AtomicBool>,
    /// A change arrived while an enumeration was pending; run another after it.
    pub(crate) devices_refresh_again: bool,
    /// A follow-up refresh is due at this time (PipeWire nodes lag the card).
    pub(crate) devices_followup_at: Option<Instant>,
    /// "EasyEffects is on — ..." once the backend verified the bypass.
    pub(crate) effects_note: Option<String>,
    pub(crate) repaint_ctx: egui::Context,
    /// What the error banner's "Try again" button repeats.
    pub(crate) retry: Option<Retry>,
    pub(crate) countdown_s: f64,
    pub(crate) current_spot: usize,
    pub(crate) spots: Vec<Option<SpotMeasurement>>,
    /// Spot table of the active session (`&LAPTOP_SPOTS` for new sessions,
    /// `&LEGACY_LAPTOP_SPOTS` for old 8-spot sessions, `&[]` when unmatched).
    pub(crate) spot_table: &'static [Spot],
    /// Stored manifest spot labels of an opened session (used when `spot_table` is empty).
    pub(crate) spot_labels: Vec<String>,
    /// Per-spot solve weights for `spots`, derived from `spot_table`.
    pub(crate) spot_weights: Vec<f64>,
    pub(crate) spot_run: Option<SpotRun>,
    /// Each speaker's close-mic bass curve (a laptop whose bass is too quiet at the ears).
    pub(crate) close_mic: Vec<SpeakerCurve>,
    pub(crate) spot_status: Option<SpotStatus>,
    /// Glyphs of every screen are rasterized (done on the first frame).
    pub(crate) glyphs_warm: bool,
    /// Every screen has been laid out once, unseen (done on the first frame).
    pub(crate) screens_warm: bool,
    /// Each speaker's mean over the measured spots (precomputed for Review).
    pub(crate) overall: Vec<SpeakerCurve>,
    pub(crate) review: ReviewState,
    pub(crate) listen: crate::listen::ListenState,
    /// Each spot's measuring loop: charts, rounds, steadiness (SPEC §4 step 5).
    pub(crate) loop_views: Vec<Arc<Mutex<LoopView>>>,
    /// Where the Measure screen's charts were drawn last frame.
    pub(crate) charts_rect: Option<Rect>,
    /// The session-list number last written to the session ([`Self::note_error_db`]).
    pub(crate) error_db_noted: Option<f64>,
    /// What the scrolled page covered last frame, margins included.
    pub(crate) page_rect: Option<Rect>,
    /// What the bottom bar covered last frame.
    pub(crate) bottom_rect: Option<Rect>,
    pub(crate) export: ExportState,
    /// Directory where new autosaved `.flatfield` sessions are created.
    pub(crate) sessions_dir: Option<PathBuf>,
    /// Recent sessions store (`recent.json`).
    pub(crate) recent_sessions: Option<RecentSessions>,
    /// Cached recent sessions shown on Home.
    pub(crate) recent_list: Vec<RecentEntry>,
    pub(crate) removed_undo: Option<RemovedRecent>,
    pub(crate) removed_notice: Option<String>,
    /// Active incremental autosave session while measuring.
    pub(crate) autosave: Option<Arc<Mutex<AutosaveSession>>>,
    /// Advisory writer lock on an opened packed `.flatfield` file.
    pub(crate) session_lock: Option<SessionLock>,
    /// True when the active session was opened read-only (locked by another copy or non-writable).
    pub(crate) read_only_session: bool,
    /// True when the opened session came from an unpacked `.flatfield.work` folder.
    pub(crate) from_work_dir: bool,
    /// Historical level setting & history from a reopened session (context only; never authorizes sweeps).
    pub(crate) saved_level: Option<LevelRecord>,
    pub(crate) saved_level_history: Vec<LevelRecord>,
    pub(crate) saved_devices: SessionDevices,
    pub(crate) saved_channel_layout: Option<ChannelLayout>,
    /// Last `Decisions` written to disk (avoids rewriting finished zips unnecessarily).
    pub(crate) last_saved_decisions: Option<Decisions>,
    /// An autosave being zipped into its `.flatfield` file in the background.
    pub(crate) packing: Option<Packing>,
    /// A saved session being read in the background.
    pub(crate) opening: Option<Opening>,
    /// Currently open or active session file path.
    pub(crate) active_session_path: Option<PathBuf>,
    /// True when the active session was opened from disk (marks steps done).
    pub(crate) opened_from_disk: bool,
    /// Recovery notice when an unfinished session was resumed.
    pub(crate) recovery_notice: Option<String>,
}

/// The action an error banner's "Try again" button repeats.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Retry {
    Save,
    Pack(PackRequest),
    Devices,
    /// Open this saved measurement.
    Open(PathBuf),
    Level,
    Measure,
    /// The close-mic sweep that failed: the next speaker without one, never a spot.
    CloseMic,
}

impl FlatfieldApp {
    /// Construct the app with an injected audio [`Backend`] (real or fake).
    /// With real audio, calibration files are remembered in the user's data
    /// folder; with simulated audio nothing is stored unless
    /// [`Self::set_cal_store`] says where.
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        backend: Arc<dyn Backend>,
        is_fake_audio: bool,
    ) -> Self {
        install_fonts(&cc.egui_ctx);
        apply_theme(&cc.egui_ctx, ThemeMode::Auto);
        let mut app = Self {
            // One device operation at a time (see `Exclusive`): a background
            // device refresh never collides with a recording.
            backend: Arc::new(Exclusive::new(backend)),
            retry: None,
            is_fake_audio,
            theme_mode: ThemeMode::Auto,
            text_scale: 1.0,
            devices: Vec::new(),
            connected: Connected::new(),
            session_calibration: None,
            session_mic_name: None,
            close_mic_note: (0, None),
            disconnect_error: false,
            cal_store: if is_fake_audio {
                None
            } else {
                CalStore::default_location()
            },
            stored_cals: Vec::new(),
            error_message: None,
            pending_file_pick: None,
            pending_support_save: None,
            state_dir: (!is_fake_audio || std::env::var_os("XDG_STATE_HOME").is_some())
                .then(support::default_state_dir)
                .flatten(),
            last_crash: None,
            screen: Screen::Home,
            kind: ScenarioKind::Laptop,
            sub_count: Some(0),
            seats: 1,
            target_chosen: false,
            spot_low_ends: Vec::new(),
            has_active_session: false,
            scenario_confirmed: false,
            connect_confirmed: false,
            level_confirmed: false,
            export_unlocked: false,
            active_level: None,
            level_view: None,
            level_output_volume: None,
            level_heard: None,
            safe_ceiling: None,
            level_note: None,
            noise_capture: None,
            pending_devices: None,
            devices_changed: Arc::new(AtomicBool::new(false)),
            devices_refresh_again: false,
            devices_followup_at: None,
            effects_note: None,
            repaint_ctx: cc.egui_ctx.clone(),
            countdown_s: DEFAULT_COUNTDOWN_S,
            current_spot: 0,
            spots: vec![None; LAPTOP_SPOTS.len()],
            spot_table: &LAPTOP_SPOTS,
            spot_labels: Vec::new(),
            spot_weights: spot_weights(&LAPTOP_SPOTS, LAPTOP_SPOTS.len()),
            spot_run: None,
            close_mic: Vec::new(),
            spot_status: None,
            glyphs_warm: false,
            screens_warm: false,
            overall: Vec::new(),
            review: ReviewState::new(),
            listen: crate::listen::ListenState::new(),
            loop_views: Vec::new(),
            charts_rect: None,
            error_db_noted: None,
            page_rect: None,
            bottom_rect: None,
            export: ExportState::new(ScenarioKind::Laptop),
            sessions_dir: if is_fake_audio {
                None
            } else {
                default_sessions_dir()
            },
            recent_sessions: if is_fake_audio {
                None
            } else {
                RecentSessions::default_location()
            },
            recent_list: Vec::new(),
            removed_undo: None,
            removed_notice: None,
            autosave: None,
            session_lock: None,
            read_only_session: false,
            from_work_dir: false,
            saved_level: None,
            saved_level_history: Vec::new(),
            saved_devices: SessionDevices::default(),
            saved_channel_layout: None,
            last_saved_decisions: None,
            packing: None,
            opening: None,
            active_session_path: None,
            opened_from_disk: false,
            recovery_notice: None,
        };
        if is_fake_audio {
            app.export.set_open_folder_fn(|_| Ok(()));
        }
        app.refresh_recents();
        support::set_log_state_dir(app.state_dir.clone());
        app.last_crash = support::read_last_crash(app.state_dir.as_deref());
        app.refresh_devices();
        if !is_fake_audio {
            spawn_device_watcher(&app.devices_changed, cc.egui_ctx.clone());
        }
        app
    }

    /// Where calibration copies are kept (`None`: nowhere).
    pub fn set_cal_store(&mut self, store: Option<CalStore>) {
        self.cal_store = store;
        self.sync_cal_store();
    }

    /// Each speaker's spatially averaged curve shown on Review ("All spots").
    #[must_use]
    pub fn overall_curves(&self) -> &[SpeakerCurve] {
        &self.overall
    }

    /// Seconds of countdown before each spot's first sound.
    pub fn set_countdown_s(&mut self, s: f64) {
        self.countdown_s = s.max(0.0);
    }

    /// Connected devices, microphone calibration, and checked level as one value.
    #[must_use]
    pub fn connected(&self) -> &Connected {
        &self.connected
    }

    /// Plain warning on Review and README for no calibration, damaged calibration, or built-in mic.
    #[must_use]
    pub fn review_mic_note(&self) -> Option<String> {
        if self.opened_from_disk
            && let Some(SessionCalibration::Damaged(err)) = &self.session_calibration
        {
            return Some(format!(
                "This session's saved microphone calibration couldn't be read ({err}) — \
                 showing uncalibrated curves."
            ));
        }
        let name = if self.opened_from_disk {
            self.session_mic_name.clone()
        } else {
            self.connected.input_name().map(|n| self.label_of(n, true))
        };
        if name.is_some_and(|n| n.to_ascii_lowercase().contains("built-in")) {
            return Some("Measured with a built-in microphone (no microphone calibration file): its own response is baked into the correction, so bass and treble accuracy will be rough.".into());
        }
        self.active_session_calibration().is_none().then(|| {
            "Measured with no microphone calibration file: the mic's own response is not removed, so bass and treble may be off by a few dB.".into()
        })
    }

    /// Calibration used to interpret and solve the active session's curves: for an
    /// opened session strictly that session's own calibration (`None` if uncalibrated);
    /// for a live session, the connected microphone's calibration.
    pub(crate) fn active_session_calibration(&self) -> Option<&Calibration> {
        if self.opened_from_disk {
            self.session_calibration
                .as_ref()
                .and_then(SessionCalibration::cal)
        } else {
            self.connected.calibration()
        }
    }

    /// Force dark or light theme (used by tests/screenshots and manual toggle).
    pub fn set_theme_mode(&mut self, mode: ThemeMode) {
        self.theme_mode = mode;
    }

    /// Scale UI text sizes (used by tests to verify 1.5x text layout).
    pub fn set_text_scale(&mut self, scale: f32) {
        self.text_scale = scale.clamp(0.5, 3.0);
    }

    /// Whether a device enumeration is still running in the background.
    #[must_use]
    pub fn devices_loading(&self) -> bool {
        self.pending_devices.is_some()
    }

    /// Whether a spot is being measured.
    #[must_use]
    pub fn is_measuring(&self) -> bool {
        self.spot_run.is_some()
    }

    /// Whether the system being measured has a subwoofer (unanswered counts as no).
    #[must_use]
    pub fn has_subwoofer(&self) -> bool {
        self.kind.has_subwoofer(self.stored_sub_answer())
    }

    /// Whether this setup's subwoofer question is still unanswered. Nothing is
    /// measured until it is.
    #[must_use]
    pub fn needs_sub_answer(&self) -> bool {
        self.kind.subwoofer_question() == SubwooferQuestion::Ask && self.sub_count.is_none()
    }

    /// Measured spots where a declared subwoofer does not seem to have played.
    #[must_use]
    pub fn missing_sub(&self) -> Option<MissingSub> {
        self.has_subwoofer()
            .then(|| sub::missing_sub(&self.spot_low_ends))
            .flatten()
    }

    /// Each spot's measured low end, Hz (`None`: not measured).
    #[must_use]
    pub fn spot_low_ends(&self) -> &[Option<f64>] {
        &self.spot_low_ends
    }

    /// Current screen.
    #[must_use]
    pub fn screen(&self) -> Screen {
        self.screen
    }

    #[must_use]
    pub fn scenario(&self) -> Scenario {
        Scenario::from_session_kind(self.kind)
    }

    /// Whether the active session was opened read-only (another copy holds the writer lock).
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.read_only_session
    }

    /// Historical level setting from a reopened session (display context only; never authorizes sweeps).
    #[must_use]
    pub fn saved_level(&self) -> Option<&LevelRecord> {
        self.saved_level.as_ref()
    }

    /// Earlier level readings recorded in a reopened session.
    #[must_use]
    pub fn saved_level_history(&self) -> &[LevelRecord] {
        &self.saved_level_history
    }

    /// Saved audio device metadata from a reopened session.
    #[must_use]
    pub fn saved_devices(&self) -> &SessionDevices {
        &self.saved_devices
    }

    /// Saved channel layout from a reopened session.
    #[must_use]
    pub fn saved_channel_layout(&self) -> Option<&ChannelLayout> {
        self.saved_channel_layout.as_ref()
    }

    /// Whether a measurement session is active (started via "New measurement" or opened
    /// from disk). On cold Home this is `false` and all six calibration steps are locked.
    #[must_use]
    pub fn has_active_session(&self) -> bool {
        self.has_active_session
    }

    /// Establish the whole plan before Level, when no captures can be lost.
    pub(crate) fn prepare_spots(&mut self) {
        self.current_spot = 0;
        if self.kind == ScenarioKind::Stereo {
            let plan = crate::spots::stereo_plan(self.seats);
            self.spot_table = &[];
            self.spot_weights = plan.iter().map(|s| s.weight).collect();
            self.spot_labels = plan.into_iter().map(|s| s.label).collect();
        } else {
            self.spot_table = &LAPTOP_SPOTS;
            self.spot_labels.clear();
            self.spot_weights = spot_weights(&LAPTOP_SPOTS, LAPTOP_SPOTS.len());
        }
        discard(
            &self.repaint_ctx,
            std::mem::replace(&mut self.spots, vec![None; self.spot_weights.len()]),
        );
        self.close_mic.clear();
        self.close_mic_note = (0, None);
        self.spot_status = None;
        self.overall.clear();
        self.spot_low_ends.clear();
        self.loop_views.clear();
        self.safe_ceiling = None;
    }

    #[must_use]
    pub fn stereo_seats(&self) -> usize {
        self.seats
    }

    #[must_use]
    pub fn subwoofer_count(&self) -> usize {
        if self.has_subwoofer() {
            self.sub_count.unwrap_or(1)
        } else {
            0
        }
    }

    /// Start a clean new measurement session from Home.
    pub fn start_new_measurement(&mut self) {
        if self.is_measuring() || self.is_opening() {
            return;
        }
        if let Some(active) = &self.active_level {
            active.stop.stop();
        }
        self.listen.stop();
        self.start_packing();
        self.autosave = None;
        self.session_lock = None;
        self.read_only_session = false;
        self.from_work_dir = false;
        self.saved_level = None;
        self.saved_level_history.clear();
        self.saved_devices = SessionDevices::default();
        self.saved_channel_layout = None;
        self.last_saved_decisions = None;
        self.error_db_noted = None;
        self.removed_undo = None;
        self.active_session_path = None;
        self.has_active_session = true;
        self.opened_from_disk = false;
        self.recovery_notice = None;
        self.scenario_confirmed = false;
        self.connect_confirmed = false;
        self.export_unlocked = false;
        self.connected.clear_level();
        self.session_calibration = None;
        self.session_mic_name = None;
        self.close_mic_note = (0, None);
        self.clear_level_ui();
        self.level_note = None;
        self.seats = 1;
        self.sub_count = Some(0);
        self.target_chosen = false;
        self.review.notify_measurements_changed();
        self.loop_views.clear();
        // New measurements can start after opening a saved Home theater session.
        self.kind = match self.scenario() {
            Scenario::HomeTheater => ScenarioKind::Stereo,
            scenario => scenario.to_session_kind(),
        };
        self.prepare_spots();
        self.review.set_scenario(self.kind);
        self.review
            .set_decisions(Decisions::for_scenario(self.kind));
        self.export = ExportState::new(self.kind);
        if self.retry != Some(Retry::Devices) {
            self.error_message = None;
            self.retry = None;
        }
        self.screen = Screen::Scenario;
    }

    /// Return to "What you're tuning" to pick a different target curve and run a fresh
    /// measurement for it (invoked from Review's "Change target & re-measure" button).
    pub fn change_target_and_remeasure(&mut self) {
        if self.is_measuring() || self.is_opening() {
            return;
        }
        let prev_curve = self.review.decisions().target.curve();
        let setup = (self.seats, self.subwoofer_count());
        self.start_new_measurement();
        if self.kind == ScenarioKind::Stereo {
            self.seats = setup.0;
            self.sub_count = Some(setup.1);
            self.prepare_spots();
        }
        self.target_chosen = true;
        if crate::review::curves_for(self.kind).contains(&prev_curve) {
            self.review.set_target_curve(prev_curve);
        }
    }

    /// Whether any sound is playing or about to (measuring, level test, or listen).
    #[must_use]
    pub fn is_playing(&self) -> bool {
        self.is_measuring() || self.is_level_running() || self.listen.is_playing()
    }

    #[must_use]
    pub fn listen_state(&self) -> &crate::listen::ListenState {
        &self.listen
    }
    pub fn listen_state_mut(&mut self) -> &mut crate::listen::ListenState {
        &mut self.listen
    }

    /// Current plain-language error banner text, if any.
    #[must_use]
    pub fn error_message(&self) -> Option<&str> {
        self.error_message.as_deref()
    }

    /// The spot shown on the Measure screen (0-based).
    #[must_use]
    pub fn current_spot(&self) -> usize {
        self.current_spot
    }

    /// Number of spots for the scenario.
    #[must_use]
    pub fn spot_count(&self) -> usize {
        self.spots.len()
    }

    /// Solve weights of the active session's spots, in order.
    #[must_use]
    pub fn spot_weights(&self) -> &[f64] {
        &self.spot_weights
    }

    /// What was measured at spot `i`, if it was.
    #[must_use]
    pub fn spot_measurement(&self, i: usize) -> Option<&SpotMeasurement> {
        self.spots.get(i).and_then(Option::as_ref)
    }

    /// How many spots are measured.
    #[must_use]
    pub fn measured_spots(&self) -> usize {
        self.spots.iter().flatten().count()
    }

    /// Live status of the spot being (or last) measured.
    #[must_use]
    pub fn spot_status(&self) -> Option<&SpotStatus> {
        self.spot_status.as_ref()
    }

    /// Current Review decisions (target, knobs, channel mode) for session persistence.
    #[must_use]
    pub fn decisions(&self) -> &Decisions {
        self.review.decisions()
    }

    /// Restore or update Review decisions.
    pub fn set_decisions(&mut self, decisions: Decisions) {
        self.review.set_decisions(decisions);
    }

    /// Current solved correction from the Review optimizer, if ready.
    #[must_use]
    pub fn solved_review(&self) -> Option<&SolvedReview> {
        self.review.solved()
    }

    /// Whether a background correction solve is currently running or debouncing.
    #[must_use]
    pub fn is_solving(&self) -> bool {
        self.review.is_solving()
    }

    /// Access the Review screen state.
    #[must_use]
    pub fn review_state(&self) -> &ReviewState {
        &self.review
    }

    /// Mutably access the Review screen state.
    pub fn review_state_mut(&mut self) -> &mut ReviewState {
        &mut self.review
    }

    /// Access the Export screen state.
    #[must_use]
    pub fn export_state(&self) -> &ExportState {
        &self.export
    }

    /// Bottom navigation bar rectangle from the last frame.
    #[must_use]
    pub fn bottom_bar_rect(&self) -> Option<Rect> {
        self.bottom_rect
    }

    /// Mutably access the Export screen state.
    pub fn export_state_mut(&mut self) -> &mut ExportState {
        &mut self.export
    }

    /// The calibration line on the Connect screen, if a calibration is in use.
    #[must_use]
    pub fn calibration_line(&self) -> Option<String> {
        self.connected.calibration_line()
    }

    pub(crate) fn show_error(&mut self, msg: String, retry: Option<Retry>) {
        support::record_error(&msg);
        self.error_message = Some(msg);
        self.retry = retry;
        self.disconnect_error = false;
    }

    /// Repeat what failed (the error banner's "Try again").
    pub(crate) fn try_again(&mut self, ctx: &egui::Context) {
        let Some(retry) = self.retry.take() else {
            return;
        };
        self.error_message = None;
        match retry {
            Retry::Devices => self.refresh_devices(),
            Retry::Open(path) => self.begin_open_session(path),
            Retry::Pack(request) => self.pack_file(None, request),
            Retry::Save => match self.ensure_autosave() {
                Ok(()) => self.start_packing(),
                Err(e) => self.show_error(save_error(&e), Some(Retry::Save)),
            },
            Retry::Level => {
                self.screen = Screen::Level;
                self.start_level(ctx);
            }
            Retry::Measure => {
                if self.connected.ready_to_measure().is_ok() {
                    self.screen = Screen::Measure;
                }
                self.start_spot(ctx);
            }
            Retry::CloseMic => {
                if self.connected.ready_to_measure().is_ok() {
                    self.screen = Screen::Measure;
                }
                self.start_close_mic(ctx);
            }
        }
    }

    pub(crate) fn rebuild_overall(&mut self) {
        let cal = self.active_session_calibration();
        let mut labels: Vec<String> = Vec::new();
        for m in self.spots.iter().flatten() {
            for c in &m.curves {
                if !labels.contains(&c.label) {
                    labels.push(c.label.clone());
                }
            }
        }
        self.overall = labels
            .into_iter()
            .filter_map(|label| {
                let curves: Vec<_> = self
                    .spots
                    .iter()
                    .zip(&self.spot_weights)
                    .filter_map(|(m, &weight)| {
                        m.as_ref()?
                            .curves
                            .iter()
                            .find(|c| c.label == label)
                            .map(|c| (&c.curve, weight))
                    })
                    .collect();
                average_curve(&curves, cal).map(|curve| SpeakerCurve {
                    label,
                    curve,
                    ir: None,
                })
            })
            .collect();
        self.spot_low_ends = self
            .spots
            .iter()
            .map(|m| m.as_ref().and_then(sub::spot_low_end_hz))
            .collect();
        self.review.notify_measurements_changed();
    }

    pub(crate) fn trigger_stop(&self) {
        if let Some(run) = &self.spot_run {
            run.stop.stop();
        }
        if let Some(active) = &self.active_level {
            active.continue_after.set(false);
            active.stop.stop();
        }
        self.listen.stop_now();
    }

    pub(crate) fn poll_background(&mut self, ctx: &egui::Context) {
        self.poll_session_files(ctx);
        self.poll_devices_changed(ctx);
        self.poll_devices();
        self.poll_level(ctx);
        self.poll_spot(ctx);
        let cal = if self.opened_from_disk {
            self.session_calibration
                .as_ref()
                .and_then(SessionCalibration::cal)
        } else {
            self.connected.calibration()
        };
        self.review.set_has_subwoofer(self.has_subwoofer());
        self.review.poll(ctx, &self.spots, &self.spot_weights, cal);
        if let Some(s) = self.review.solved()
            && self.close_mic_note.0 != s.generation
        {
            let cm = !self.close_mic.is_empty() && self.kind == ScenarioKind::Laptop;
            let n = cm
                .then(|| {
                    crate::review::close_mic_change_note(s, &self.spots, &self.spot_weights, cal)
                })
                .flatten();
            self.close_mic_note = (s.generation, n);
        }
        self.poll_listen(ctx);
        if !self.review.is_solving() {
            self.sync_decisions_to_autosave();
        }
        self.note_error_db();
        self.export.poll_save(ctx);

        if let Some(mut fut) = self.pending_file_pick.take() {
            let waker = repaint_waker(ctx);
            let mut task_ctx = Context::from_waker(&waker);
            match fut.as_mut().poll(&mut task_ctx) {
                Poll::Ready(Some((name, bytes))) => {
                    self.load_cal_bytes(&name, &bytes);
                }
                Poll::Ready(None) => {}
                Poll::Pending => {
                    self.pending_file_pick = Some(fut);
                }
            }
        }
        if let Some(mut fut) = self.pending_support_save.take() {
            let waker = repaint_waker(ctx);
            let mut task_ctx = Context::from_waker(&waker);
            match fut.as_mut().poll(&mut task_ctx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => {
                    self.show_error(format!("Couldn’t save support file: {e}"), None)
                }
                Poll::Pending => self.pending_support_save = Some(fut),
            }
        }
    }
}

impl eframe::App for FlatfieldApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let tokens = apply_theme_to_ui_scaled(ui, self.theme_mode, self.text_scale);
        let ctx = ui.ctx().clone();
        if !self.glyphs_warm {
            // First frame: the fonts are live now.
            crate::theme::warm_glyphs(&ctx);
            self.glyphs_warm = true;
        }

        // Esc stops any playing sound immediately (SPEC §11).
        if self.is_playing() && ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.trigger_stop();
        }

        self.poll_background(&ctx);
        self.handle_dropped_files(&ctx);

        let window_size = ctx.input(|i| i.viewport_rect().size());
        let compact = window_size.y < 680.0 || window_size.x < 1040.0;
        let rail_w = if window_size.x < RAIL_COLLAPSE_BREAKPOINT {
            RAIL_COLLAPSED_WIDTH
        } else {
            RAIL_WIDTH
        };

        // Rail first, then page content, then bottom bar (reading and Tab order).
        self.draw_rail(ui, &tokens, window_size.x);
        let avail = ui.available_rect_before_wrap();
        let bar_h = self.bottom_bar_height(ui).min(avail.height());
        let top_rect = Rect::from_min_max(avail.min, pos2(avail.right(), avail.bottom() - bar_h));
        let bottom_rect = Rect::from_min_max(pos2(avail.left(), top_rect.bottom()), avail.max);
        self.bottom_rect = Some(bottom_rect);

        // Content: 24 px margins on every side. The scroll area runs to the
        // window's right and bottom edges (scrollbar at the edge) and carries
        // the right/bottom margin inside, so cards are never clipped.
        const M: i8 = 24;
        let top_pad = if compact { 16 } else { M };
        let mut scroll_clip = None;
        ui.painter().rect_filled(top_rect, 0.0, tokens.bg);
        ui.scope_builder(egui::UiBuilder::new().max_rect(top_rect), |ui| {
            ui.set_clip_rect(top_rect);
            Frame::new()
                .fill(tokens.bg)
                .inner_margin(Margin {
                    left: M,
                    right: 0,
                    top: top_pad,
                    bottom: 0,
                })
                .show(ui, |ui| {
                    ui.set_min_size(egui::vec2(
                        (top_rect.width() - M as f32).max(0.0),
                        (top_rect.height() - top_pad as f32).max(0.0),
                    ));
                    Frame::new()
                        .inner_margin(Margin {
                            right: M,
                            ..Margin::ZERO
                        })
                        .show(ui, |ui| self.draw_header(ui, &tokens, compact));
                    ui.add_space(if compact { 8.0 } else { SPACE_MD });

                    ScrollArea::vertical()
                        .max_height(ui.available_height())
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            scroll_clip = Some(ui.clip_rect());
                            let page = Frame::new()
                                .inner_margin(Margin {
                                    right: M,
                                    bottom: M,
                                    ..Margin::ZERO
                                })
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    if let Some(msg) = self.error_message.clone() {
                                        // On Level and Measure the page's instruction says
                                        // what to do; the banner keeps what happened.
                                        let msg = match self.screen {
                                            Screen::Level | Screen::Measure => {
                                                crate::views::measure::guide::split_error(&msg).0
                                            }
                                            _ => msg,
                                        };
                                        let (again, skip) =
                                            self.draw_error_banner(ui, &tokens, &msg);
                                        if again {
                                            self.try_again(&ctx);
                                        } else if skip {
                                            self.skip_close_mic();
                                        }
                                        ui.add_space(SPACE_SM);
                                    }
                                    match self.screen {
                                        Screen::Home => {
                                            self.draw_home_screen(ui, &tokens, compact);
                                        }
                                        Screen::Scenario => {
                                            self.draw_scenario_screen(ui, &tokens, compact);
                                        }
                                        Screen::Connect => {
                                            self.draw_connect_screen(ui, &ctx, &tokens, compact);
                                        }
                                        Screen::Level => {
                                            self.draw_level_screen(ui, &ctx, &tokens, compact);
                                        }
                                        Screen::Measure => {
                                            self.draw_measure_screen(ui, &tokens, compact);
                                        }
                                        Screen::Review => {
                                            self.draw_review_screen(ui, &ctx, &tokens, compact);
                                        }
                                        Screen::Export => {
                                            self.draw_export_screen(ui, &tokens, compact);
                                        }
                                    }
                                    if !self.screens_warm {
                                        self.screens_warm = true;
                                        self.warm_other_screens(ui, &ctx, &tokens, compact);
                                    }
                                });
                            self.page_rect = Some(page.response.rect);
                        });
                });
        });

        self.draw_bottom_bar(ui, &ctx, &tokens, bottom_rect);
        draw_focused_ring(&ctx, &tokens, scroll_clip, bottom_rect, rail_w);
    }

    fn on_exit(&mut self) {
        // Stop the sound and wait until it is silent, then zip the autosave
        // into its `.flatfield` file: at most a second in all, then the app
        // ends whatever happens (the unpacked autosave still resumes).
        self.trigger_stop();
        let deadline = Some(Instant::now() + Duration::from_secs(1));
        if let Some(run) = self.spot_run.take() {
            run.outcome.wait(deadline);
        }
        if let Some(level) = self.active_level.take() {
            level.done.wait(deadline);
        }
        self.listen.stop_and_wait(deadline);
        if self.wait_for_packing(deadline) {
            if self.autosave.is_some() {
                self.start_packing();
            } else {
                self.pack_changed_decisions();
            }
            self.wait_for_packing(deadline);
        }
    }
}
