//! Main Flatfield eframe application: a visible path of steps (SPEC §4).
//!
//! The steps are listed in the left rail with checkmarks; each screen has one
//! thing to do and one primary "Next: …" button in the bottom bar. Back always
//! works, finished steps can be reopened, and Stop is visible whenever sound
//! can play.

use crate::export_step::ExportState;
use crate::icons::{
    paint_brand_mark, paint_home_indicator, paint_status_dot, paint_step_indicator,
    paint_stop_glyph, paint_theme_glyph, paint_warn_glyph,
};
use crate::measure_loop::{LoopRequest, LoopView, RecordTake, RecordVerdicts, Work};
use crate::review::{Decisions, ReviewState, SolvedReview};
use crate::spot_diagram;
use crate::spots::{
    LAPTOP_SPOTS, SpeakerCurve, Spot, SpotMeasurement, SpotStatus, average_curve, spot_label,
    spot_table_for, spot_weights,
};
use crate::sub::{self, MissingSub};
use crate::theme::{
    BOTTOM_BAR_HEIGHT, CARD_GUTTER, CARD_PADDING, MIN_HIT_TARGET, PRIMARY_BTN_HEIGHT,
    PRIMARY_BTN_MIN_WIDTH, RADIUS_CARD, RADIUS_CHIP, RAIL_COLLAPSE_BREAKPOINT,
    RAIL_COLLAPSED_WIDTH, RAIL_WIDTH, SPACE_MD, SPACE_SM, SPACE_XS, ThemeMode, Tokens, apply_theme,
    apply_theme_to_ui, heading_style, install_fonts, readout_xl_style,
};
use crate::worker::Worker;
use egui::{
    Align, Color32, ComboBox, CornerRadius, Frame, Key, Layout, Margin, Rect, RichText, ScrollArea,
    Sense, Stroke, TextStyle, Vec2, pos2, vec2,
};
use flatfield_audio::level::band_centers;
use flatfield_audio::safety::DEFAULT_CEILING_DBFS;
use flatfield_audio::spot::{LevelCheck, SpotChannel, SpotEvent, TOGETHER_LABEL};
use flatfield_audio::{
    AudioError, Backend, Capture, DeviceInfo, Exclusive, Instruction, LevelOutcome, LevelRequest,
    LevelTargets, LevelUpdate, MeasureError, MeasureRequest, MeasureResult,
    NOMINAL_SENSITIVITY_DBFS, StopHandle, SweepPreset, dbfs_to_linear, run_level,
};
use flatfield_cal::{CalStore, Calibration, StoredCal};
use flatfield_dsp::repeats::{TakeReport, Verdict};
use flatfield_dsp::timing::{RefParams, TimingError};
use flatfield_session::{
    AutosaveSession, CalibrationCopy, CaptureEntry, CaptureKind, ChannelLayout, ChannelSpec,
    DeviceRecord, LevelRecord, Manifest, RecentEntry, RecentSessions, ScenarioKind, Session,
    SessionCapture, SessionDevices, SessionError, SpotSpec, StimulusParams, SubwooferQuestion,
    TimingObservation, work_dir_for,
};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use std::time::{Duration, Instant};

#[path = "connected.rs"]
pub mod connected;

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
enum SessionCalibration {
    Calibrated(Calibration),
    Uncalibrated,
    Damaged(String),
}

impl SessionCalibration {
    fn cal(&self) -> Option<&Calibration> {
        match self {
            Self::Calibrated(c) => Some(c),
            Self::Uncalibrated | Self::Damaged(_) => None,
        }
    }

    fn notice(&self) -> Option<String> {
        match self {
            Self::Calibrated(_) => None,
            Self::Uncalibrated => Some(
                "This session has no microphone calibration file — showing uncalibrated curves."
                    .to_string(),
            ),
            Self::Damaged(err) => Some(format!(
                "This session's saved microphone calibration couldn't be read ({err}) — \
                 showing uncalibrated curves."
            )),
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
    pub const ALL: [Self; 3] = [Self::Laptop, Self::Stereo, Self::HomeTheater];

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

    /// Plain words for what is not built yet, `None` when fully built.
    #[must_use]
    pub const fn not_built(self) -> Option<&'static str> {
        match self {
            Self::Laptop | Self::Stereo => None,
            Self::HomeTheater => {
                Some("Home theater preview. Choose Stereo to measure a two-channel system.")
            }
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
            ScenarioKind::Stereo
            | ScenarioKind::Desktop
            | ScenarioKind::DesktopWorkstation
            | ScenarioKind::StereoRoom
            | ScenarioKind::Car
            | ScenarioKind::Van => Self::Stereo,
            ScenarioKind::HomeTheater => Self::HomeTheater,
        }
    }
}

struct ActiveLevel {
    stop: StopHandle,
    latest: Arc<Mutex<Option<LevelUpdate>>>,
    done: Worker<Result<LevelOutcome, AudioError>>,
    /// Stopped because the person pressed Next (not Stop / Esc).
    continue_after: bool,
}

/// A spot being measured on a worker thread.
struct SpotRun {
    spot: usize,
    /// A close-mic bass sweep of this speaker, not a spot.
    close: Option<String>,
    /// The calibration active when this run started.
    cal: Option<Calibration>,
    stop: StopHandle,
    events: Receiver<SpotEvent>,
    outcome: Worker<Result<SpotMeasurement, MeasureError>>,
    save_error: Arc<OnceLock<SessionError>>,
    /// The level now being tried, once the run was not heard and is trying louder.
    louder: Louder,
}

/// [`SpotRun::louder`].
type Louder = Arc<Mutex<Option<f64>>>;

/// "Good" means the reading is within this many dB of the target. The drawn
/// target window and the Good decision both use it (no hysteresis band that
/// makes a reading inside the window say "turn it up").
const LEVEL_GOOD_DB: f64 = 1.0;
/// Level-step targets for the laptop scenario.
const LEVEL_TARGETS: LevelTargets = LevelTargets {
    good_enter_db: LEVEL_GOOD_DB,
    good_exit_db: LEVEL_GOOD_DB,
    ..LevelTargets::nearfield()
};

/// The Level step's request for these devices and calibration: bands,
/// targets, mic sensitivity and per-band mic correction.
#[must_use]
pub fn level_request(
    output_device: String,
    input_device: String,
    output_channel: usize,
    cal: Option<&Calibration>,
) -> LevelRequest {
    level_request_in_bands(
        output_device,
        input_device,
        output_channel,
        cal,
        band_centers(50.0, 20_000.0),
        true,
    )
}

pub(crate) fn level_request_in_bands(
    output_device: String,
    input_device: String,
    output_channel: usize,
    cal: Option<&Calibration>,
    bands: Vec<f64>,
    mic_volume_checked: bool,
) -> LevelRequest {
    let mut req = LevelRequest::new(output_device, input_device);
    req.output_channel = output_channel;
    req.bands = bands;
    req.targets = LEVEL_TARGETS;
    let trusted = cal
        .and_then(crate::safe_level::trusted_sensitivity)
        .filter(|_| mic_volume_checked);
    req.needs_full_mic_volume = trusted.is_some();
    req.sensitivity_dbfs_at_94 = trusted.unwrap_or(NOMINAL_SENSITIVITY_DBFS);
    req.ear_limit_spl = crate::safe_level::EAR_LIMIT_SPL
        - if trusted.is_some() {
            0.0
        } else {
            crate::safe_level::UNCALIBRATED_MARGIN_DB
        };
    req.cal_db = req
        .bands
        .iter()
        .map(|&f| cal.map_or(0.0, |c| c.correction_db(f)))
        .collect();
    req
}

/// The target window drawn on the meter: exactly where the app says Good.
fn level_window() -> (f64, f64) {
    (
        LEVEL_TARGETS.target_spl - LEVEL_GOOD_DB,
        LEVEL_TARGETS.target_spl + LEVEL_GOOD_DB,
    )
}
/// Meter scale (dB SPL per band).
const METER_MIN: f64 = 40.0;
const METER_MAX: f64 = 100.0;

/// Hand-over slot for a background device enumeration.

type FilePickFuture = Pin<Box<dyn Future<Output = Option<(String, Vec<u8>)>>>>;

/// Repaint-notifying waker wrapping an `egui::Context` for polling async file dialogs
/// without platform-specific threads or `cfg(target_os)`.
fn repaint_waker(ctx: &egui::Context) -> Waker {
    let ptr = Arc::into_raw(Arc::new(ctx.clone())) as *const ();

    unsafe fn clone_fn(data: *const ()) -> RawWaker {
        let arc = unsafe { Arc::from_raw(data as *const egui::Context) };
        let cloned = arc.clone();
        let _ = Arc::into_raw(arc);
        RawWaker::new(Arc::into_raw(cloned) as *const (), &VTABLE)
    }

    unsafe fn wake_fn(data: *const ()) {
        let arc = unsafe { Arc::from_raw(data as *const egui::Context) };
        arc.request_repaint();
    }

    unsafe fn wake_by_ref_fn(data: *const ()) {
        let arc = unsafe { Arc::from_raw(data as *const egui::Context) };
        arc.request_repaint();
        let _ = Arc::into_raw(arc);
    }

    unsafe fn drop_fn(data: *const ()) {
        let _ = unsafe { Arc::from_raw(data as *const egui::Context) };
    }

    const VTABLE: RawWakerVTable = RawWakerVTable::new(clone_fn, wake_fn, wake_by_ref_fn, drop_fn);
    let raw = RawWaker::new(ptr, &VTABLE);
    unsafe { Waker::from_raw(raw) }
}

/// What a bottom-bar button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Go(Screen),
    Advance(Screen),
    LevelNext,
    MeasureSpot,
    GoSpot(usize),
    /// Open Measure at a spot (offered from Review and Export).
    ShowSpot(usize),
    /// Measure a spot (again).
    RemeasureSpot(usize),
    /// The close-mic bass sweep of the next speaker without one.
    CloseMic,
}

/// Default `$XDG_DATA_HOME/flatfield/sessions` folder for autosaved measurements.
fn default_sessions_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".local").join("share"))
        })
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })?;
    Some(base.join("flatfield").join("sessions"))
}

/// Plain, file-name-safe session file stem (`YYYY-MM-DD HH-MM <Scenario>`) in local time.
fn session_stem_at(unix_secs: i64, kind: ScenarioKind) -> String {
    let ts = crate::export_step::local_timestamp_hm(unix_secs);
    let sc = kind.title();
    format!("{ts} {sc}")
}

/// Plain, file-name-safe session filename (`YYYY-MM-DD HH-MM <Scenario>.flatfield`) in local time.
#[doc(hidden)]
#[must_use]
pub fn session_filename_at(unix_secs: i64, kind: ScenarioKind) -> String {
    format!("{}.flatfield", session_stem_at(unix_secs, kind))
}

/// The date part of an ISO-8601 timestamp, for the Home list.
fn recent_date(iso: &str) -> &str {
    iso.get(..10).unwrap_or(iso)
}

/// A saved session read and analysed, ready to show.
struct LoadedSession {
    path: PathBuf,
    /// The session's description; the recordings stay on the reading thread.
    session: Session,
    recovery_notice: Option<String>,
    /// Set when the measurement was unfinished and goes on being autosaved.
    autosave: Option<AutosaveSession>,
    /// The session's own calibration state (strictly isolated from connected mic).
    calibration: SessionCalibration,
    spots: Vec<Option<SpotMeasurement>>,
    /// Each speaker's close-mic bass curve.
    close_mic: Vec<SpeakerCurve>,
}

/// A session being opened on a background thread: reading and analysing every
/// recording takes seconds, so it never happens on the UI thread.
struct Opening {
    path: PathBuf,
    job: Worker<(Packed, Result<LoadedSession, String>)>,
}

/// A measurement being zipped in the background, and what to try again.
struct Packing(Worker<Packed>, PackRequest);

impl Packing {
    fn wait(self) -> Packed {
        let Packing(job, request) = self;
        job.wait(None)?.unwrap_or_else(|()| lost(request))
    }
}

/// A zip that stopped unexpectedly: the unpacked measurement is still whole.
fn lost(request: PackRequest) -> Packed {
    let e = std::io::Error::other("saving stopped unexpectedly");
    Some(Err((e.into(), Retry::Pack(request))))
}

/// A finished autosave: the `.flatfield` file written and what it holds.
type Packed = Option<Result<(PathBuf, Session), (SessionError, Retry)>>;
type PackRequest = (PathBuf, Option<bool>, Option<Box<Decisions>>);

fn save_error(e: &SessionError) -> String {
    match e {
        SessionError::Corrupt(message) => message.clone(),
        SessionError::Io(e) if e.kind() == std::io::ErrorKind::StorageFull => {
            "Couldn’t save. The disk is full. Free some space and try again.".into()
        }
        _ => "Couldn’t save. Check the save folder and free space, then try again.".into(),
    }
}

/// `session`'s manifest, listing its recordings, without their samples (all
/// the recents list needs).
fn without_samples(session: &Session) -> Session {
    let mut manifest = session.manifest.clone();
    manifest.captures = session.captures.iter().map(|c| c.entry.clone()).collect();
    let mut slim = Session::new(manifest);
    slim.decisions = session.decisions.clone();
    slim.captures = session
        .captures
        .iter()
        .map(|c| SessionCapture {
            entry: c.entry.clone(),
            samples: Vec::new(),
        })
        .collect();
    slim
}

/// Free a replaced measurement's curves and impulse responses off the UI
/// thread: handing tens of megabytes back takes longer than a frame.
fn discard<T: Send + 'static>(ctx: &egui::Context, old: T) {
    Worker::start(ctx, move || drop(old));
}

/// Read the session at `path` (resuming its autosave if unfinished) and rebuild
/// every spot's curves from the raw recordings. Slow; the app calls it on a
/// background thread. Uses strictly the session's own calibration, never the
/// connected microphone's.
fn read_session(path: PathBuf) -> Result<LoadedSession, String> {
    let (opened, autosave) = if work_dir_for(&path).is_dir() {
        let (auto, opened) = AutosaveSession::resume(&path).map_err(|e| e.plain_message())?;
        (opened, Some(auto))
    } else {
        let opened = Session::open(&path).map_err(|e| e.plain_message())?;
        (opened, None)
    };
    if opened.session.decisions != serde_json::json!({}) {
        serde_json::from_value::<Decisions>(opened.session.decisions.clone())
            .map_err(|_| "The saved measurement settings are damaged.")?;
    }
    let calibration = match opened.session.calibration.as_ref() {
        None => SessionCalibration::Uncalibrated,
        Some(copy) => match copy.active_calibration() {
            Ok(Some(cal)) => SessionCalibration::Calibrated(cal),
            Ok(None) => SessionCalibration::Uncalibrated,
            Err(err) => SessionCalibration::Damaged(err.to_string()),
        },
    };
    let cal = calibration.cal();
    let max_cap_spot = opened
        .session
        .captures
        .iter()
        .filter_map(|c| c.entry.spot_index)
        .max()
        .unwrap_or(0);
    let n_spots = if opened.session.manifest.spots.is_empty() {
        max_cap_spot.max(LAPTOP_SPOTS.len())
    } else {
        opened.session.manifest.spots.len().max(max_cap_spot)
    };
    // A laptop's curves are room-free with the close-mic bass joined below; every other
    // setup keeps the room (owner 2026-12-05).
    let kind = opened.session.manifest.scenario;
    let close_mic = crate::spots::close_mic_curves(&opened.session.captures, cal);
    let spots = analyse_spots(n_spots, &opened.session.captures, cal)
        .into_iter()
        .map(|m| m.map(|m| m.for_scenario(kind, &close_mic, cal)))
        .collect();
    Ok(LoadedSession {
        close_mic,
        path,
        session: without_samples(&opened.session),
        recovery_notice: opened.recovery_notice,
        autosave,
        calibration,
        spots,
    })
}

/// How much quieter than the spots' plain level the close-mic level check plays, dB. By
/// inverse distance (6 dB per halving) a small source heard from 2 cm instead of ~50 cm
/// is up to 20·log10(25) ≈ 28 dB louder; a real laptop gains less, as 2 cm is close to
/// the driver's own size and the ears' reading includes the desk's reflection. So the
/// check starts quiet enough to stay under the mic's limit in the usual case, and the
/// sweep's level comes from what the check hears ([`LevelCheck`]), not from this.
pub const CLOSE_MIC_QUIETER_DB: f64 = 15.0;

/// How much louder each automatic try plays when a measurement was not heard, dB.
const LOUDER_STEP_DB: f64 = 6.0;

/// Shown while a measurement that was not heard is played again, louder.
pub const LOUDER_NOTE: &str = "Couldn't hear that, so trying a bit louder…";

/// Shown only after the loudest safe try was not heard either: the one time the person
/// has something to do.
pub const NOT_HEARD: &str = "Couldn't hear the speaker, even at the loudest safe level. \
     Check that the mic is plugged in and held where the screen shows, and that the \
     speakers aren't muted, then press Try again.";

/// Whether the recording did not hold the sweep's timing chirps.
fn not_heard(e: &MeasureError) -> bool {
    matches!(
        e,
        MeasureError::Timing(TimingError::RefNotFound | TimingError::CaptureTooShort)
    )
}

/// Run `measure` at `from_dbfs`, and each time it was not heard again [`LOUDER_STEP_DB`]
/// louder, up to and never past `max_dbfs`, without asking the person anything (owner
/// 2026-12-07). `louder` holds the level of each louder try.
fn louder_until_heard<T>(
    from_dbfs: f64,
    max_dbfs: f64,
    stop: &StopHandle,
    louder: &Mutex<Option<f64>>,
    mut measure: impl FnMut(f64) -> Result<T, MeasureError>,
) -> Result<T, MeasureError> {
    let mut level = from_dbfs.min(max_dbfs);
    loop {
        match measure(level) {
            Err(e) if not_heard(&e) && level < max_dbfs - 1e-9 && !stop.is_stopped() => {
                level = (level + LOUDER_STEP_DB).min(max_dbfs);
                if let Ok(mut l) = louder.lock() {
                    *l = Some(level);
                }
            }
            r => return r,
        }
    }
}

/// A speaker's name for a sentence: "Left", "Right", "Speaker".
fn speaker_word(label: &str) -> String {
    label.to_string()
}

/// The narrowest a Level band tile gets, px: its words ("out of range") fit inside.
const LEVEL_TILE_MIN_W: f32 = 88.0;

/// The mic peak the close-mic sweep aims for, dBFS: its bass gains over the ears' reading
/// exactly what its peak gains over theirs (same mic, same room noise), so it plays as
/// loud as the mic's headroom allows, with 6 dB to spare.
pub const CLOSE_MIC_PEAK_DBFS: f64 = -6.0;
/// A close-mic take peaking under this is played again louder, dBFS.
const CLOSE_MIC_RETAKE_UNDER_DBFS: f64 = -15.0;

/// The close-mic sweep of `ch`: after the countdown a short level check at `base`'s quiet
/// level, then one sweep at the level that puts its peak on [`CLOSE_MIC_PEAK_DBFS`],
/// never louder than `max_level_dbfs` (the spots' plain level: what the speaker already
/// played). Only if the mic was moved in between is it played again: 10 dB quieter after
/// a clipped take (never clip), louder after one under [`CLOSE_MIC_RETAKE_UNDER_DBFS`]
/// that had room to be. Returns the spot result and its take.
fn measure_close_mic(
    backend: &dyn Backend,
    mut base: MeasureRequest,
    max_level_dbfs: f64,
    ch: &SpotChannel,
    countdown_s: f64,
    events: &std::sync::mpsc::Sender<SpotEvent>,
) -> Result<(flatfield_audio::spot::SpotResult, MeasureResult), MeasureError> {
    for attempt in 0..3 {
        let mut sr = flatfield_audio::spot::SpotRequest::new(base.clone(), vec![ch.clone()]);
        sr.repeats = 1;
        sr.max_retakes = 0;
        sr.together = false;
        sr.start_delay_s = if attempt == 0 { countdown_s } else { 0.0 };
        sr.countdown_beeps = attempt == 0;
        sr.level_check = (attempt == 0).then_some(LevelCheck {
            target_peak_dbfs: CLOSE_MIC_PEAK_DBFS,
            max_level_dbfs,
            min_level_dbfs: MIN_LEVEL_DBFS,
        });
        let (r, take) = match flatfield_audio::spot::measure_spot(backend, &sr, events) {
            Ok(r) => {
                let Some(take) = r.channels.first().and_then(|t| t.takes.last()).cloned() else {
                    return Err(MeasureError::SolveFailed);
                };
                (r, take)
            }
            Err(MeasureError::Clipped) if attempt < 2 => {
                base.level_dbfs = (base.level_dbfs - 10.0).max(MIN_LEVEL_DBFS);
                continue;
            }
            Err(e) => return Err(e),
        };
        let louder = (CLOSE_MIC_PEAK_DBFS - take.peak_dbfs)
            .min(max_level_dbfs - take.effective_level_dbfs)
            .max(0.0);
        let next = if take.clipping {
            -10.0
        } else if take.peak_dbfs < CLOSE_MIC_RETAKE_UNDER_DBFS && louder >= 3.0 {
            louder
        } else {
            return Ok((r, take));
        };
        if attempt == 2 {
            if take.clipping {
                return Err(MeasureError::Audio(AudioError::Backend(
                    "the microphone clipped even 20 dB quieter; hold it a little further away"
                        .to_string(),
                )));
            }
            return Ok((r, take));
        }
        base.level_dbfs = (take.effective_level_dbfs + next).max(MIN_LEVEL_DBFS);
    }
    Err(MeasureError::SolveFailed)
}

/// The session's record of a close-mic sweep of `label` (no spot).
fn close_mic_entry(base: &MeasureRequest, label: &str, res: &MeasureResult) -> SessionCapture {
    let fs = f64::from(res.output_sample_rate);
    let eff = res.effective_level_dbfs;
    let amp = dbfs_to_linear(eff);
    let sweep = base.preset.params(fs, amp);
    let mut ref_p = RefParams::default_at(fs);
    ref_p.amplitude = amp;
    let stim = StimulusParams::standard(sweep, ref_p, base.tail_s, eff, base.ceiling_dbfs);
    let mut entry = CaptureEntry::sweep(
        0,
        label,
        vec![usize::from(label == "Right")],
        1,
        res.input_sample_rate,
        stim,
    );
    entry.spot_index = None;
    entry.close_mic = true;
    entry.file = format!("close-mic-{}.flac", label.to_lowercase());
    entry.output_sample_rate_hz = res.output_sample_rate;
    entry.playback_start_sample = res.capture.playback_start;
    SessionCapture::from_f64_samples(entry, &res.capture.samples)
}

/// Every spot's measurement from its recordings, spots shared out over the
/// cores (one is left for the screen).
fn analyse_spots(
    n_spots: usize,
    captures: &[SessionCapture],
    cal: Option<&Calibration>,
) -> Vec<Option<SpotMeasurement>> {
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get().saturating_sub(1))
        .clamp(1, n_spots.max(1));
    let next = AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<SpotMeasurement>>> =
        (0..n_spots).map(|_| Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(slot) = slots.get(i) else { break };
                    let m = SpotMeasurement::from_captures(i + 1, captures, cal);
                    if let Ok(mut g) = slot.lock() {
                        *g = m;
                    }
                }
            });
        }
    });
    slots
        .into_iter()
        .map(|s| {
            s.into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
        .collect()
}

/// Top-level `eframe::App` state.
pub struct FlatfieldApp {
    backend: Arc<dyn Backend>,
    is_fake_audio: bool,
    theme_mode: ThemeMode,
    devices: Vec<DeviceInfo>,
    /// Chosen output, microphone, that microphone's calibration, and checked level.
    connected: Connected,
    /// Calibration belonging strictly to an opened session (never the connected mic).
    session_calibration: Option<SessionCalibration>,
    /// True when `error_message` is a disconnected-device banner cleared on reconnect.
    disconnect_error: bool,
    cal_store: Option<CalStore>,
    /// Stored calibrations for the connected mic model, last used first.
    stored_cals: Vec<StoredCal>,
    error_message: Option<String>,
    pending_file_pick: Option<FilePickFuture>,
    screen: Screen,
    /// The session's setup, exactly as saved (several kinds share a picker card).
    kind: ScenarioKind,
    /// Number of integrated subs. Only legacy files may leave this unknown.
    sub_count: Option<usize>,
    seats: usize,
    target_chosen: bool,
    theater: crate::theater::Theater,
    /// Each spot's measured low end, Hz, for the missing-subwoofer check
    /// (precomputed with `overall`).
    spot_low_ends: Vec<Option<f64>>,
    /// True once a session has started ("New measurement" or opening a saved session).
    has_active_session: bool,
    scenario_confirmed: bool,
    connect_confirmed: bool,
    level_confirmed: bool,
    export_unlocked: bool,
    active_level: Option<ActiveLevel>,
    level_view: Option<LevelUpdate>,
    /// Each speaker's safe ceiling, probed at the first spot measured after the Level
    /// step ([`crate::safe_level`]); a new level setting probes again.
    safe_ceiling: Option<Vec<crate::safe_level::Ceiling>>,
    level_note: Option<String>,
    /// Latest room-noise silence capture from Level, written into the autosave session.
    noise_capture: Option<Capture>,
    /// Result slot of a device enumeration running on a background thread.
    pending_devices: Option<Worker<Result<Vec<DeviceInfo>, AudioError>>>,
    /// Set by the hotplug watcher (or [`Self::notify_devices_changed`]) when
    /// USB audio devices appear or go away.
    devices_changed: Arc<AtomicBool>,
    /// A change arrived while an enumeration was pending; run another after it.
    devices_refresh_again: bool,
    /// A follow-up refresh is due at this time (PipeWire nodes lag the card).
    devices_followup_at: Option<Instant>,
    /// "EasyEffects is on — ..." once the backend verified the bypass.
    effects_note: Option<String>,
    repaint_ctx: egui::Context,
    /// What the error banner's "Try again" button repeats.
    retry: Option<Retry>,
    countdown_s: f64,
    current_spot: usize,
    spots: Vec<Option<SpotMeasurement>>,
    /// Spot table of the active session (`&LAPTOP_SPOTS` for new sessions,
    /// `&LEGACY_LAPTOP_SPOTS` for old 8-spot sessions, `&[]` when unmatched).
    spot_table: &'static [Spot],
    /// Stored manifest spot labels of an opened session (used when `spot_table` is empty).
    spot_labels: Vec<String>,
    /// Per-spot solve weights for `spots`, derived from `spot_table`.
    spot_weights: Vec<f64>,
    spot_run: Option<SpotRun>,
    /// Each speaker's close-mic bass curve (a laptop whose bass is too quiet at the ears).
    close_mic: Vec<SpeakerCurve>,
    spot_status: Option<SpotStatus>,
    /// Glyphs of every screen are rasterized (done on the first frame).
    glyphs_warm: bool,
    /// Every screen has been laid out once, unseen (done on the first frame).
    screens_warm: bool,
    /// Each speaker's mean over the measured spots (precomputed for Review).
    overall: Vec<SpeakerCurve>,
    review: ReviewState,
    /// Each spot's measuring loop: charts, rounds, steadiness (SPEC §4 step 5).
    loop_views: Vec<Arc<Mutex<LoopView>>>,
    /// Where the Measure screen's charts were drawn last frame.
    charts_rect: Option<Rect>,
    /// The session-list number last written to the session ([`Self::note_error_db`]).
    error_db_noted: Option<f64>,
    /// What the scrolled page covered last frame, margins included.
    page_rect: Option<Rect>,
    export: ExportState,
    /// Directory where new autosaved `.flatfield` sessions are created.
    sessions_dir: Option<PathBuf>,
    /// Recent sessions store (`recent.json`).
    recent_sessions: Option<RecentSessions>,
    /// Cached recent sessions shown on Home.
    recent_list: Vec<RecentEntry>,
    /// Active incremental autosave session while measuring.
    autosave: Option<Arc<Mutex<AutosaveSession>>>,
    /// An autosave being zipped into its `.flatfield` file in the background.
    packing: Option<Packing>,
    /// A saved session being read in the background.
    opening: Option<Opening>,
    /// Currently open or active session file path.
    active_session_path: Option<PathBuf>,
    /// True when the active session was opened from disk (marks steps done).
    opened_from_disk: bool,
    /// Recovery notice when an unfinished session was resumed.
    recovery_notice: Option<String>,
}

/// The action an error banner's "Try again" button repeats.
#[derive(Clone, Debug, PartialEq)]
enum Retry {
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

/// Watch sound cards on Linux and native endpoints on macOS and Windows.
fn spawn_device_watcher(changed: Arc<AtomicBool>, ctx: egui::Context) {
    Worker::start(&ctx.clone(), move || {
        #[cfg(target_os = "linux")]
        let snapshot = || std::fs::read_to_string("/proc/asound/cards").ok();
        #[cfg(not(target_os = "linux"))]
        let snapshot = flatfield_audio::endpoint_names;
        let mut seen = snapshot();
        loop {
            std::thread::sleep(Duration::from_secs(1));
            if let Some(now) = snapshot()
                && seen.as_ref() != Some(&now)
            {
                seen = Some(now);
                changed.store(true, Ordering::SeqCst);
                ctx.request_repaint();
            }
        }
    });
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
            devices: Vec::new(),
            connected: Connected::new(),
            session_calibration: None,
            disconnect_error: false,
            cal_store: if is_fake_audio {
                None
            } else {
                CalStore::default_location()
            },
            stored_cals: Vec::new(),
            error_message: None,
            pending_file_pick: None,
            screen: Screen::Home,
            kind: ScenarioKind::Laptop,
            sub_count: Some(0),
            seats: 1,
            target_chosen: false,
            theater: crate::theater::Theater::default(),
            spot_low_ends: Vec::new(),
            has_active_session: false,
            scenario_confirmed: false,
            connect_confirmed: false,
            level_confirmed: false,
            export_unlocked: false,
            active_level: None,
            level_view: None,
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
            loop_views: Vec::new(),
            charts_rect: None,
            error_db_noted: None,
            page_rect: None,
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
            autosave: None,
            packing: None,
            opening: None,
            active_session_path: None,
            opened_from_disk: false,
            recovery_notice: None,
        };
        app.refresh_recents();
        app.refresh_devices();
        if !is_fake_audio {
            spawn_device_watcher(Arc::clone(&app.devices_changed), cc.egui_ctx.clone());
        }
        app
    }

    /// Where calibration copies are kept (`None`: nowhere).
    pub fn set_cal_store(&mut self, store: Option<CalStore>) {
        self.cal_store = store;
        self.sync_cal_store();
    }

    /// Where autosaved `.flatfield` sessions and `recent.json` are kept
    /// (`sessions_dir` and `recent_sessions`). Used by tests to isolate disk
    /// storage and by real runs via `$XDG_DATA_HOME/flatfield`.
    pub fn set_session_store(
        &mut self,
        sessions_dir: Option<PathBuf>,
        recents: Option<RecentSessions>,
    ) {
        self.sessions_dir = sessions_dir;
        self.recent_sessions = recents;
        self.refresh_recents();
    }

    /// Reload the recent sessions list (and scan `sessions_dir` for any
    /// unfinished `.flatfield.work` autosaves not yet listed).
    pub fn refresh_recents(&mut self) {
        let mut list = self
            .recent_sessions
            .as_ref()
            .and_then(|r| r.list().ok())
            .unwrap_or_default();

        if let Some(dir) = &self.sessions_dir
            && let Ok(rd) = std::fs::read_dir(dir)
        {
            for item in rd.flatten() {
                let path = item.path();
                let name = item.file_name().to_string_lossy().into_owned();
                if path.is_dir() && name.ends_with(".flatfield.work") {
                    let target_name = name.trim_end_matches(".work");
                    let target_path = dir.join(target_name);
                    if !list.iter().any(|e| e.path == target_path)
                        && let Ok(opened) = Session::open(&target_path)
                    {
                        if let Some(r) = &self.recent_sessions {
                            let _ = r.record(&target_path, &opened.session);
                        } else {
                            let spots_measured = opened
                                .session
                                .manifest
                                .captures
                                .iter()
                                .filter(|c| c.kind != CaptureKind::NoiseFloor)
                                .filter_map(|c| c.spot_index)
                                .collect::<std::collections::BTreeSet<_>>()
                                .len();
                            list.insert(
                                0,
                                RecentEntry {
                                    path: target_path.clone(),
                                    title: target_name.trim_end_matches(".flatfield").to_string(),
                                    scenario: opened.session.manifest.scenario,
                                    spots_measured,
                                    last_opened_at: opened.session.manifest.updated_at.clone(),
                                    error_db: opened.session.manifest.error_db,
                                },
                            );
                        }
                    }
                }
            }
            if let Some(r) = &self.recent_sessions
                && let Ok(updated) = r.list()
            {
                list = updated;
            }
        }
        self.recent_list = list;
    }

    /// Record `session` in the recents list. An autosave's in-memory
    /// manifest does not list its captures (they are synced only when
    /// written to disk), so sync the capture entries first — otherwise
    /// Home would say "0 spots measured" for a session in progress.
    fn record_recent(&self, path: &Path, session: &Session) {
        if let Some(recents) = &self.recent_sessions {
            let mut manifest = session.manifest.clone();
            manifest.captures = session.captures.iter().map(|c| c.entry.clone()).collect();
            let _ = recents.record(path, &Session::new(manifest));
        }
    }

    /// Recent sessions currently listed on Home.
    #[must_use]
    pub fn recent_entries(&self) -> &[RecentEntry] {
        &self.recent_list
    }

    /// Active or most recently saved/opened `.flatfield` session path.
    #[must_use]
    pub fn active_session_path(&self) -> Option<&Path> {
        self.active_session_path.as_deref()
    }

    /// Recovery notice from opening/resuming an interrupted measurement.
    #[must_use]
    pub fn recovery_notice(&self) -> Option<&str> {
        self.recovery_notice.as_deref()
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

    /// The measuring level, as the Level step would set it (tests; updates an existing
    /// checked level only, never creating one without a valid Level check).
    pub fn set_level_dbfs(&mut self, dbfs: f64) {
        self.connected.set_checked_level_dbfs(dbfs);
    }

    /// Connected devices, microphone calibration, and checked level as one value.
    #[must_use]
    pub fn connected(&self) -> &Connected {
        &self.connected
    }

    /// Notice shown on Review when an opened session has no (or a damaged) calibration.
    #[must_use]
    pub fn session_calibration_notice(&self) -> Option<String> {
        self.opened_from_disk
            .then(|| {
                self.session_calibration
                    .as_ref()
                    .and_then(SessionCalibration::notice)
            })
            .flatten()
    }

    /// Calibration used to interpret and solve the active session's curves: for an
    /// opened session strictly that session's own calibration (`None` if uncalibrated);
    /// for a live session, the connected microphone's calibration.
    fn active_session_calibration(&self) -> Option<&Calibration> {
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

    /// What a session file stores for the subwoofer.
    fn stored_sub_answer(&self) -> Option<bool> {
        match self.kind.subwoofer_question() {
            SubwooferQuestion::Ask => self.sub_count.map(|n| n > 0),
            SubwooferQuestion::Assumed => Some(true),
            SubwooferQuestion::Skip => None,
        }
    }

    /// Note the answer to "Is there a subwoofer?" and save it with the measurement,
    /// if there is one on disk yet.
    fn set_sub_answer(&mut self, answer: bool) {
        if self.stored_sub_answer() == Some(answer) {
            return;
        }
        self.sub_count = Some(usize::from(answer));
        let stored = self.stored_sub_answer();
        if let Some(auto) = self.autosave.clone() {
            if let Ok(mut g) = auto.lock()
                && let Err(e) = store_sub_answer(&mut g, stored)
            {
                self.show_error(save_error(&e), Some(Retry::Save));
            }
            return;
        }
        let Some(path) = self.active_session_path.clone() else {
            return;
        };
        if !path.is_file() && !work_dir_for(&path).is_dir() && self.packing.is_none() {
            return;
        }
        // A finished file: rewritten in the background (unpacking and encoding the
        // recordings takes seconds).
        self.pack_file(None, (path, stored, None));
    }

    fn pack_file(&mut self, active: Option<AutosaveSession>, request: PackRequest) {
        let again = request.clone();
        let (path, sub, settings) = request;
        let earlier = self.packing.take();
        let job = Worker::start(&self.repaint_ctx, move || {
            let earlier = earlier.and_then(Packing::wait);
            let packed = (|| {
                let mut auto = match active {
                    Some(auto) => auto,
                    None => AutosaveSession::resume(&path)?.0,
                };
                store_sub_answer(&mut auto, sub)?;
                if let Some(d) = &settings {
                    auto.set_decisions(serde_json::to_value(d)?)?;
                }
                let session = without_samples(auto.session());
                auto.finish().map(|p| (p, session))
            })();
            let result = packed.map_err(|e| (e, Retry::Pack((path, sub, settings))));
            earlier.filter(Result::is_err).or(Some(result))
        });
        self.packing = Some(Packing(job, again));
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

    /// Whether a measurement session is active (started via "New measurement" or opened
    /// from disk). On cold Home this is `false` and all six calibration steps are locked.
    #[must_use]
    pub fn has_active_session(&self) -> bool {
        self.has_active_session
    }

    /// Switch screens. Ignored while a spot is being measured, while opening a session,
    /// or when `screen` is still locked; stops the level test sound if it is playing.
    pub fn set_screen(&mut self, screen: Screen) {
        if self.is_measuring()
            || self.is_opening()
            || screen == self.screen
            || !self.step_unlocked(screen)
        {
            return;
        }
        if self.screen == Screen::Review {
            self.start_packing();
        }
        if self.screen == Screen::Export {
            self.export.leave();
        }
        if let Some(active) = &self.active_level {
            active.stop.stop();
        }
        if screen == Screen::Home {
            self.refresh_recents();
        }
        self.screen = screen;
    }

    /// Advance forward via the bottom bar's primary button, confirming the current step
    /// and unlocking the next step in order.
    fn advance_screen(&mut self, next: Screen) {
        if self.is_measuring() || self.is_opening() || !self.has_active_session {
            return;
        }
        match (self.screen, next) {
            (Screen::Scenario, Screen::Connect) => {
                self.scenario_confirmed = true;
            }
            (Screen::Connect, Screen::Level) => {
                self.connect_confirmed = true;
            }
            (Screen::Review, Screen::Export) => {
                self.export_unlocked = true;
            }
            _ => {}
        }
        self.set_screen(next);
    }

    /// Establish the whole plan before Level, when no captures can be lost.
    fn prepare_spots(&mut self) {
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
        self.start_packing();
        self.autosave = None;
        self.active_session_path = None;
        self.has_active_session = true;
        self.opened_from_disk = false;
        self.recovery_notice = None;
        self.scenario_confirmed = false;
        self.connect_confirmed = false;
        self.level_confirmed = false;
        self.export_unlocked = false;
        self.connected.clear_level();
        self.session_calibration = None;
        self.level_view = None;
        self.safe_ceiling = None;
        self.level_note = None;
        self.noise_capture = None;
        self.seats = 1;
        self.sub_count = Some(0);
        self.target_chosen = false;
        self.theater = crate::theater::Theater::default();
        self.review.notify_measurements_changed();
        self.loop_views.clear();
        // A new measurement uses the current picker kind.
        self.kind = self.scenario().to_session_kind();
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

    /// Open a `.flatfield` session (or resume an unfinished `.flatfield.work`
    /// autosave directory). Finished sessions jump straight to Review with the
    /// measurement steps marked done and curves rebuilt from the raw captures;
    /// unfinished sessions resume autosave. Returns once it is open; the app
    /// itself uses [`Self::begin_open_session`].
    pub fn open_session(&mut self, path: impl AsRef<Path>) {
        let Some(path) = self.prepare_open(path.as_ref()) else {
            return;
        };
        self.wait_for_packing(None);
        let loaded = read_session(path);
        self.show_session(loaded);
    }

    /// As [`Self::open_session`], reading on a background thread so the screen
    /// keeps drawing; Home says "Opening…" until it is ready.
    pub fn begin_open_session(&mut self, path: impl AsRef<Path>) {
        let Some(path) = self.prepare_open(path.as_ref()) else {
            return;
        };
        self.set_screen(Screen::Home);
        self.start_packing();
        // The file being opened may be the one still being written.
        let packing = self.packing.take();
        let target = path.clone();
        let job = Worker::start(&self.repaint_ctx, move || {
            let packed = packing.and_then(Packing::wait);
            (packed, read_session(target))
        });
        self.opening = Some(Opening { path, job });
    }

    /// Whether a saved session is still being read.
    #[must_use]
    pub fn is_opening(&self) -> bool {
        self.opening.is_some()
    }

    /// Whether a measurement is still being written to its `.flatfield` file.
    #[must_use]
    pub fn is_saving_session(&self) -> bool {
        self.packing.is_some()
    }

    /// Stop sounds and name the session file for `path`, which may be the file
    /// or its `.flatfield.work` autosave directory. `None` while busy.
    fn prepare_open(&mut self, path: &Path) -> Option<PathBuf> {
        if self.is_measuring() || self.is_opening() {
            return None;
        }
        if let Some(active) = &self.active_level {
            active.stop.stop();
        }
        let path = path.to_path_buf();
        if path.is_dir()
            && path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().ends_with(".flatfield.work"))
        {
            let s = path.to_string_lossy();
            Some(PathBuf::from(
                s.strip_suffix(".work").unwrap_or(&s).to_string(),
            ))
        } else {
            Some(path)
        }
    }

    /// Show a session that was just read, or say why it could not be.
    fn show_session(&mut self, loaded: Result<LoadedSession, String>) {
        let loaded = match loaded {
            Ok(l) => l,
            Err(msg) => {
                self.show_error(msg, None);
                return;
            }
        };
        let path = loaded.path;
        let session = loaded.session;
        self.error_message = None;
        self.retry = None;
        self.recovery_notice = loaded.recovery_notice;
        self.active_session_path = Some(path.clone());
        self.autosave = loaded.autosave.map(|a| Arc::new(Mutex::new(a)));
        self.has_active_session = true;
        self.opened_from_disk = true;
        self.kind = session.manifest.scenario;
        self.sub_count = session.manifest.has_subwoofer.map(|on| {
            if on {
                session.manifest.subwoofer_count.unwrap_or(1).clamp(1, 999)
            } else {
                0
            }
        });
        self.seats = if self.kind == ScenarioKind::Stereo {
            session
                .manifest
                .spots
                .iter()
                .filter_map(|s| s.seat.as_deref())
                .collect::<std::collections::HashSet<_>>()
                .len()
                .max(1)
        } else {
            1
        };
        self.target_chosen = true;
        self.review.set_scenario(self.kind);
        self.review
            .set_decisions(Decisions::for_scenario(self.kind));
        self.export.sync_scenario(self.kind);
        self.scenario_confirmed = true;
        self.connect_confirmed = true;
        self.level_confirmed = false;
        self.export_unlocked = self.autosave.is_none();
        self.connected.clear_level();
        self.level_view = None;
        self.level_note = None;
        self.noise_capture = None;
        self.safe_ceiling = None;
        self.session_calibration = Some(loaded.calibration);
        let labels: Vec<String> = session
            .manifest
            .spots
            .iter()
            .map(|s| s.label.clone())
            .collect();
        self.spot_table = spot_table_for(&labels).unwrap_or(&[]);
        self.spot_labels = labels;
        discard(
            &self.repaint_ctx,
            std::mem::replace(&mut self.spots, loaded.spots),
        );
        self.close_mic = loaded.close_mic;
        self.spot_weights = spot_weights(self.spot_table, self.spots.len());
        // Older files use the recognized placement table, or equal weights for
        // unknown layouts. Only Stereo records the active seat weights directly.
        if self.kind == ScenarioKind::Stereo {
            for (weight, spec) in self.spot_weights.iter_mut().zip(&session.manifest.spots) {
                if spec.weight.is_finite() && spec.weight > 0.0 {
                    *weight = spec.weight;
                }
            }
        }
        // Restore the saved target curve and measured boost limits (legacy files with `{}`
        // keep the scenario's default target curve).
        if let Ok(saved) = serde_json::from_value::<Decisions>(session.decisions.clone()) {
            let mut d = self.review.decisions().clone();
            d.target = saved.target;
            d.proven = saved.proven;
            d.close_mic_skipped = saved.close_mic_skipped;
            self.review.set_decisions(d);
        }
        self.rebuild_overall();
        // Each measured spot's charts show its stored curves.
        self.loop_views = self
            .spots
            .iter()
            .map(|m| {
                Arc::new(Mutex::new(
                    m.as_ref()
                        .map(crate::measure_loop::view_of_measured)
                        .unwrap_or_default(),
                ))
            })
            .collect();
        self.current_spot = self.spots.iter().position(Option::is_none).unwrap_or(0);
        self.spot_status = None;

        if let Some(recents) = &self.recent_sessions {
            let _ = recents.record(&path, &session);
        }
        self.refresh_recents();
        self.screen = Screen::Review;
    }

    fn poll_session_files(&mut self, ctx: &egui::Context) {
        if !self.wait_for_packing(Some(Instant::now())) {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        let Some(done) = self.opening.as_ref().and_then(|o| o.job.poll()) else {
            if self.opening.is_some() {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
            return;
        };
        let Some(opening) = self.opening.take() else {
            return;
        };
        match done {
            Ok((packed, loaded)) => {
                self.show_session(loaded);
                self.note_packed(packed);
            }
            Err(()) => self.show_error(
                "Opening that measurement stopped unexpectedly. Press Try again.".to_string(),
                Some(Retry::Open(opening.path)),
            ),
        }
        ctx.request_repaint();
    }

    /// Package an active autosave `.work` directory into the final `.flatfield`
    /// zip, and return once it is written (closing the app).
    pub fn finish_autosave(&mut self) {
        self.start_packing();
        self.wait_for_packing(None);
    }

    /// Start zipping the active autosave in the background (leaving Review):
    /// encoding every recording takes seconds.
    fn start_packing(&mut self) {
        if self.autosave.is_none() {
            return;
        }
        self.wait_for_packing(None);
        let Some(arc) = self.autosave.take() else {
            return;
        };
        let auto = match Arc::try_unwrap(arc) {
            Ok(mutex) => mutex
                .into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Err(shared) => {
                // Spot worker still holds a reference; keep it alive.
                self.autosave = Some(shared);
                return;
            }
        };
        let path = auto.target_path().to_owned();
        let settings = Some(Box::new(self.decisions().clone()));
        self.pack_file(Some(auto), (path, self.stored_sub_answer(), settings));
    }

    /// Wait until a background zip is written (needed before the file is read
    /// or measured into again), or `deadline` passes: false while it still writes.
    fn wait_for_packing(&mut self, deadline: Option<Instant>) -> bool {
        let Some(packing) = &self.packing else {
            return true;
        };
        let Some(done) = packing.0.wait(deadline) else {
            return false;
        };
        if let Some(Packing(_, request)) = self.packing.take() {
            self.note_packed(done.unwrap_or_else(|()| lost(request)));
        }
        true
    }

    fn note_packed(&mut self, packed: Packed) {
        if let Some(Err((e, retry))) = packed {
            self.show_error(save_error(&e), Some(retry));
        } else if let Some(Ok((path, session))) = packed {
            self.record_recent(&path, &session);
            self.refresh_recents();
        }
    }

    fn build_calibration_copy(&self) -> Option<CalibrationCopy> {
        let loaded = self.connected.mic_calibration()?;
        let model = self
            .mic_model()
            .unwrap_or_else(|| "Measurement microphone".to_string());
        Some(loaded.build_copy(model, self.wants_ninety_deg()))
    }

    fn build_session_manifest(&self) -> Manifest {
        let chs = self.spot_channels();
        let layout = ChannelLayout {
            name: if chs.len() == 1 {
                "Mono".to_string()
            } else {
                "Stereo".to_string()
            },
            channels: chs
                .iter()
                .map(|c| ChannelSpec {
                    index: c.index,
                    id: c.label.to_ascii_lowercase().replace(' ', "-"),
                    label: c.label.clone(),
                })
                .collect(),
        };
        let mut m = Manifest::new(self.kind, layout);
        m.has_subwoofer = self.stored_sub_answer();
        let out_dev = self.connected.output_name().map(|name| {
            let dev = self.devices.iter().find(|d| d.is_output && d.name == name);
            let rate = dev
                .and_then(|d| d.default_output_config.as_ref().map(|c| c.sample_rate))
                .unwrap_or(48_000);
            let channels = dev.map(|d| d.max_channels.max(1));
            DeviceRecord {
                plain_name: Some(self.label_of(name, false)),
                technical_id: Some(name.to_string()),
                actual_sample_rate_hz: rate,
                channels,
            }
        });
        let in_dev = self.connected.input_name().map(|name| {
            let dev = self.devices.iter().find(|d| d.is_input && d.name == name);
            let rate = dev
                .and_then(|d| d.default_input_config.as_ref().map(|c| c.sample_rate))
                .unwrap_or(48_000);
            let channels = dev
                .and_then(|d| d.default_input_config.as_ref().map(|c| c.channels))
                .or(Some(1));
            DeviceRecord {
                plain_name: Some(self.label_of(name, true)),
                technical_id: Some(name.to_string()),
                actual_sample_rate_hz: rate,
                channels,
            }
        });
        m.devices = SessionDevices {
            output: out_dev,
            input: in_dev,
            host_model_id: None,
        };
        if let Some(lvl) = self.connected.level_setting().or(self.level_view.as_ref()) {
            m.level = Some(LevelRecord {
                digital_dbfs: lvl.digital_dbfs,
                target_spl: LEVEL_TARGETS.target_spl,
                measured_spl: lvl.assessment.as_ref().and_then(|a| a.reading_spl),
                band_centers_hz: lvl.bands.clone(),
                noise_floor_spl: lvl.noise_spl.clone(),
            });
        }
        m.spots = if self.kind == ScenarioKind::Stereo {
            m.subwoofer_count = self.sub_count.filter(|&n| n > 1);
            crate::spots::stereo_plan(self.seats)
        } else {
            LAPTOP_SPOTS
                .iter()
                .enumerate()
                .map(|(i, s)| SpotSpec {
                    index: i + 1,
                    label: s.describe(),
                    seat: None,
                    weight: s.weight,
                    offset_cm: Some([s.out_cm, s.forward_cm, 0.0]),
                })
                .collect()
        };
        m
    }

    fn ensure_autosave(&mut self) -> Result<(), SessionError> {
        self.wait_for_packing(None);
        if let Some(auto) = &self.autosave {
            if let Ok(mut g) = auto.lock() {
                g.set_calibration(self.build_calibration_copy())?;
                store_sub_answer(&mut g, self.stored_sub_answer())?;
                if let Some(level) = self.build_session_manifest().level
                    && g.session().manifest.level.as_ref() != Some(&level)
                {
                    g.update_manifest(|m| m.level_history.extend(m.level.replace(level)))?;
                }
            }
            return Ok(());
        }
        // Measuring again in a session that was already finished (zipped on
        // leaving Review) or opened from disk: unpack and keep going in the
        // same file instead of starting a second, half-empty one.
        if let Some(path) = self.active_session_path.clone()
            && (path.is_file() || work_dir_for(&path).is_dir())
        {
            let (auto, _) = AutosaveSession::resume(&path)?;
            self.autosave = Some(Arc::new(Mutex::new(auto)));
            return self.ensure_autosave();
        }
        if self.sessions_dir.is_none() && self.is_fake_audio {
            return Ok(());
        }
        let missing = || SessionError::Corrupt("No save folder is available.".into());
        let dir = self.sessions_dir.as_ref().ok_or_else(missing)?;
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()) as i64;
        let stem = session_stem_at(secs, self.kind);
        let mut target_path = dir.join(format!("{stem}.flatfield"));
        let mut suffix = 2u32;
        while target_path.exists() || work_dir_for(&target_path).exists() {
            target_path = dir.join(format!("{stem} ({suffix}).flatfield"));
            suffix += 1;
        }
        let manifest = self.build_session_manifest();
        let mut auto = AutosaveSession::create(&target_path, manifest)?;
        auto.set_calibration(self.build_calibration_copy())?;
        auto.set_decisions(serde_json::to_value(self.review.decisions())?)?;
        if let Some(noise) = &self.noise_capture {
            let entry = CaptureEntry::noise_floor(None, 1, noise.input_sample_rate);
            let q = SessionCapture::from_f64_samples(entry.clone(), &noise.samples);
            auto.record_capture(entry, &q.samples)?;
        }
        self.record_recent(&target_path, auto.session());
        self.active_session_path = Some(target_path);
        self.autosave = Some(Arc::new(Mutex::new(auto)));
        self.refresh_recents();
        Ok(())
    }

    /// Whether the level test sound is playing.
    #[must_use]
    pub fn is_level_running(&self) -> bool {
        self.active_level.is_some()
    }

    /// Whether any sound is playing or about to (measuring or level test).
    #[must_use]
    pub fn is_playing(&self) -> bool {
        self.is_measuring() || self.is_level_running()
    }

    /// Latest live level reading, if any.
    #[must_use]
    pub fn level_view(&self) -> Option<&LevelUpdate> {
        self.level_view.as_ref()
    }

    /// The level setting noted when the person pressed Next (for Verify).
    #[must_use]
    pub fn level_setting(&self) -> Option<&LevelUpdate> {
        self.connected.level_setting()
    }

    /// Digital playback level Measure will use (dBFS).
    #[must_use]
    pub fn level_dbfs(&self) -> f64 {
        self.connected.level_dbfs()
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

    /// Mutably access the Export screen state.
    pub fn export_state_mut(&mut self) -> &mut ExportState {
        &mut self.export
    }

    /// The calibration line on the Connect screen, if a calibration is in use.
    #[must_use]
    pub fn calibration_line(&self) -> Option<String> {
        self.connected.calibration_line()
    }

    fn show_error(&mut self, msg: String, retry: Option<Retry>) {
        self.error_message = Some(msg);
        self.retry = retry;
        self.disconnect_error = false;
    }

    /// Repeat what failed (the error banner's "Try again").
    fn try_again(&mut self, ctx: &egui::Context) {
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

    /// The plain name of a device, by its technical id.
    fn label_of(&self, name: &str, input: bool) -> String {
        self.devices
            .iter()
            .find(|d| d.name == name && (if input { d.is_input } else { d.is_output }))
            .map_or_else(
                || flatfield_audio::device::plain_name(name, None, input),
                |d| d.plain_name(input),
            )
    }

    /// The connected measurement mic's model ("UMIK-2"), if one is selected.
    fn mic_model(&self) -> Option<String> {
        if !self.selected_input_is_umik() {
            return None;
        }
        let name = self.label_of(self.connected.input_name()?, true);
        Some(name.trim_end_matches(" measurement microphone").to_string())
    }

    /// One line under the device pickers saying why these were chosen and
    /// what is next.
    fn device_hint(&self) -> String {
        if self.devices_loading() && self.devices.is_empty() {
            return "Looking for your speakers and microphone…".to_string();
        }
        if let Some(msg) = self.connected.vanished_message() {
            return msg;
        }
        if let Some(problem) = self.stereo_output_problem() {
            return problem.to_string();
        }
        if self.connected.output_name().is_none() {
            return "Pick which speakers you're measuring.".to_string();
        }
        let Some(input) = self.connected.input_name() else {
            return "No microphone found. Plug in your UMIK — it will show up here by itself."
                .to_string();
        };
        let mic = self.label_of(input, true);
        if !self.selected_input_is_umik() {
            return format!(
                "Using the {mic}. For accurate results plug in a UMIK measurement microphone \
                 — it will show up here by itself."
            );
        }
        let model = mic.trim_end_matches(" measurement microphone");
        if self.connected.calibration().is_some() {
            format!("Found your {model} — calibration loaded. Next: Level.")
        } else {
            format!("Found your {model} — load its calibration file below.")
        }
    }

    /// What happened and what to do next, in plain words, for a failed
    /// Level or Measure run.
    fn plain_error(&self, err: &MeasureError) -> String {
        match err {
            MeasureError::Audio(AudioError::DeviceNotFound(name)) => {
                let is_mic = self.connected.input_name() == Some(name.as_str());
                let what = self.label_of(name, is_mic);
                if is_mic {
                    format!(
                        "The {what} isn't answering. Check it is plugged in and that no other \
                         app is recording from it, then press Try again."
                    )
                } else {
                    format!(
                        "The sound output \"{what}\" isn't answering. Check it is connected and \
                         that no other app has it to itself, then press Try again."
                    )
                }
            }
            #[cfg(target_os = "linux")]
            MeasureError::Audio(AudioError::SampleRateMismatch { requested, .. }) => format!(
                "The speakers and microphone need to support {requested} Hz. On PipeWire, run \
                 `pw-metadata -n settings 0 clock.force-rate {requested}` in a terminal, then \
                 press Try again. When you're done, run `pw-metadata -n settings 0 \
                 clock.force-rate 0` to undo it. If a device can't use {requested} Hz, choose another."
            ),
            // Already plain, with what to do; never measured.
            #[cfg(any(windows, target_os = "macos"))]
            MeasureError::Audio(AudioError::SampleRateMismatch { requested, .. }) => {
                let settings = if cfg!(windows) {
                    "Windows Sound settings"
                } else {
                    "Audio MIDI Setup"
                };
                format!(
                    "In {settings}, set both your speakers and microphone to {requested} Hz, then press Try again."
                )
            }
            MeasureError::Audio(AudioError::NotDirect(msg)) => msg.clone(),
            MeasureError::Audio(AudioError::Backend(msg)) => format!(
                "The sound device stopped working ({msg}). Press Try again. If it happens \
                 again, unplug the microphone, plug it back in and press Try again."
            ),
            other => format!("{} Press Try again.", other.plain_message()),
        }
    }

    /// Re-enumerate audio devices on a background thread (cpal/ALSA
    /// enumeration can take seconds; it must never block a frame), then
    /// auto-select default output and UMIK input when it finishes.
    pub fn refresh_devices(&mut self) {
        if self.pending_devices.is_some() {
            // Not lost: another enumeration runs once this one finishes.
            self.devices_refresh_again = true;
            return;
        }
        let backend = Arc::clone(&self.backend);
        let job = Worker::start(&self.repaint_ctx, move || backend.devices());
        self.pending_devices = Some(job);
    }

    fn poll_devices(&mut self) {
        let Some(res) = self.pending_devices.as_ref().and_then(Worker::audio_result) else {
            return;
        };
        self.pending_devices = None;
        match res {
            Ok(devs) => {
                let old_inputs: Vec<String> = self
                    .devices
                    .iter()
                    .filter(|d| d.is_input)
                    .map(|d| d.name.clone())
                    .collect();
                self.devices = devs;
                self.effects_note = self.backend.effects_note();
                let outcome = self.connected.reconcile(
                    &self.devices,
                    &old_inputs,
                    self.scenario(),
                    self.is_playing(),
                );
                if outcome.just_vanished {
                    if let Some(active) = &self.active_level {
                        active.stop.stop();
                    }
                    self.level_view = None;
                    self.safe_ceiling = None;
                    if let Some(msg) = outcome.vanished_message {
                        self.error_message = Some(msg);
                        self.retry = None;
                        self.disconnect_error = true;
                    }
                    if !self.opened_from_disk
                        && matches!(self.screen, Screen::Level | Screen::Measure)
                    {
                        self.screen = Screen::Connect;
                    }
                } else if outcome.reconnected && !outcome.any_vanished {
                    if self.disconnect_error {
                        self.error_message = None;
                        self.retry = None;
                        self.disconnect_error = false;
                    }
                } else if outcome.any_vanished && self.disconnect_error {
                    self.error_message = outcome.vanished_message;
                }
                if outcome.level_invalidated && !outcome.any_vanished {
                    self.clear_level_ui();
                }
                self.sync_cal_store();
                if outcome.input_changed && !self.opened_from_disk {
                    self.recalibrate_curves();
                }
            }
            // The sound server is there but its routes can't be checked:
            // nothing is listed or selected, so nothing can be measured.
            // The message is already plain, with what to do.
            Err(AudioError::NotDirect(msg)) => {
                self.devices.clear();
                self.connected.clear_all_devices();
                self.effects_note = None;
                self.show_error(msg, Some(Retry::Devices));
            }
            Err(err) => {
                self.show_error(
                    format!("Couldn't list the sound devices ({err}). Press Try again."),
                    Some(Retry::Devices),
                );
            }
        }
        if self.devices_refresh_again {
            self.devices_refresh_again = false;
            self.refresh_devices();
        }
    }

    /// Signal that USB audio devices changed (plugged in or unplugged).
    /// The next frame re-enumerates; the hotplug watcher sets the same flag,
    /// and tests inject the signal through here.
    pub fn notify_devices_changed(&self) {
        self.devices_changed.store(true, Ordering::SeqCst);
    }

    /// Act on a devices-changed signal: refresh now, and once more ~2 s
    /// later because PipeWire creates its nodes a moment after the ALSA
    /// card appears.
    fn poll_devices_changed(&mut self, ctx: &egui::Context) {
        if self.devices_changed.swap(false, Ordering::SeqCst) {
            self.devices_followup_at = Some(Instant::now() + Duration::from_secs(2));
            self.refresh_devices();
        }
        match self.devices_followup_at {
            Some(at) if Instant::now() >= at => {
                self.devices_followup_at = None;
                self.refresh_devices();
            }
            Some(_) => ctx.request_repaint_after(Duration::from_millis(250)),
            None => {}
        }
    }

    /// Clear transient Level UI state after a device/calibration change or invalidation.
    fn clear_level_ui(&mut self) {
        self.level_confirmed = false;
        self.level_view = None;
        self.safe_ceiling = None;
        self.noise_capture = None;
    }

    fn selected_output_max_channels(&self) -> usize {
        self.connected
            .output_name()
            .and_then(|name| self.devices.iter().find(|d| d.is_output && d.name == name))
            .map(|d| d.max_channels.max(1) as usize)
            .unwrap_or(2)
    }

    fn stereo_output_problem(&self) -> Option<&'static str> {
        (self.scenario() == Scenario::Stereo && self.selected_output_max_channels() < 2).then_some(
            "Stereo needs two channels. Choose a left and right speaker output on Connect.",
        )
    }

    fn level_bands(&self) -> Vec<f64> {
        // A pair of full-range speakers can play deep bass without a separate sub.
        let low = if self.scenario() == Scenario::Stereo {
            20.0
        } else {
            50.0
        };
        band_centers(low, 20_000.0)
    }

    fn selected_input_is_umik(&self) -> bool {
        self.connected
            .input_name()
            .and_then(|name| self.devices.iter().find(|d| d.is_input && d.name == name))
            .is_some_and(|d| d.is_measurement_mic)
    }

    fn selected_input_rate_text(&self) -> Option<String> {
        let name = self.connected.input_name()?;
        let dev = self.devices.iter().find(|d| d.is_input && d.name == name)?;
        dev.default_input_config.as_ref().map(|c| {
            format!(
                "{} · {} kHz",
                dev.plain_name(true),
                c.sample_rate as f64 / 1000.0
            )
        })
    }

    /// Whether the 90° calibration fits the scenario (mic pointing at the
    /// ceiling in rooms and cars; at the speaker for laptop and desk).
    fn wants_ninety_deg(&self) -> bool {
        matches!(
            self.kind,
            ScenarioKind::HomeTheater | ScenarioKind::Car | ScenarioKind::Van
        )
    }

    /// Load a stored calibration for the connected mic model when none is loaded yet.
    /// Never writes to `cal_store` — the store changes only when the person loads a
    /// file for the connected microphone.
    fn sync_cal_store(&mut self) {
        let model = self.mic_model();
        let (entries, err) = self.connected.load_stored_for_connected_mic(
            self.cal_store.as_ref(),
            model.as_deref(),
            self.wants_ninety_deg(),
        );
        self.stored_cals = entries;
        if let Some(msg) = err {
            self.error_message = Some(msg);
        }
    }

    /// Load a stored calibration and mark it used.
    fn use_stored(&mut self, entry: &StoredCal) {
        match self
            .connected
            .use_stored(entry, self.cal_store.as_ref(), self.wants_ninety_deg())
        {
            Ok(()) => {
                if !self.connected.has_valid_level() {
                    self.clear_level_ui();
                }
                if let (Some(store), Some(model)) = (&self.cal_store, self.mic_model()) {
                    self.stored_cals = store.find(&model);
                }
                if !self.opened_from_disk {
                    self.recalibrate_curves();
                }
            }
            Err(msg) => {
                self.error_message = Some(msg);
            }
        }
    }

    /// Load and parse a calibration file from raw bytes (used by drag-drop, picker, and tests).
    pub fn load_cal_bytes(&mut self, file_name: &str, bytes: &[u8]) {
        let model = self.mic_model();
        match self.connected.load_calibration(
            file_name,
            bytes,
            self.cal_store.as_ref(),
            model.as_deref(),
            self.wants_ninety_deg(),
        ) {
            Ok(warning) => {
                self.error_message = warning;
                self.clear_level_ui();
                if let (Some(store), Some(model)) = (&self.cal_store, model) {
                    self.stored_cals = store.find(&model);
                }
                if !self.opened_from_disk {
                    self.recalibrate_curves();
                }
            }
            Err(msg) => {
                self.error_message = Some(msg);
            }
        }
    }

    fn clear_calibration(&mut self) {
        self.connected.clear_calibration();
        self.clear_level_ui();
        if !self.opened_from_disk {
            self.recalibrate_curves();
        }
    }

    /// Re-apply the calibration to every kept curve and rebuild the overall view.
    fn recalibrate_curves(&mut self) {
        let cal = self.active_session_calibration().cloned();
        for m in self.spots.iter_mut().flatten() {
            for c in &mut m.curves {
                c.curve.apply_calibration(cal.as_ref());
            }
        }
        self.rebuild_overall();
    }

    fn rebuild_overall(&mut self) {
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

    /// The speakers measured at each spot ("Left", "Right"; one "Speaker"
    /// on a mono output).
    fn spot_channels(&self) -> Vec<SpotChannel> {
        match self.selected_output_max_channels() {
            1 => vec![SpotChannel {
                index: 0,
                label: "Speaker".into(),
            }],
            _ => vec![
                SpotChannel {
                    index: 0,
                    label: "Left".into(),
                },
                SpotChannel {
                    index: 1,
                    label: "Right".into(),
                },
            ],
        }
    }

    fn spot_labels(&self) -> Vec<String> {
        let ch = self.spot_channels();
        let mut l: Vec<String> = ch.iter().map(|c| c.label.clone()).collect();
        if ch.len() > 1 {
            l.push(TOGETHER_LABEL.to_string());
        }
        l
    }

    /// Measure the current spot: countdown, each speaker ×3, all together.
    /// Requires a [`ReadyToMeasure`] proof from [`Connected::ready_to_measure`].
    fn start_spot(&mut self, ctx: &egui::Context) {
        if self.is_playing() || self.needs_sub_answer() {
            return;
        }
        if let Some(problem) = self.stereo_output_problem() {
            self.show_error(problem.to_string(), None);
            return;
        }
        let ready = match self.connected.ready_to_measure() {
            Ok(r) => r,
            Err(why) => {
                let retry = matches!(why, NotReady::NoInput).then_some(Retry::Devices);
                self.show_error(why.plain_message(), retry);
                return;
            }
        };
        self.error_message = None;
        self.retry = None;
        self.disconnect_error = false;
        let stop = StopHandle::new();
        let preset = if self.kind == ScenarioKind::Stereo {
            SweepPreset::Room
        } else {
            SweepPreset::Laptop
        };
        let base = ready.measure_request(preset, stop.clone());
        let mut record = None;
        // This run's captures, kept apart until it finishes: only a finished run
        // replaces the spot's captures in the session, as a whole.
        let mut commit = None;
        if let Err(e) = self.ensure_autosave() {
            return self.show_error(save_error(&e), Some(Retry::Measure));
        }
        let failure = Arc::new(OnceLock::new());
        if let Some(autosave) = self.autosave.clone() {
            let failed = failure.clone();
            let spot_idx = self.current_spot + 1;
            let staged: Arc<Mutex<Vec<SessionCapture>>> = Arc::new(Mutex::new(Vec::new()));
            commit = Some((Arc::clone(&autosave), spot_idx, Arc::clone(&staged)));
            let auto_take = Arc::clone(&autosave);
            let staged_take = Arc::clone(&staged);
            let staged_verdicts = Arc::clone(&staged);
            let base_req = base.clone();
            let on_take: Arc<RecordTake> = Arc::new(
                move |label: &str,
                      played: &[usize],
                      take: usize,
                      res: &MeasureResult,
                      through: Option<flatfield_session::PlayedCorrection>| {
                    let fs = f64::from(res.output_sample_rate);
                    let eff = res.effective_level_dbfs;
                    let amp = dbfs_to_linear(eff);
                    let sweep = base_req.preset.params(fs, amp);
                    let mut ref_p = RefParams::default_at(fs);
                    ref_p.amplitude = amp;
                    let stim = StimulusParams::standard(
                        sweep,
                        ref_p,
                        base_req.tail_s,
                        eff,
                        base_req.ceiling_dbfs,
                    );
                    let mut entry = CaptureEntry::sweep(
                        spot_idx,
                        label,
                        played.to_vec(),
                        take,
                        res.input_sample_rate,
                        stim,
                    );
                    entry.played_through = through;
                    entry.output_sample_rate_hz = res.output_sample_rate;
                    entry.playback_start_sample = res.capture.playback_start;
                    entry.timing = Some(TimingObservation {
                        ref_arrivals_samples: None,
                        drift_ppm: Some(res.drift_ppm),
                        drift_corrected: res.drift_corrected,
                        latency_s: Some(res.latency_s),
                        arrival_s: Some(res.arrival_s),
                        snr_db: Some(res.snr_db),
                        peak_dbfs: Some(res.peak_dbfs),
                        clipping: res.clipping,
                    });
                    let mut q = SessionCapture::from_f64_samples(entry, &res.capture.samples);
                    let mut s = staged_take.lock().unwrap();
                    if let Err(e) = auto_take.lock().unwrap().stage_sweep(&mut q, s.is_empty()) {
                        failed.get_or_init(|| e);
                        base_req.stop.stop();
                        return;
                    }
                    s.push(q);
                },
            );
            let on_verdicts: Arc<RecordVerdicts> =
                Arc::new(move |label: &str, reports: &[TakeReport]| {
                    let Ok(mut g) = staged_verdicts.lock() else {
                        return;
                    };
                    // One take per round; a later round can change an earlier
                    // verdict, so sync the flag both ways (the last report wins).
                    for (i, rep) in reports.iter().enumerate() {
                        let take_num = i + 1;
                        let Some(cap) = g
                            .iter_mut()
                            .find(|c| c.entry.target_label == label && c.entry.take == take_num)
                        else {
                            continue;
                        };
                        let (spoiled, reason) = match rep.verdict {
                            Verdict::Spoiled { excess_db } => (
                                true,
                                Some(format!("noise {excess_db:.0} dB above the other sweeps")),
                            ),
                            Verdict::Kept => (false, None),
                        };
                        cap.entry.spoiled = spoiled;
                        cap.entry.spoiled_reason = reason;
                    }
                });
            record = Some((on_take, on_verdicts));
        }

        self.spot_status = Some(SpotStatus::new(&self.spot_labels(), 1, self.countdown_s));
        let run_cal = ready.calibration().cloned();
        let req = LoopRequest {
            base,
            channels: self.spot_channels(),
            countdown_s: self.countdown_s,
            spot: self.current_spot,
            spots: self.spots.clone(),
            weights: self.spot_weights.clone(),
            decisions: self.review.decisions().clone(),
            cal: run_cal.clone(),
            record,
            reading: Some(ready.reading().clone()),
            ceiling: self.safe_ceiling.clone(),
            room_free: self.kind == ScenarioKind::Laptop,
            close_mic: self.close_mic.clone(),
        };
        let view = self.loop_view(self.current_spot);
        if let Ok(mut v) = view.lock() {
            *v = LoopView::default();
        }
        let backend = Arc::clone(&self.backend);
        let ctx_clone = ctx.clone();
        let (tx, rx) = channel();
        let view_tx = Arc::clone(&view);
        // How loud a try may be if the spot is not heard. Once a spot has been measured,
        // its level is the loudest proven here. The first may go up by what the digital
        // headroom and the ear limit leave on every band.
        let from = req.base.level_dbfs;
        let max = if self.spots.iter().all(Option::is_none) && self.safe_ceiling.is_none() {
            let (room, _) = crate::safe_level::pre_ceiling(req.reading.as_ref(), &req.base);
            from + room.into_iter().fold(f64::INFINITY, f64::min).max(0.0)
        } else {
            from
        };
        let louder = Louder::default();
        let louder_tx = Arc::clone(&louder);
        let failed = failure.clone();
        let outcome = Worker::start(ctx, move || {
            let mut req = req;
            let reading = req.reading.clone();
            let stop = req.base.stop.clone();
            let res = louder_until_heard(from, max, &stop, &louder_tx, |level| {
                if level > req.base.level_dbfs {
                    req.countdown_s = 0.0;
                }
                req.base.level_dbfs = level;
                if let Some((_, _, staged)) = &commit {
                    staged.lock().unwrap().clear();
                }
                // The Level step read the room at the first level: as much louder now.
                req.reading = reading.clone().map(|mut r| {
                    for band in &mut r.bands {
                        band.1 += level - from;
                    }
                    r
                });
                crate::measure_loop::run_spot(&*backend, &req, &view_tx, &tx, &ctx_clone)
            });
            if res.is_ok()
                && failed.get().is_none()
                && let Some((auto, spot_idx, staged)) = commit
            {
                let v = view_tx.lock().unwrap();
                let mut caps = staged.lock().map(|mut s| std::mem::take(&mut *s));
                // Each speaker's model adjustment goes with its last sweep.
                if let (Ok(caps), Ok(m)) = (&mut caps, &res) {
                    caps.retain(|c| c.entry.take <= v.rounds);
                    for sc in m.curves.iter().filter(|c| !c.curve.adjust_db.is_empty()) {
                        if let Some(c) = caps
                            .iter_mut()
                            .rev()
                            .find(|c| c.entry.target_label == sc.label && !c.entry.spoiled)
                        {
                            c.entry.model_adjust_db = Some(sc.curve.adjust_db.clone());
                        }
                    }
                }
                if let (Ok(caps), Ok(mut g)) = (caps, auto.lock()) {
                    let mut d = req.decisions;
                    if !v.proven.is_empty() {
                        d.set_proven(&v.proven, false);
                    }
                    let error = crate::measure_loop::session_error_db(&v);
                    drop(v);
                    let save = || g.complete_spot(spot_idx, caps, serde_json::to_value(d)?, error);
                    if let Err(e) = save() {
                        failed.get_or_init(|| e);
                    }
                }
            }
            res
        });
        self.spot_run = Some(SpotRun {
            spot: self.current_spot,
            close: None,
            cal: run_cal,
            stop,
            events: rx,
            outcome,
            save_error: failure,
            louder,
        });
        ctx.request_repaint();
    }

    /// The next speaker whose bass Measure asks to measure up close: a laptop, every spot
    /// measured, some spot's bass too quiet to measure at the ears, and that speaker not
    /// measured up close yet (owner 2026-12-05).
    #[must_use]
    pub fn close_mic_next(&self) -> Option<String> {
        if self.kind != ScenarioKind::Laptop
            || self.review.decisions().close_mic_skipped
            || self.spots.iter().any(Option::is_none)
            || !crate::spots::bass_too_quiet(&self.spots)
        {
            return None;
        }
        self.spot_channels()
            .into_iter()
            .map(|c| c.label)
            .find(|l| !self.close_mic.iter().any(|c| &c.label == l))
    }

    /// Each speaker's close-mic bass curve measured so far.
    #[must_use]
    pub fn close_mic_curves(&self) -> &[SpeakerCurve] {
        &self.close_mic
    }

    /// One short bass sweep ([`SweepPreset::CloseMic`]) of the next speaker with the mic
    /// about 2 cm in front of it ([`Self::close_mic_next`]). Its level check plays
    /// [`CLOSE_MIC_QUIETER_DB`] under the spots' level, and the sweep then plays at the
    /// level that check calls for ([`measure_close_mic`]; never clip: owner 2026-12-02).
    fn start_close_mic(&mut self, ctx: &egui::Context) {
        if self.is_playing() {
            return;
        }
        let Some(label) = self.close_mic_next() else {
            return;
        };
        if let Some(problem) = self.stereo_output_problem() {
            self.show_error(problem.to_string(), None);
            return;
        }
        let ready = match self.connected.ready_to_measure() {
            Ok(r) => r,
            Err(why) => {
                self.show_error(why.plain_message(), None);
                return;
            }
        };
        let Some(ch) = self.spot_channels().into_iter().find(|c| c.label == label) else {
            return;
        };
        self.error_message = None;
        self.retry = None;
        self.disconnect_error = false;
        let stop = StopHandle::new();
        let base = ready.close_mic_request(CLOSE_MIC_QUIETER_DB, stop.clone());
        let cal = ready.calibration().cloned();
        let run_cal = cal.clone();
        if let Err(e) = self.ensure_autosave() {
            return self.show_error(save_error(&e), Some(Retry::CloseMic));
        }
        let autosave = self.autosave.clone();
        let failure = Arc::new(OnceLock::new());
        let failed = failure.clone();
        let countdown = self.countdown_s;
        let plain = ready.digital_dbfs();
        self.spot_status = Some(SpotStatus::new(std::slice::from_ref(&label), 1, countdown));
        let ears: Vec<crate::plot::MeasuredCurve> = self
            .spots
            .iter()
            .flatten()
            .filter_map(|m| {
                m.curves
                    .iter()
                    .find(|c| c.label == label)
                    .map(|c| c.curve.clone())
            })
            .collect();
        let backend = Arc::clone(&self.backend);
        let (tx, rx) = channel();
        let who = label.clone();
        let louder = Louder::default();
        let louder_tx = Arc::clone(&louder);
        let outcome = Worker::start(ctx, move || {
            // Not heard: the level check starts louder, up to the spots' plain level.
            let mut countdown = countdown;
            louder_until_heard(base.level_dbfs, plain, &base.stop, &louder_tx, |level| {
                let mut quiet = base.clone();
                quiet.level_dbfs = level;
                let wait = std::mem::take(&mut countdown);
                measure_close_mic(&*backend, quiet, plain, &ch, wait, &tx)
            })
            .and_then(|(m, r)| {
                let ear_refs: Vec<&crate::plot::MeasuredCurve> = ears.iter().collect();
                let f1 = base.preset.params(f64::from(r.output_sample_rate), 1.0).f1;
                let close_curve = crate::plot::MeasuredCurve::from_ir_band(
                    &r.ir,
                    cal.as_ref(),
                    f1.max(crate::plot::NEARFIELD_F1_HZ),
                );
                if !crate::spots::close_mic_agrees(&ear_refs, &close_curve) {
                    return Err(MeasureError::WrongSpeaker {
                        expected: who.clone(),
                    });
                }
                if let Some(auto) = &autosave
                    && let Ok(mut g) = auto.lock()
                {
                    let q = close_mic_entry(&base, &who, &r);
                    if let Err(e) = g.record_capture(q.entry, &q.samples) {
                        failed.get_or_init(|| e);
                    }
                }
                Ok(SpotMeasurement::from_result(&m, cal.as_ref()))
            })
        });
        self.spot_run = Some(SpotRun {
            spot: self.current_spot,
            close: Some(label),
            cal: run_cal,
            stop,
            events: rx,
            outcome,
            save_error: failure,
            louder,
        });
        ctx.request_repaint();
    }

    /// Spot `i`'s loop view (created on first use).
    fn loop_view(&mut self, i: usize) -> Arc<Mutex<LoopView>> {
        while self.loop_views.len() <= i {
            self.loop_views
                .push(Arc::new(Mutex::new(LoopView::default())));
        }
        Arc::clone(&self.loop_views[i])
    }

    /// Where the Measure screen's charts were drawn last frame (tests).
    #[must_use]
    pub fn measure_charts_rect(&self) -> Option<Rect> {
        self.charts_rect
    }

    /// What the page under the header covered last frame, margins included: wider
    /// than the window when something on it does not fit (tests).
    #[must_use]
    pub fn page_content_rect(&self) -> Option<Rect> {
        self.page_rect
    }

    /// The loop view of spot `i`, if it was measured in this run of the app.
    #[must_use]
    pub fn loop_view_of(&self, i: usize) -> Option<LoopView> {
        self.loop_views.get(i)?.lock().ok().map(|v| v.clone())
    }

    fn poll_spot(&mut self, ctx: &egui::Context) {
        let Some(run) = &self.spot_run else {
            return;
        };
        if let Some(status) = &mut self.spot_status {
            for e in run.events.try_iter() {
                status.apply(&e);
            }
        }
        // Stopped during the countdown: nothing is playing, so the spot ends
        // now even if the worker is still setting up. The worker checks its
        // stop before each sound and returns; a sweep caught starting at that
        // instant hears the stop and fades out at once (SPEC §11).
        let silent_stop = run.stop.is_stopped()
            && self
                .spot_status
                .as_ref()
                .is_some_and(|s| s.countdown_s.is_some());
        let finished = if silent_stop {
            Some(Err(MeasureError::Stopped))
        } else {
            run.outcome.audio_result()
        };
        let Some(res) = finished else {
            ctx.request_repaint_after(Duration::from_millis(30));
            return;
        };
        let spot = run.spot;
        let close = run.close.clone();
        let cal = run.cal.clone();
        if let Some(e) = run.save_error.get() {
            let message = save_error(e);
            self.spot_run = None;
            self.show_kept(spot);
            let retry = close.map_or(Retry::Measure, |_| Retry::CloseMic);
            return self.show_error(message, Some(retry));
        }
        // A spot only heard louder: that is the measuring level from here on.
        if res.is_ok()
            && close.is_none()
            && let Some(level) = run.louder.lock().ok().and_then(|l| *l)
        {
            self.connected.set_checked_level_dbfs(level);
        }
        self.spot_run = None;
        if let (Some(label), Ok(m)) = (&close, &res) {
            // A close-mic sweep: that speaker's bass, joined onto every spot's curves.
            self.error_message = None;
            if let Some(c) = m.curves.iter().find(|c| &c.label == label) {
                self.close_mic.retain(|x| &x.label != label);
                self.close_mic.push(c.clone());
            }
            if let Some(s) = &mut self.spot_status {
                s.headline = format!("{} speaker measured up close", speaker_word(label));
            }
            for slot in &mut self.spots {
                *slot = slot
                    .take()
                    .map(|m| m.for_scenario(self.kind, &self.close_mic, cal.as_ref()));
            }
            self.review.notify_measurements_changed();
            self.rebuild_overall();
            return;
        }
        match res {
            Ok(m) => {
                self.error_message = None;
                if let Some(s) = &mut self.spot_status {
                    s.headline = format!("Spot {} measured", spot + 1);
                    s.targets.clone_from(&m.targets);
                }
                self.spots[spot] = Some(m.for_scenario(self.kind, &self.close_mic, cal.as_ref()));
                if self.opened_from_disk {
                    self.session_calibration = Some(match cal {
                        Some(c) => SessionCalibration::Calibrated(c),
                        None => SessionCalibration::Uncalibrated,
                    });
                }
                // The safe ceiling the first spot probed holds for every later spot.
                if let Ok(v) = self.loop_view(spot).lock()
                    && !v.ceiling.is_empty()
                {
                    self.safe_ceiling = Some(v.ceiling.clone());
                }
                // The boost limits this spot measured: Review solves with them.
                let proven = self
                    .loop_view(spot)
                    .lock()
                    .map(|v| v.proven.clone())
                    .unwrap_or_default();
                if !proven.is_empty() {
                    let mut d = self.review.decisions().clone();
                    d.set_proven(&proven, false);
                    self.review.set_decisions(d);
                }
                self.rebuild_overall();
                if let (Some(path), Some(auto)) = (&self.active_session_path, &self.autosave)
                    && let Ok(g) = auto.lock()
                {
                    self.record_recent(path, g.session());
                }
            }
            Err(MeasureError::Stopped) => {
                self.show_kept(spot);
                self.error_message = Some("Measurement stopped.".to_string());
                if let Some(s) = &mut self.spot_status {
                    s.headline = "Stopped".to_string();
                    s.countdown_s = None;
                }
            }
            Err(err @ MeasureError::VolumeChanged(_)) => {
                // The volume changed since Level: its check no longer holds.
                self.show_kept(spot);
                self.connected.clear_level();
                self.level_confirmed = false;
                self.level_view = None;
                self.level_note = None;
                self.safe_ceiling = None;
                self.spot_status = None;
                self.screen = Screen::Level;
                self.show_error(err.plain_message(), None);
            }
            Err(err) => {
                self.show_kept(spot);
                let msg = if not_heard(&err) {
                    NOT_HEARD.to_string()
                } else {
                    self.plain_error(&err)
                };
                let retry = if close.is_some() {
                    Retry::CloseMic
                } else {
                    Retry::Measure
                };
                self.show_error(msg, Some(retry));
                self.spot_status = None;
            }
        }
    }

    /// After a run that did not finish, spot `i`'s charts show what is kept: its
    /// earlier measurement, or nothing.
    fn show_kept(&mut self, i: usize) {
        let kept = self.spots[i]
            .as_ref()
            .map(crate::measure_loop::view_of_measured)
            .unwrap_or_default();
        if let Ok(mut v) = self.loop_view(i).lock() {
            *v = kept;
        }
    }

    /// Show spot `i` on the Measure screen (as clicking its dot does).
    pub fn select_spot(&mut self, i: usize) {
        self.go_spot(i);
    }

    /// Show spot `i` on the Measure screen.
    fn go_spot(&mut self, i: usize) {
        if self.is_measuring() || i >= self.spots.len() {
            return;
        }
        self.current_spot = i;
        self.spot_status = None;
        self.error_message = None;
    }

    /// The first spot after the current one (wrapping) not measured yet.
    fn next_unmeasured(&self) -> Option<usize> {
        let n = self.spots.len();
        (1..=n)
            .map(|k| (self.current_spot + k) % n)
            .find(|&i| self.spots[i].is_none())
    }

    fn trigger_stop(&self) {
        if let Some(run) = &self.spot_run {
            run.stop.stop();
        }
        if let Some(active) = &self.active_level {
            active.stop.stop();
        }
    }

    fn start_level(&mut self, ctx: &egui::Context) {
        if self.is_playing() {
            return;
        }
        if let Some(problem) = self.stereo_output_problem() {
            self.show_error(problem.to_string(), None);
            return;
        }
        if let Some(mic) = self.connected.input_name().map(str::to_owned) {
            let checked = self.backend.checks_mic_volume(&mic);
            self.connected.set_mic_volume_checked(checked);
        }
        let ready = match self.connected.ready_for_level() {
            Ok(r) => r,
            Err(why) => {
                let retry = matches!(why, NotReady::NoInput).then_some(Retry::Devices);
                self.show_error(why.plain_message(), retry);
                return;
            }
        };
        self.error_message = None;
        self.retry = None;
        self.disconnect_error = false;
        self.level_note = None;
        self.level_view = None;
        self.connected.clear_level();
        self.level_confirmed = false;
        self.safe_ceiling = None;

        // Match the measured pair even on interfaces with extra outputs.
        let req = ready.level_request(
            self.level_bands(),
            self.spot_channels().iter().map(|ch| ch.index).collect(),
        );
        let stop = req.stop.clone();
        let latest = Arc::new(Mutex::new(None));
        let tx = Arc::clone(&latest);
        let backend = Arc::clone(&self.backend);
        let ctx_clone = ctx.clone();
        let done = Worker::start(ctx, move || {
            run_level(&*backend, req, &mut |u| {
                if let Ok(mut g) = tx.lock() {
                    *g = Some(u.clone());
                }
                ctx_clone.request_repaint();
            })
        });
        self.active_level = Some(ActiveLevel {
            stop,
            latest,
            done,
            continue_after: false,
        });
        ctx.request_repaint();
    }

    /// Whether the Level step has a valid reading (or existing checked level) to
    /// move on to Measure.
    fn can_continue_from_level(&self) -> bool {
        self.stereo_output_problem().is_none()
            && self.connected.ready_for_level().is_ok()
            && (self.level_view.as_ref().is_some_and(level_reading_valid)
                || self.connected.has_valid_level())
    }

    /// Note the validated level setting and move on to Measure at the same digital
    /// level. Refuses unless the live reading (or an existing checked level for the
    /// same devices) is valid.
    fn continue_to_measure(&mut self) {
        if !self.can_continue_from_level() {
            return;
        }
        if let Some(active) = &mut self.active_level {
            if self.level_view.as_ref().is_some_and(level_reading_valid) {
                active.continue_after = true;
                active.stop.stop();
            }
            return;
        }
        if let Some(view) = self.level_view.clone()
            && level_reading_valid(&view)
        {
            if self.connected.record_level(view).is_ok() {
                self.safe_ceiling = None;
                self.level_confirmed = true;
                self.screen = Screen::Measure;
            }
        } else if self.connected.has_valid_level() {
            self.level_confirmed = true;
            self.screen = Screen::Measure;
        }
    }

    fn poll_level(&mut self, ctx: &egui::Context) {
        let Some(active) = &self.active_level else {
            return;
        };
        let latest = active.latest.lock().ok().and_then(|mut g| g.take());
        let done = active.done.audio_result();
        let continue_after = active.continue_after;
        if let Some(u) = latest {
            self.level_view = Some(u);
        }
        let Some(res) = done else {
            ctx.request_repaint_after(Duration::from_millis(100));
            return;
        };
        self.active_level = None;
        match res {
            Ok(out) => {
                // Kept so the first spot's autosave includes the raw
                // room-silence recording (SPEC §5.5).
                self.noise_capture = Some(out.noise_capture);
                self.level_view = Some(out.last.clone());
                let ended = out.last.ended;
                if continue_after && self.connected.record_level(out.last).is_ok() {
                    self.safe_ceiling = None;
                    self.level_confirmed = true;
                    self.screen = Screen::Measure;
                } else if let Some(why) = ended {
                    self.level_note = Some(level_end_text(why));
                } else if out.stopped {
                    self.level_note = Some("Test sound stopped.".to_string());
                }
            }
            Err(err) => {
                let msg = self.plain_error(&MeasureError::from(err));
                self.show_error(msg, Some(Retry::Level));
            }
        }
    }

    /// The session keeps Review's number ([`crate::review::SolvedReview::session_miss`])
    /// for the session list, whenever Review's solve changes it.
    fn note_error_db(&mut self) {
        let Some(e) = self.review.solved().map(|s| s.session_miss().1) else {
            return;
        };
        if self.error_db_noted.is_some_and(|n| (n - e).abs() < 1e-9) || self.is_measuring() {
            return;
        }
        self.error_db_noted = Some(e);
        if let Some(auto) = self.autosave.clone()
            && let Ok(mut g) = auto.lock()
            && let Err(err) = g.update_manifest(|m| m.error_db = Some(e))
        {
            return self.show_error(save_error(&err), Some(Retry::Save));
        }
        if let (Some(path), Some(auto)) = (&self.active_session_path, &self.autosave)
            && let Ok(g) = auto.lock()
        {
            self.record_recent(path, g.session());
        }
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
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
        self.review.poll(ctx, &self.spots, &self.spot_weights, cal);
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
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        let Some(file) = dropped.into_iter().next() else {
            return;
        };
        let path = file.path();
        // A dropped session file opens it; anything else is a calibration file.
        #[cfg(not(target_arch = "wasm32"))]
        if path.extension().is_some_and(|e| e == "flatfield") {
            self.begin_open_session(path);
            return;
        }
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("calibration.txt")
            .to_string();

        #[cfg(not(target_arch = "wasm32"))]
        match file.bytes() {
            Ok(bytes) => self.load_cal_bytes(&file_name, &bytes),
            Err(err) => {
                self.error_message = Some(format!("Couldn't read {file_name}: {err}"));
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = (path, file_name);
    }

    fn open_cal_picker(&mut self, ctx: &egui::Context) {
        if self.pending_file_pick.is_some() {
            return;
        }
        let fut: FilePickFuture = Box::pin(async move {
            let handle = rfd::AsyncFileDialog::new()
                .add_filter("Calibration file", &["txt", "cal"])
                .pick_file()
                .await?;
            let name = handle.file_name();
            let bytes = handle.read().await;
            Some((name, bytes))
        });
        self.pending_file_pick = Some(fut);
        ctx.request_repaint();
    }

    /// Measuring is finished with nothing playing, every spot measured and no
    /// close-mic sweep still asked for.
    fn is_measured(&self) -> bool {
        self.has_active_session
            && !self.is_measuring()
            && ((self.opened_from_disk && self.autosave.is_none())
                || (self.spots.iter().all(Option::is_some) && self.close_mic_next().is_none()))
    }

    /// Whether a step in the left rail is unlocked and clickable.
    #[must_use]
    pub fn step_unlocked(&self, s: Screen) -> bool {
        if s == Screen::Home {
            return true;
        }
        if !self.has_active_session {
            return false;
        }
        match s {
            Screen::Home => true,
            Screen::Scenario => true,
            Screen::Connect => self.opened_from_disk || self.scenario_confirmed,
            Screen::Level => {
                self.opened_from_disk
                    || (self.connect_confirmed
                        && self.connected.ready_for_level().is_ok()
                        && self.stereo_output_problem().is_none())
            }
            Screen::Measure => {
                self.opened_from_disk
                    || (self.level_confirmed
                        && self.connected.ready_to_measure().is_ok()
                        && self.stereo_output_problem().is_none())
            }
            Screen::Review => self.opened_from_disk || self.is_measured(),
            Screen::Export => {
                self.export_unlocked
                    || (self.opened_from_disk && self.autosave.is_none())
                    || (self.step_unlocked(Screen::Review) && self.review.solved().is_some())
            }
        }
    }

    /// Whether a step shows its rail checkmark: only once it is finished.
    #[must_use]
    pub fn step_ticked(&self, s: Screen) -> bool {
        if !self.has_active_session {
            return false;
        }
        // Review works from the first spot on, but is never ticked before measuring finishes.
        let measured = self.is_measured();
        // A session opened from disk already went through the measurement
        // steps (SPEC §4); a resumed unfinished one still has to finish
        // Measure before it counts as done.
        if self.opened_from_disk {
            return match s {
                Screen::Home => false,
                Screen::Review => measured && self.review.solved().is_some(),
                Screen::Export => self.export.has_saved(),
                Screen::Measure => measured,
                Screen::Scenario | Screen::Connect | Screen::Level => true,
            };
        }
        match s {
            Screen::Home => false,
            Screen::Scenario => self.scenario_confirmed,
            Screen::Connect => {
                self.connect_confirmed
                    && self.connected.ready_for_level().is_ok()
                    && self.stereo_output_problem().is_none()
                    && (self.connected.calibration().is_some() || !self.selected_input_is_umik())
            }
            Screen::Level => self.level_confirmed && self.connected.has_valid_level(),
            Screen::Measure => measured,
            Screen::Review => measured && self.review.solved().is_some(),
            Screen::Export => self.export.has_saved(),
        }
    }

    /// The bottom bar's primary button: label, enabled, action.
    fn primary(&self) -> Option<(String, bool, Action)> {
        let next = |s: Screen| format!("Next: {}", s.label());
        match self.screen {
            // Home's one primary action is its own "New measurement" button.
            Screen::Home => None,
            Screen::Scenario => Some((
                next(Screen::Connect),
                // A saved measurement is never made to answer just to look around.
                self.opened_from_disk
                    || (self.scenario() != Scenario::HomeTheater && !self.needs_sub_answer()),
                Action::Advance(Screen::Connect),
            )),
            Screen::Connect => Some((
                next(Screen::Level),
                self.connected.ready_for_level().is_ok() && self.stereo_output_problem().is_none(),
                Action::Advance(Screen::Level),
            )),
            Screen::Level => Some((
                next(Screen::Measure),
                self.can_continue_from_level(),
                Action::LevelNext,
            )),
            Screen::Measure => {
                if self.is_measuring() {
                    return Some(("Measuring…".to_string(), false, Action::MeasureSpot));
                }
                let can_sweep = self.connected.ready_to_measure().is_ok()
                    && self.stereo_output_problem().is_none();
                if self.spots[self.current_spot].is_none() {
                    let ok = can_sweep && !self.needs_sub_answer();
                    return Some((
                        format!("Measure spot {}", self.current_spot + 1),
                        ok,
                        Action::MeasureSpot,
                    ));
                }
                Some(match (self.next_unmeasured(), self.close_mic_next()) {
                    (Some(i), _) => ("Next spot".to_string(), true, Action::GoSpot(i)),
                    (None, Some(label)) => (
                        format!(
                            "Measure {} speaker up close",
                            speaker_word(&label).to_lowercase()
                        ),
                        can_sweep,
                        Action::CloseMic,
                    ),
                    (None, None) => (next(Screen::Review), true, Action::Go(Screen::Review)),
                })
            }
            Screen::Review => Some((
                next(Screen::Export),
                self.measured_spots() > 0 && self.step_unlocked(Screen::Export),
                Action::Advance(Screen::Export),
            )),
            Screen::Export => None,
        }
    }

    fn run_action(&mut self, a: Action, ctx: &egui::Context) {
        match a {
            Action::Go(s) => self.set_screen(s),
            Action::Advance(s) => self.advance_screen(s),
            Action::LevelNext => self.continue_to_measure(),
            Action::MeasureSpot => self.start_spot(ctx),
            Action::GoSpot(i) => self.go_spot(i),
            Action::ShowSpot(i) => {
                self.set_screen(Screen::Measure);
                self.go_spot(i);
            }
            Action::RemeasureSpot(i) => {
                self.go_spot(i);
                self.start_spot(ctx);
            }
            Action::CloseMic => self.start_close_mic(ctx),
        }
        // The bar and rail were drawn before this click: draw the frame again
        // so everything shows the new state in this same frame.
        ctx.request_discard("bottom bar action");
    }

    fn draw_rail(&mut self, ui: &mut egui::Ui, tokens: &Tokens, window_width: f32) {
        let collapsed = window_width < RAIL_COLLAPSE_BREAKPOINT;
        let width = if collapsed {
            RAIL_COLLAPSED_WIDTH
        } else {
            RAIL_WIDTH
        };

        egui::Panel::left("step_rail")
            .default_size(width)
            .size_range(width..=width)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                Frame::new()
                    .fill(tokens.surface_rail)
                    .inner_margin(Margin::symmetric(if collapsed { 12 } else { 20 }, 20))
                    .stroke(Stroke::NONE),
            )
            .show(ui, |ui| {
                // Right 1 px hairline divider.
                let panel_rect = ui
                    .max_rect()
                    .expand2(vec2(if collapsed { 12.0 } else { 20.0 }, 20.0));
                ui.painter().line_segment(
                    [panel_rect.right_top(), panel_rect.right_bottom()],
                    Stroke::new(1.0, tokens.border),
                );

                // Brand row.
                ui.horizontal(|ui| {
                    paint_brand_mark(ui, 24.0, tokens.text, tokens.accent);
                    if !collapsed {
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new("Flatfield")
                                .text_style(heading_style())
                                .color(tokens.text),
                        );
                    }
                });
                ui.add_space(20.0);

                for target in Screen::ALL {
                    let label = target.label();
                    let active = target == self.screen;
                    let unlocked = self.step_unlocked(target);
                    let locked = !unlocked;
                    let completed = self.step_ticked(target);
                    let text_color = if locked {
                        tokens.text_muted.gamma_multiply(0.55)
                    } else {
                        tokens.text
                    };

                    // The whole row is the click target, registered up front so
                    // the very first click lands (no one-frame sense delay).
                    // Locked steps use hover-only sense so clicking them does nothing.
                    let row_h = 40.0;
                    let row_w = ui.available_width();
                    let busy = self.is_measuring() || self.is_opening();
                    let clickable = !busy && unlocked;
                    let sense = if clickable {
                        egui::Sense::click()
                    } else {
                        egui::Sense::hover()
                    };
                    let (rect, resp) = ui.allocate_exact_size(vec2(row_w, row_h), sense);
                    if collapsed {
                        // Expanded rows are named by their visible label.
                        resp.widget_info(|| {
                            egui::WidgetInfo::labeled(egui::Role::Button, clickable, label)
                        });
                    }
                    let fill = if active {
                        tokens.accent_tint
                    } else if resp.hovered() && clickable {
                        tokens.border.gamma_multiply(0.25)
                    } else {
                        Color32::TRANSPARENT
                    };
                    ui.painter().rect(
                        rect,
                        CornerRadius::same(RADIUS_CARD),
                        fill,
                        if active {
                            Stroke::new(1.0, tokens.accent)
                        } else {
                            Stroke::NONE
                        },
                        egui::StrokeKind::Inside,
                    );
                    let pad_x = if collapsed { 8.0 } else { 12.0 };
                    let inner = egui::Rect::from_min_max(
                        rect.min + vec2(pad_x, 0.0),
                        rect.max - vec2(pad_x, 0.0),
                    );
                    ui.scope_builder(
                        egui::UiBuilder::new()
                            .max_rect(inner)
                            .layout(Layout::left_to_right(Align::Center)),
                        |ui| {
                            if target == Screen::Home {
                                paint_home_indicator(ui, 18.0, active, tokens);
                            } else {
                                paint_step_indicator(ui, 18.0, active, completed, locked, tokens);
                            }
                            if !collapsed {
                                ui.add_space(4.0);
                                ui.label(RichText::new(label).color(text_color));
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let note = match target {
                                        Screen::Measure if self.step_unlocked(Screen::Measure) => {
                                            self.spot_wording()
                                        }
                                        _ => String::new(),
                                    };
                                    if !note.is_empty() {
                                        ui.label(
                                            RichText::new(note)
                                                .text_style(TextStyle::Small)
                                                .color(tokens.text_muted),
                                        );
                                    }
                                });
                            }
                        },
                    );

                    if clickable && resp.clicked() {
                        self.set_screen(target);
                        ui.ctx().request_discard("rail click");
                    }
                    ui.add_space(4.0);
                }

                // Bottom footer: theme toggle + fake-audio badge.
                ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
                    let toggle_label = if tokens.dark_mode {
                        "Light mode"
                    } else {
                        "Dark mode"
                    };
                    let btn_size = vec2(
                        if collapsed {
                            40.0
                        } else {
                            ui.available_width()
                        },
                        32.0,
                    );
                    let resp = ui.allocate_response(btn_size, egui::Sense::click());
                    resp.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::Role::Button, true, toggle_label)
                    });
                    let fill = if resp.hovered() {
                        tokens.border.gamma_multiply(0.35)
                    } else {
                        tokens.surface_input
                    };
                    let painter = ui.painter();
                    painter.rect(
                        resp.rect,
                        CornerRadius::same(RADIUS_CARD),
                        fill,
                        Stroke::new(1.0, tokens.border),
                        egui::StrokeKind::Inside,
                    );
                    let icon_center = if collapsed {
                        resp.rect.center()
                    } else {
                        resp.rect.left_center() + vec2(18.0, 0.0)
                    };
                    paint_theme_glyph(
                        painter,
                        icon_center,
                        16.0,
                        tokens.dark_mode,
                        tokens.text_muted,
                    );
                    if !collapsed {
                        painter.text(
                            resp.rect.left_center() + vec2(36.0, 0.0),
                            egui::Align2::LEFT_CENTER,
                            toggle_label,
                            egui::FontId::proportional(13.0),
                            tokens.text,
                        );
                    }
                    if resp.clicked() {
                        self.theme_mode = if tokens.dark_mode {
                            ThemeMode::Light
                        } else {
                            ThemeMode::Dark
                        };
                    }
                    if collapsed {
                        resp.on_hover_text(toggle_label);
                    }

                    if self.is_fake_audio && !collapsed {
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            paint_status_dot(ui, 6.0, tokens.accent_text);
                            ui.label(
                                RichText::new("Simulated audio")
                                    .text_style(TextStyle::Small)
                                    .color(tokens.text_muted),
                            );
                        });
                    }
                });
            });
    }

    fn draw_header(&self, ui: &mut egui::Ui, tokens: &Tokens, compact: bool) {
        let (title, subtitle) = match self.screen {
            Screen::Home => (
                "Home",
                "Start a new measurement, or open one you measured before.".to_string(),
            ),
            Screen::Scenario => (
                "What are you tuning?",
                "Pick the speakers you want to sound right.".to_string(),
            ),
            Screen::Connect => (
                "Connect",
                "Plug in your measurement mic. Flatfield picks the speakers and mic for you."
                    .to_string(),
            ),
            Screen::Level => (
                "Set the volume",
                "Turn your own volume control while the test sound plays. The app never changes it."
                    .to_string(),
            ),
            Screen::Measure => (
                "Measure",
                format!(
                    "Flatfield plays a sweep from each speaker at {} spots and listens through \
                     the mic.",
                    self.spots.len()
                ),
            ),
            Screen::Review => (
                "Review",
                "How your speakers sound across your listening spots, and how the correction fixes them."
                    .to_string(),
            ),
            Screen::Export => (
                "Export",
                "Save correction files and step-by-step setup instructions for your sound app."
                    .to_string(),
            ),
        };
        // On a narrow window "Stop sound" sits on the title's line, outside the
        // layout, so it neither covers the words below nor changes the page's size.
        let narrow = ui.ctx().input(|i| i.viewport_rect().width()) < 700.0;
        let playing = self.is_playing();
        let right = ui.available_rect_before_wrap().right();
        let title_rect = ui
            .horizontal(|ui| {
                let title_rect = ui
                    .vertical(|ui| {
                        let heading =
                            egui::Label::new(RichText::new(title).heading().color(tokens.text));
                        let title = if playing && narrow {
                            // A long title is cut short rather than covered.
                            ui.scope(|ui| {
                                ui.set_max_width(
                                    ui.available_width() - STOP_SOUND_NARROW.x - SPACE_SM,
                                );
                                ui.add(heading.truncate())
                            })
                            .inner
                        } else {
                            ui.add(heading)
                        };
                        ui.label(
                            RichText::new(subtitle)
                                .text_style(if compact {
                                    TextStyle::Small
                                } else {
                                    TextStyle::Body
                                })
                                .color(tokens.text_muted),
                        );
                        title.rect
                    })
                    .inner;
                if playing && !narrow {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        self.draw_stop_sound(ui, tokens, false);
                    });
                }
                title_rect
            })
            .inner;
        if playing && narrow {
            let at = Rect::from_min_size(
                egui::pos2(
                    right - STOP_SOUND_NARROW.x,
                    title_rect.center().y - STOP_SOUND_NARROW.y / 2.0,
                ),
                STOP_SOUND_NARROW,
            );
            let mut slot = ui.new_child(egui::UiBuilder::new().max_rect(at));
            self.draw_stop_sound(&mut slot, tokens, true);
        }
    }

    /// The header's "Stop sound" button, shown while a sound plays.
    /// The "Stop sound" button; `narrow` says just "Stop", so a page title beside it on
    /// a phone-width window shows whole.
    fn draw_stop_sound(&self, ui: &mut egui::Ui, tokens: &Tokens, narrow: bool) {
        let size = if narrow {
            STOP_SOUND_NARROW
        } else {
            STOP_SOUND_SIZE
        };
        let resp = ui.allocate_response(size, egui::Sense::click());
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, "Stop sound"));
        let fill = if resp.hovered() {
            tokens.danger.gamma_multiply(0.14)
        } else {
            tokens.surface_card
        };
        let painter = ui.painter();
        painter.rect(
            resp.rect,
            CornerRadius::same(RADIUS_CARD),
            fill,
            Stroke::new(1.5, tokens.danger),
            egui::StrokeKind::Inside,
        );
        let glyph_rect = egui::Rect::from_center_size(
            resp.rect.left_center() + vec2(22.0, 0.0),
            Vec2::splat(16.0),
        );
        paint_stop_glyph(painter, glyph_rect, tokens.danger);
        painter.text(
            resp.rect.left_center() + vec2(38.0, 0.0),
            egui::Align2::LEFT_CENTER,
            if narrow { "Stop" } else { "Stop sound" },
            egui::FontId::new(14.0, egui::FontFamily::Name("semibold".into())),
            tokens.danger,
        );
        if resp.clicked() {
            self.trigger_stop();
        }
    }

    /// Bottom bar: Back on the left, status in the middle, the one primary
    /// "Next: …" on the right (plus "Measure this spot again" after a spot).
    fn draw_bottom_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, tokens: &Tokens) {
        let mut action: Option<Action> = None;
        let device_status = || match (self.connected.output_name(), self.connected.input_name()) {
            (Some(o), Some(i)) => {
                let mic = self
                    .selected_input_rate_text()
                    .unwrap_or_else(|| self.label_of(i, true));
                format!("{} → {mic}", self.label_of(o, false))
            }
            _ => String::new(),
        };
        let status = device_status();
        // Share the space that remains after the rail on narrow windows. Measure
        // may have three buttons, so allow two lines inside the same bar height.
        let narrow = ui.ctx().input(|i| i.viewport_rect().width()) < 700.0;
        let (back_w, primary_w) = if narrow {
            (56.0, 0.0)
        } else {
            (120.0, PRIMARY_BTN_MIN_WIDTH)
        };
        let primary = self.primary();
        // Not beside a close-mic sweep that just failed: the one thing to press there
        // is that sweep again, never the whole spot.
        let close_mic_failed = self.error_message.is_some() && self.retry == Some(Retry::CloseMic);
        let again_shown = self.screen == Screen::Measure
            && !self.is_measuring()
            && !close_mic_failed
            && self.spots[self.current_spot].is_some();
        let again_ready = self.connected.ready_to_measure().is_ok()
            && self.stereo_output_problem().is_none()
            && !self.needs_sub_answer();
        // Under a close-mic card there is no "this spot" on screen: name it.
        let (again_label, again_short) = if self.close_mic_label().is_some() {
            let n = self.current_spot + 1;
            (format!("Measure spot {n} again"), format!("Spot {n} again"))
        } else {
            (
                "Measure this spot again".to_string(),
                "Measure again".to_string(),
            )
        };
        egui::Panel::bottom("bottom_bar")
            .exact_size(BOTTOM_BAR_HEIGHT)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                Frame::new()
                    .fill(tokens.bg)
                    .inner_margin(Margin::symmetric(if narrow { 12 } else { 24 }, 14)),
            )
            .show(ui, |ui| {
                let r = ui
                    .max_rect()
                    .expand2(vec2(if narrow { 12.0 } else { 24.0 }, 14.0));
                ui.painter().line_segment(
                    [r.left_top(), r.right_top()],
                    Stroke::new(1.0, tokens.border),
                );
                ui.horizontal_centered(|ui| {
                    // Back, the primary button and the "again" button each wrap
                    // to two lines (inside the 44 px height) and share the width left
                    // after Back, so all three show whole.
                    let mut widths = (0.0, 0.0);
                    let mut again_label = again_label.as_str();
                    let mut primary = primary.clone();
                    if narrow {
                        ui.spacing_mut().item_spacing.x = SPACE_XS;
                        ui.spacing_mut().button_padding = vec2(SPACE_XS, 2.0);
                        let labels = |again: &str, primary: &Option<(String, bool, Action)>| {
                            [
                                again_shown.then(|| again.to_string()),
                                primary.as_ref().map(|p| p.0.clone()),
                            ]
                        };
                        let gaps = SPACE_XS * (1 + usize::from(again_shown) + 1) as f32;
                        let free = ui.available_width() - back_w - gaps;
                        let mut fit = shared_button_widths(ui, labels(again_label, &primary), free);
                        if !fit.1 {
                            // Too narrow for the whole words on two lines: the shorter
                            // wordings of the same two buttons.
                            again_label = &again_short;
                            if let Some((l, ..)) = primary.as_mut() {
                                *l = short_primary(l);
                            }
                            fit = shared_button_widths(ui, labels(again_label, &primary), free);
                        }
                        widths = fit.0;
                    }
                    if let Some(prev) = self.screen.prev() {
                        let back =
                            egui::Button::new("Back").min_size(vec2(back_w, PRIMARY_BTN_HEIGHT));
                        if ui.add_enabled(!self.is_measuring(), back).clicked() {
                            action = Some(Action::Go(prev));
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if let Some((label, enabled, a)) = primary {
                            let btn = egui::Button::new(
                                RichText::new(label).color(tokens.accent_on).strong(),
                            )
                            .fill(tokens.accent)
                            .corner_radius(CornerRadius::same(RADIUS_CARD))
                            .min_size(vec2(primary_w, PRIMARY_BTN_HEIGHT));
                            let clicked = if narrow {
                                ui.add_enabled_ui(enabled, |ui| {
                                    ui.add_sized(vec2(widths.1, PRIMARY_BTN_HEIGHT), btn.wrap())
                                })
                                .inner
                            } else {
                                ui.add_enabled(enabled, btn)
                            };
                            if clicked.clicked() {
                                action = Some(a);
                            }
                        }
                        if again_shown {
                            let again = egui::Button::new(again_label);
                            let again = if narrow {
                                ui.add_enabled_ui(again_ready, |ui| {
                                    ui.add_sized(vec2(widths.0, PRIMARY_BTN_HEIGHT), again.wrap())
                                })
                                .inner
                            } else {
                                ui.add_space(SPACE_XS);
                                let again = again.min_size(vec2(120.0, PRIMARY_BTN_HEIGHT));
                                ui.add_enabled(again_ready, again)
                            };
                            if again.clicked() {
                                action = Some(Action::MeasureSpot);
                            }
                        }
                        // The device names on a narrow window only if they fit whole
                        // (cut to nothing they leave a stray "…" against the button).
                        if narrow {
                            let font = TextStyle::Small.resolve(ui.style());
                            let names =
                                ui.painter()
                                    .layout_no_wrap(status.clone(), font, tokens.text);
                            if names.size().x + SPACE_MD + SPACE_SM > ui.available_width() {
                                return;
                            }
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add_space(SPACE_MD);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(status)
                                        .text_style(TextStyle::Small)
                                        .color(tokens.text_muted),
                                )
                                .truncate(),
                            );
                        });
                    });
                });
            });
        if let Some(a) = action {
            self.run_action(a, ctx);
        }
    }

    /// Home: start a new measurement, or open a saved one (SPEC §4).
    fn draw_home_screen(&mut self, ui: &mut egui::Ui, tokens: &Tokens, compact: bool) {
        let pad = if compact { 12 } else { CARD_PADDING as i8 };
        let mut start_new = false;
        let mut open: Option<PathBuf> = None;

        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Measure your speakers")
                    .text_style(heading_style())
                    .color(tokens.text),
            );
            ui.add_space(SPACE_XS);
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Flatfield listens to your speakers where you sit and builds a \
                         correction for them. A measurement takes about ten minutes.",
                    )
                    .color(tokens.text_muted),
                )
                .wrap(),
            );
            ui.add_space(SPACE_SM);
            let btn = egui::Button::new(
                RichText::new("New measurement")
                    .color(tokens.accent_on)
                    .strong(),
            )
            .fill(tokens.accent)
            .corner_radius(CornerRadius::same(RADIUS_CARD))
            .min_size(vec2(PRIMARY_BTN_MIN_WIDTH, PRIMARY_BTN_HEIGHT));
            let free = !self.is_measuring() && !self.is_opening();
            if ui.add_enabled(free, btn).clicked() {
                start_new = true;
            }
        });

        ui.add_space(if compact { 8.0 } else { CARD_GUTTER });
        ui.label(
            RichText::new("Recent measurements")
                .text_style(heading_style())
                .color(tokens.text),
        );
        ui.add_space(SPACE_SM);
        if self.recent_list.is_empty() {
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Nothing measured yet. Every measurement is saved as you go, \
                         so you can open it here again without measuring again.",
                    )
                    .color(tokens.text_muted),
                )
                .wrap(),
            );
        }
        for entry in self.recent_list.clone() {
            let unfinished = work_dir_for(&entry.path).is_dir();
            card_frame(tokens, pad).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new(&entry.title).color(tokens.text));
                        let mut spots = if entry.spots_measured == 1 {
                            "1 spot measured".to_string()
                        } else {
                            format!("{} spots measured", entry.spots_measured)
                        };
                        if let Some(e) = entry.error_db {
                            spots.push_str(&format!(" · {e:.1} dB from your target"));
                        }
                        ui.label(
                            RichText::new(format!(
                                "{} · {} · {}",
                                recent_date(&entry.last_opened_at),
                                entry.scenario.title(),
                                spots
                            ))
                            .text_style(TextStyle::Small)
                            .color(tokens.text_muted),
                        );
                        if unfinished {
                            ui.label(
                                RichText::new("Unfinished — open to keep going")
                                    .text_style(TextStyle::Small)
                                    .color(tokens.warn),
                            );
                        }
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let opening = self.opening.as_ref().map(|o| &o.path);
                        let this_one = opening == Some(&entry.path);
                        let label = if this_one { "Opening…" } else { "Open" };
                        let btn = egui::Button::new(label).min_size(vec2(96.0, PRIMARY_BTN_HEIGHT));
                        let free = !self.is_measuring() && opening.is_none();
                        if ui.add_enabled(free, btn).clicked() {
                            open = Some(entry.path.clone());
                        }
                        if this_one {
                            ui.add(egui::Spinner::new().color(tokens.accent_text));
                        }
                    });
                });
            });
            ui.add_space(SPACE_SM);
        }

        // Like the rail and bottom bar: discard this pass so the new screen
        // (or the error banner) shows in this same frame, not the next one.
        if start_new {
            self.start_new_measurement();
            ui.ctx().request_discard("home action");
        }
        if let Some(path) = open {
            self.begin_open_session(path);
            ui.ctx().request_discard("home action");
        }
    }

    fn draw_scenario_screen(&mut self, ui: &mut egui::Ui, tokens: &Tokens, compact: bool) {
        let locked = self.opened_from_disk || self.is_measuring() || self.measured_spots() > 0;
        let gap = if compact { 6. } else { 12. };
        let w = (ui.available_width() - 2. * gap) / 3.;
        let stacked = w < 148.;
        let card = vec2(w.floor(), if stacked { 68. } else { 54. });
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for sc in Scenario::ALL {
                let active = self.scenario() == sc;
                if scenario_card(ui, tokens, sc, active, !locked, stacked, card) && !active {
                    self.kind = sc.to_session_kind();
                    self.export.sync_scenario(self.kind);
                    if self.target_chosen {
                        self.review.set_scenario_keep_target(self.kind);
                    } else {
                        self.review.set_scenario(self.kind);
                    }
                    self.prepare_spots();
                    let (_, cal_err) = self.connected.on_scenario_changed(
                        self.scenario(),
                        &self.devices,
                        self.wants_ninety_deg(),
                    );
                    if let Some(err) = cal_err {
                        self.error_message = Some(err);
                    }
                    self.invalidate_setup();
                    self.sync_cal_store();
                    ui.ctx().request_discard("setup changed");
                }
            }
        });
        ui.add_space(gap);
        let laptop = self.scenario() == Scenario::Laptop;
        if self.opened_from_disk && self.kind != ScenarioKind::Stereo && !laptop {
            ui.label(format!("Saved setup · {}", self.kind.title()));
        } else if self.scenario() == Scenario::HomeTheater {
            let dark = Tokens::dark();
            let mut frame = card_frame(&dark, if compact { 8 } else { 14 });
            frame.fill = dark.surface_rail;
            frame.show(ui, |ui| {
                *ui.visuals_mut() = egui::Visuals::dark();
                ui.set_width(ui.available_width());
                self.theater.draw(ui, &dark);
            });
            ui.label(RichText::new(self.scenario().not_built().unwrap()).color(tokens.warn));
        } else {
            let mut count = self.sub_count.unwrap_or_default();
            ui.add_enabled_ui(!locked, |ui| {
                crate::setup::equipment(ui, laptop, &mut count)
            });
            if !locked && !laptop && Some(count) != self.sub_count {
                self.sub_count = Some(count);
                self.invalidate_setup();
                ui.ctx().request_repaint();
            }
        }
        if self.needs_sub_answer()
            && let Some(answer) = sub::question(ui, tokens, None)
        {
            self.set_sub_answer(answer);
        }
        if !self.opened_from_disk
            || matches!(self.kind, ScenarioKind::Stereo | ScenarioKind::Laptop)
        {
            let changed = ui
                .add_enabled_ui(!locked, |ui| {
                    crate::setup::listening(ui, tokens, &mut self.seats, laptop)
                })
                .inner;
            if changed && !locked {
                self.prepare_spots();
                ui.ctx().request_repaint();
            }
        }
        ui.add_space(gap);
        self.draw_target_curve_card(ui, tokens, compact, locked);
    }

    /// Changing what plays invalidates an earlier connection/level check.
    fn invalidate_setup(&mut self) {
        self.scenario_confirmed = false;
        self.connect_confirmed = false;
        self.connected.clear_level();
        self.clear_level_ui();
    }

    fn draw_target_curve_card(
        &mut self,
        ui: &mut egui::Ui,
        tokens: &Tokens,
        compact: bool,
        target_locked: bool,
    ) {
        let pad = if compact { 12 } else { 16 };
        let mut curves = crate::review::curves_for(self.kind);
        let default = crate::review::default_curve(self.kind);
        let active = self.review.decisions().target.curve();
        if !curves.contains(&active) {
            curves.push(active);
        }
        let mut picked = None;
        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Target curve")
                    .text_style(heading_style())
                    .color(tokens.text),
            );
            ui.add_space(2.0);
            let note = if target_locked {
                "Locked to this measurement. Use \"Change target & re-measure\" on Review to tune to another curve."
            } else {
                "Flatfield measures and tunes your speakers directly to this curve."
            };
            ui.add(
                egui::Label::new(
                    RichText::new(note)
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                )
                .wrap(),
            );
            ui.add_space(SPACE_XS);
            ui.horizontal_wrapped(|ui| {
                for &curve in &curves {
                    let text = if curve == default {
                        format!("{} (recommended)", curve.name())
                    } else {
                        curve.name().to_string()
                    };
                    let text = if active == curve {
                        RichText::new(text).color(tokens.accent_on)
                    } else {
                        RichText::new(text)
                    };
                    let btn = egui::Button::selectable(active == curve, text)
                        .min_size(vec2(0.0, MIN_HIT_TARGET));
                    let resp = ui
                        .add_enabled(!target_locked, btn)
                        .on_hover_text(curve.sounds_like())
                        .on_disabled_hover_text(
                            "Locked to this measurement. Use \"Change target & re-measure\" on Review to pick another curve.",
                        );
                    if resp.clicked() {
                        picked = Some(curve);
                    }
                }
            });
            ui.add_space(SPACE_XS);
            // Fixed height slot sized to the tallest offered curve's description at this
            // width, so switching curves never changes the page height (desktop or phone).
            let w = ui.available_width();
            let font = TextStyle::Small.resolve(ui.style());
            let min_h = ui.text_style_height(&TextStyle::Small);
            let max_h = curves
                .iter()
                .map(|c| {
                    let text = format!("{}: {}.", c.name(), c.sounds_like());
                    ui.painter()
                        .layout(text, font.clone(), tokens.text_muted, w)
                        .size()
                        .y
                })
                .fold(min_h, f32::max);
            let desc = format!("{}: {}.", active.name(), active.sounds_like());
            ui.allocate_ui_with_layout(vec2(w, max_h), Layout::top_down(Align::LEFT), |ui| {
                ui.set_min_size(vec2(w, max_h));
                ui.add(
                    egui::Label::new(
                        RichText::new(desc)
                            .text_style(TextStyle::Small)
                            .color(tokens.text_muted),
                    )
                    .wrap(),
                );
            });
        });
        if let Some(curve) = picked {
            self.review.set_target_curve(curve);
            self.target_chosen = true;
            ui.ctx().request_repaint();
        }
    }

    fn draw_connect_screen(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        tokens: &Tokens,
        compact: bool,
    ) {
        let pad = if compact { 12 } else { CARD_PADDING as i8 };
        let outputs: Vec<DeviceInfo> = self
            .devices
            .iter()
            .filter(|d| d.is_output)
            .cloned()
            .collect();
        let inputs: Vec<DeviceInfo> = self
            .devices
            .iter()
            .filter(|d| d.is_input)
            .cloned()
            .collect();
        let input_is_umik = self.selected_input_is_umik();
        let mut output_changed = false;
        let mut input_changed = false;

        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                // Keep the header's height unchanged.
                ui.set_min_height(MIN_HIT_TARGET);
                ui.label(
                    RichText::new("Speakers and microphone")
                        .text_style(heading_style())
                        .color(tokens.text),
                );
            });
            ui.add_space(if compact { 4.0 } else { SPACE_SM });

            let avail = ui.available_width();
            let combo_w = ((avail - 24.0) * 0.5).clamp(160.0, 360.0);
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    let out_lbl = small_label_row(ui, combo_w, |ui| {
                        ui.label(
                            RichText::new("Speakers")
                                .text_style(TextStyle::Small)
                                .color(tokens.text_muted),
                        )
                    });
                    let out_label = self.connected.output_name().map_or_else(
                        || {
                            if outputs.is_empty() {
                                "No speakers found".to_string()
                            } else {
                                "Pick speakers…".to_string()
                            }
                        },
                        |n| self.label_of(n, false),
                    );
                    ComboBox::from_id_salt("output_device_combo")
                        .width(combo_w)
                        .selected_text(out_label)
                        .show_ui(ui, |ui| {
                            for dev in &outputs {
                                let selected =
                                    self.connected.output_name() == Some(dev.name.as_str());
                                if ui
                                    .selectable_label(selected, dev.plain_name(false))
                                    .on_hover_text(format!("Details: {}", dev.name))
                                    .clicked()
                                {
                                    output_changed = self.connected.select_output(dev);
                                }
                            }
                        })
                        .response
                        .labelled_by(out_lbl.id);
                });
                ui.add_space(SPACE_SM);
                ui.vertical(|ui| {
                    let in_lbl = small_label_row(ui, combo_w, |ui| {
                        let lbl = ui.label(
                            RichText::new("Microphone")
                                .text_style(TextStyle::Small)
                                .color(tokens.text_muted),
                        );
                        if input_is_umik {
                            paint_status_dot(ui, 7.0, tokens.ok);
                            ui.label(
                                RichText::new("UMIK detected")
                                    .text_style(TextStyle::Small)
                                    .color(tokens.text),
                            );
                        } else if inputs.is_empty() {
                            paint_status_dot(ui, 7.0, tokens.warn);
                            ui.label(
                                RichText::new("Not plugged in")
                                    .text_style(TextStyle::Small)
                                    .color(tokens.warn),
                            );
                        }
                        lbl
                    });
                    let in_label = self.connected.input_name().map_or_else(
                        || {
                            if inputs.is_empty() {
                                "No microphone found".to_string()
                            } else {
                                "Pick a microphone…".to_string()
                            }
                        },
                        |n| self.label_of(n, true),
                    );
                    ComboBox::from_id_salt("input_device_combo")
                        .width(combo_w)
                        .selected_text(in_label)
                        .show_ui(ui, |ui| {
                            for dev in &inputs {
                                let selected =
                                    self.connected.input_name() == Some(dev.name.as_str());
                                if ui
                                    .selectable_label(selected, dev.plain_name(true))
                                    .on_hover_text(format!("Details: {}", dev.name))
                                    .clicked()
                                {
                                    input_changed = self.connected.select_input(dev);
                                }
                            }
                        })
                        .response
                        .labelled_by(in_lbl.id);
                });
            });

            ui.add_space(SPACE_XS);
            ui.label(
                RichText::new(self.device_hint())
                    .text_style(TextStyle::Small)
                    .color(tokens.text_muted),
            );
            if let Some(note) = &self.effects_note {
                ui.label(
                    RichText::new(note.as_str())
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                );
            }
        });
        if output_changed || input_changed {
            self.clear_level_ui();
            if self.disconnect_error {
                self.error_message = self.connected.vanished_message();
                self.disconnect_error = self.error_message.is_some();
            }
        }
        if input_changed {
            self.sync_cal_store();
            if !self.opened_from_disk {
                self.recalibrate_curves();
            }
        }

        ui.add_space(if compact { 8.0 } else { CARD_GUTTER });

        // Calibration card.
        let mut pick = false;
        let mut use_entry: Option<StoredCal> = None;
        let mut clear = false;
        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Mic calibration")
                    .text_style(heading_style())
                    .color(tokens.text),
            );
            ui.add_space(SPACE_XS);
            ui.horizontal(|ui| {
                ui.set_min_height(MIN_HIT_TARGET);
                if let Some(line) = self.calibration_line() {
                    paint_status_dot(ui, 7.0, tokens.ok);
                    ui.label(RichText::new(line).color(tokens.text));
                    ui.label(RichText::new("·").color(tokens.text_muted));
                    ui.menu_button("Change", |ui| {
                        let current = self
                            .connected
                            .mic_calibration()
                            .and_then(|c| c.stored.as_ref())
                            .map(|s| s.serial.clone());
                        for s in &self.stored_cals {
                            if Some(&s.serial) != current.as_ref()
                                && ui.button(format!("{} #{}", s.model, s.serial)).clicked()
                            {
                                use_entry = Some(s.clone());
                                ui.close();
                            }
                        }
                        if ui.button("Load another file…").clicked() {
                            pick = true;
                            ui.close();
                        }
                        if ui.button("Use no calibration").clicked() {
                            clear = true;
                            ui.close();
                        }
                    });
                } else {
                    let load_btn = egui::Button::new("Load calibration file…")
                        .min_size(vec2(160.0, MIN_HIT_TARGET));
                    if ui.add(load_btn).clicked() {
                        pick = true;
                    }
                    ui.label(
                        RichText::new("or drop the .txt file from miniDSP here")
                            .text_style(TextStyle::Small)
                            .color(tokens.text_muted),
                    );
                }
            });
            ui.add_space(SPACE_XS);
            let detail = match (self.connected.mic_calibration(), &self.cal_store) {
                (Some(c), _) if c.stored.is_some() => {
                    "Flatfield keeps its own copy, so it loads by itself whenever this mic is \
                     plugged in."
                }
                (Some(_), Some(_)) => "Plug in the mic and Flatfield keeps a copy for next time.",
                (Some(_), None) => "Used for this session.",
                (None, _) => {
                    "Each UMIK has its own file from miniDSP, named after the serial number on \
                     the mic. Load it once; Flatfield remembers it."
                }
            };
            ui.label(
                RichText::new(detail)
                    .text_style(TextStyle::Small)
                    .color(tokens.text_muted),
            );
        });
        if pick {
            self.open_cal_picker(ctx);
        }
        if let Some(e) = use_entry {
            self.use_stored(&e);
        }
        if clear {
            self.clear_calibration();
        }
    }

    /// Lay out each screen but the current one once, invisible and inert, so
    /// the first visit to it costs no more than the tenth (cold caches made a
    /// first click up to 18 ms).
    fn warm_other_screens(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        tokens: &Tokens,
        compact: bool,
    ) {
        let here = self.screen;
        for screen in Screen::ALL {
            if screen == here {
                continue;
            }
            ui.scope_builder(
                egui::UiBuilder::new()
                    .id_salt(("warm", screen.label()))
                    .invisible()
                    .sizing_pass(),
                |ui| match screen {
                    Screen::Home => self.draw_home_screen(ui, tokens, compact),
                    Screen::Scenario => self.draw_scenario_screen(ui, tokens, compact),
                    Screen::Connect => self.draw_connect_screen(ui, ctx, tokens, compact),
                    Screen::Level => self.draw_level_screen(ui, ctx, tokens, compact),
                    Screen::Measure => self.draw_measure_screen(ui, tokens, compact),
                    Screen::Review => self.draw_review_screen(ui, ctx, tokens, compact),
                    Screen::Export => self.draw_export_screen(ui, tokens, compact),
                },
            );
        }
    }

    /// "Spot 2 of 3": the same words in the rail and on the Measure screen.
    #[must_use]
    pub fn spot_wording(&self) -> String {
        format!("Spot {} of {}", self.current_spot + 1, self.spots.len())
    }

    fn draw_measure_screen(&mut self, ui: &mut egui::Ui, tokens: &Tokens, compact: bool) {
        let window = ui.ctx().input(|i| i.viewport_rect().size());
        // Short windows (720 p) tighten the cards so the charts keep their room.
        let short = window.y < 900.0;
        let pad = if compact || short {
            12
        } else {
            CARD_PADDING as i8
        };
        let gutter = if compact || short { 8.0 } else { CARD_GUTTER };
        let cur = self.current_spot;
        let mut go: Option<usize> = None;
        let mut asked: Option<SubClick> = None;

        // Where the mic goes: the picture beside the words, or above them when narrow
        // (so the charts below keep room on a phone-width window).
        let narrow = window.x < 700.0;
        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let width = if narrow {
                130.0
            } else if window.y < 900.0 {
                170.0
            } else {
                240.0
            };
            if narrow {
                ui.vertical_centered(|ui| {
                    if let Some(i) = self.draw_spot_diagram(ui, tokens, width) {
                        go = Some(i);
                    }
                });
                ui.add_space(SPACE_XS);
                asked = self.spot_card_words(ui, tokens, cur);
            } else {
                ui.horizontal(|ui| {
                    if let Some(i) = self.draw_spot_diagram(ui, tokens, width) {
                        go = Some(i);
                    }
                    ui.add_space(SPACE_MD);
                    asked = ui
                        .vertical(|ui| self.spot_card_words(ui, tokens, cur))
                        .inner;
                });
            }
        });
        if let Some(i) = go {
            self.go_spot(i);
        }
        match asked {
            Some(SubClick::Answer(yes)) => {
                self.set_sub_answer(yes);
                ui.ctx().request_discard("subwoofer answered");
            }
            Some(SubClick::Remeasure(i)) => {
                let ctx = ui.ctx().clone();
                self.run_action(Action::RemeasureSpot(i), &ctx);
            }
            None => {}
        }
        ui.add_space(gutter);

        // Live status: the real work, the progress, one note. Each has its own slot
        // whose height depends on the width alone, so nothing below moves.
        let view = self
            .loop_views
            .get(cur)
            .and_then(|v| v.lock().ok().map(|g| g.clone()))
            .unwrap_or_default();
        let measuring = self.is_measuring();
        let status = self.spot_status.as_ref();
        // The note wraps (never cut short) in a fixed number of lines: more when narrow.
        let note_lines: usize = if narrow { 3 } else { 2 };
        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = if narrow { SPACE_XS } else { 6.0 };
            let small_h = ui.text_style_height(&TextStyle::Small);
            let w = ui.available_width();
            let (frac, progress_text, peak) =
                crate::measure_loop::sweep_progress_row(status, measuring);
            let line = match status.and_then(|s| s.countdown_s) {
                Some(left) if measuring => {
                    format!(
                        "Starting in {}… step away from the mic.",
                        left.ceil().max(1.0)
                    )
                }
                _ if measuring => {
                    crate::measure_loop::status_line(&view, status, &self.spot_wording())
                }
                _ if self.spots[cur].is_some() => format!("Spot {} measured", cur + 1),
                _ => format!("Ready to measure spot {}", cur + 1),
            };
            let mut lines = vec![line.clone()];
            if let Some(rest) = line.strip_prefix(&format!("{} · ", self.spot_wording())) {
                lines.push(rest.to_string());
            }
            // The mic meter sits at the right of the headline; on a narrow window it
            // moves beside the progress bar, so the words get the whole width.
            let lead = 18.0 + SPACE_SM;
            let meter_w = if narrow { 140.0 } else { 170.0 };
            let words_w = w - lead - if narrow { 0.0 } else { meter_w + SPACE_SM };
            let rows = crate::measure_loop::status_rows(
                ui,
                &TextStyle::Body,
                crate::measure_loop::LONGEST_HEADLINE,
                words_w,
            );
            let body_h = ui.text_style_height(&TextStyle::Body);
            let (head, _) =
                ui.allocate_exact_size(vec2(w, (rows as f32 * body_h).max(20.0)), Sense::hover());
            let busy = measuring && !matches!(view.work, Work::Idle);
            if busy {
                let spin = Rect::from_min_size(head.min + vec2(0.0, 3.0), Vec2::splat(14.0));
                ui.new_child(egui::UiBuilder::new().max_rect(spin))
                    .add(egui::Spinner::new().size(14.0).color(tokens.accent));
            }
            crate::measure_loop::status_text(
                ui,
                Rect::from_min_size(head.min + vec2(lead, 0.0), vec2(words_w, head.height())),
                &lines,
                &TextStyle::Body,
                tokens.text,
                rows,
            );
            if !narrow {
                let at = Rect::from_min_size(
                    egui::pos2(head.right() - meter_w, head.center().y - 10.0),
                    vec2(meter_w, 20.0),
                );
                crate::measure_loop::mic_meter(
                    &mut ui.new_child(egui::UiBuilder::new().max_rect(at)),
                    tokens,
                    peak,
                    meter_w,
                );
            }
            // Sweep progress: a thin bar.
            let bar_h = if narrow { 20.0 } else { 8.0 };
            let (row, _) = ui.allocate_exact_size(vec2(w, bar_h), Sense::hover());
            let bar_w = if narrow { w - meter_w - SPACE_SM } else { w };
            let bar = Rect::from_center_size(
                egui::pos2(row.left() + bar_w / 2.0, row.center().y),
                vec2(bar_w, 6.0),
            );
            ui.new_child(egui::UiBuilder::new().max_rect(bar)).add(
                egui::ProgressBar::new(frac as f32)
                    .desired_width(bar_w)
                    .desired_height(6.0)
                    .fill(tokens.accent),
            );
            if narrow {
                let at = Rect::from_min_size(
                    egui::pos2(row.right() - meter_w, row.top()),
                    vec2(meter_w, 20.0),
                );
                crate::measure_loop::mic_meter(
                    &mut ui.new_child(egui::UiBuilder::new().max_rect(at)),
                    tokens,
                    peak,
                    meter_w,
                );
            }
            // How far the sweep is and how long is left, then how close the spot is.
            let rows = crate::measure_loop::status_rows(
                ui,
                &TextStyle::Small,
                crate::measure_loop::LONGEST_PROGRESS,
                w,
            );
            let (slot, _) = ui.allocate_exact_size(vec2(w, rows as f32 * small_h), Sense::hover());
            crate::measure_loop::status_text(
                ui,
                slot,
                &crate::measure_loop::progress_wordings(&view, &progress_text),
                &TextStyle::Small,
                tokens.text_muted,
                rows,
            );
            let louder = self
                .spot_run
                .as_ref()
                .is_some_and(|r| r.louder.lock().is_ok_and(|l| l.is_some()));
            let note = if louder {
                LOUDER_NOTE.to_string()
            } else {
                view.notes.last().cloned().unwrap_or_default()
            };
            let w = ui.available_width();
            let mut job = egui::text::LayoutJob::simple(
                note.clone(),
                TextStyle::Small.resolve(ui.style()),
                tokens.text_muted,
                w,
            );
            job.wrap.max_rows = note_lines;
            let galley = ui.painter().layout_job(job);
            let (rect, note_resp) =
                ui.allocate_exact_size(vec2(w, note_lines as f32 * small_h), Sense::hover());
            ui.painter().galley(rect.min, galley, tokens.text_muted);
            note_resp
                .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, note.clone()));
            if view.notes.len() > 1 {
                note_resp.on_hover_text(view.notes.join("\n"));
            }
        });
        ui.add_space(gutter);

        // Review's own card per speaker, from the solve Review shows; while this spot
        // measures, the loop's live solve (until it has one, Review's). Stacked full
        // width in Review's frame (the page scrolls), so both screens look the same.
        let labels = self.spot_labels();
        let solve = self.measure_chart_solve(&view);
        let card_pad = if compact { 12 } else { CARD_PADDING as i8 };
        self.charts_rect = Some(crate::chart::speaker_cards(
            ui, tokens, solve, &labels, card_pad, gutter,
        ));
    }

    /// The solve Measure + tune's charts show: the loop's live one while a spot
    /// measures (or Review's until it has one); otherwise Review's own, except while
    /// Review is still solving the spot just measured, when the loop's last solve of
    /// those same spots stands in.
    fn measure_chart_solve<'a>(&'a self, view: &'a LoopView) -> Option<&'a SolvedReview> {
        let live = view.solve.as_deref();
        let review = self.review.solved();
        if self.is_measuring() || self.review.is_solving() || review.is_none() {
            live.or(review)
        } else {
            review
        }
    }

    /// The speaker whose close-mic bass step the card and drawing show, if any.
    ///
    /// They tell the owner where to hold the mic, so they never send it to a speaker
    /// while a spot is being recorded, nor while "Try again" would record a spot (owner
    /// 2026-12-07: a spot re-run under this card was recorded at the left speaker and
    /// replaced the spot's takes).
    fn close_mic_label(&self) -> Option<String> {
        match &self.spot_run {
            Some(run) => run.close.clone(),
            None if self.error_message.is_some() && self.retry == Some(Retry::Measure) => None,
            None => self.close_mic_next(),
        }
    }

    /// The spot card's words: which spot, how to hold the mic, what happens, and
    /// with a subwoofer the reminder or what the check found.
    fn spot_card_words(&self, ui: &mut egui::Ui, tokens: &Tokens, cur: usize) -> Option<SubClick> {
        // After the spots, a laptop whose bass is too quiet at the ears: the same card asks
        // for each speaker's close-mic sweep (owner 2026-12-05).
        if let Some(label) = self.close_mic_label() {
            let who = speaker_word(&label).to_lowercase();
            ui.label(
                RichText::new(format!("Bass up close — {who} speaker"))
                    .text_style(heading_style())
                    .color(tokens.text),
            );
            ui.add_space(SPACE_XS);
            ui.add(
                egui::Label::new(
                    RichText::new(format!(
                        "Hold the mic about 2 cm from the {who} speaker — a finger's width — \
                         pointing at the grille, and keep still. If the speaker is underneath, \
                         hold the mic at the front edge on that side and keep the laptop on its \
                         usual surface. A quick level check, then one sweep: about 15 seconds with the \
                         countdown. At your ears this laptop's bass is too quiet to measure over \
                         the room's noise."
                    ))
                    .text_style(TextStyle::Body)
                    .color(tokens.text_muted),
                )
                .wrap(),
            );
            return None;
        }
        let mut words = spot_label(self.spot_table, &self.spot_labels, cur);
        if let Some(f) = words.get_mut(0..1) {
            f.make_ascii_uppercase();
        }
        ui.label(
            RichText::new(format!("{} — {words}", self.spot_wording()))
                .text_style(heading_style())
                .color(tokens.text),
        );
        ui.add_space(SPACE_XS);
        // Fewer, smaller words on a narrow window, so every spot's page fits
        // without scrolling.
        let narrow = ui.ctx().input(|i| i.viewport_rect().width()) < 700.0;
        let sub = self.has_subwoofer() || self.needs_sub_answer();
        // Owner 2026-12-05: a laptop's mic points at the middle between its two
        // speakers, not at the screen.
        let aim = if self.kind == ScenarioKind::Laptop {
            "pointing at the middle between the two speakers (usually the front edge or \
             keyboard)"
        } else {
            "pointing between the speakers"
        };
        // The loop's real stop rule (measure_loop.rs): every band steady and none able to
        // come closer to the curve, at least 2 rounds, at most push::MAX_ROUNDS.
        let rounds = format!(
            "{} to {} rounds",
            flatfield_dsp::stopping::MIN_ROUNDS,
            flatfield_dsp::push::MAX_ROUNDS
        );
        let how = match (narrow, sub) {
            (true, false) => format!(
                "Hold the mic here, {aim}, at ear height, still and quiet. Flatfield stops \
                 when every band is steady and as close to the curve as it can get ({rounds})."
            ),
            (false, false) => format!(
                "Hold the mic at the highlighted spot, {aim}, at ear height, and keep still \
                 and quiet. Flatfield plays each speaker and all speakers together in rounds, \
                 builds the correction as it goes, and stops when every band is steady and as \
                 close to the curve as the speakers allow ({rounds})."
            ),
            (true, true) => {
                "Hold the mic at the highlighted spot, at ear height; keep still.".to_string()
            }
            (false, true) => format!(
                "Hold the mic at the highlighted spot, {aim}, at ear height, and keep still \
                 and quiet. Flatfield sweeps in rounds ({rounds})."
            ),
        };
        ui.add(
            egui::Label::new(
                RichText::new(&how)
                    .text_style(if narrow {
                        TextStyle::Small
                    } else {
                        TextStyle::Body
                    })
                    .color(tokens.text_muted),
            )
            .wrap(),
        );
        ui.add_space(SPACE_XS);
        let done = match (self.spots[cur].is_some(), narrow) {
            (true, false) => "This spot is measured. Press Next spot, or measure it again.",
            (true, true) => "Measured. Go on, or measure it again.",
            (false, _) if self.kind == ScenarioKind::Stereo && self.seats > 1 => {
                "Choose any seat. Use the same seat for retakes."
            }
            (false, false) => {
                "The picture is you seen from above. Click a dot to pick another spot."
            }
            (false, true) => "You, from above. Click a dot to switch.",
        };
        let small = |ui: &mut egui::Ui, text: &str| {
            ui.label(
                RichText::new(text)
                    .text_style(TextStyle::Small)
                    .color(tokens.text_muted),
            );
        };
        if !sub {
            small(ui, done);
            return None;
        }
        // Fixed slots, so nothing below moves as the check's finding comes and goes.
        let mut clicked = None;
        let found = self.missing_sub().filter(|_| !self.is_measuring());
        let rows = if narrow { 4 } else { 3 };
        let w = ui.available_width();
        let h = rows as f32 * ui.text_style_height(&TextStyle::Small);
        if self.needs_sub_answer() {
            ui.allocate_ui_with_layout(vec2(w, h), Layout::top_down(Align::LEFT), |ui| {
                ui.set_min_size(vec2(w, h));
                clicked = sub::question(ui, tokens, self.stored_sub_answer()).map(SubClick::Answer);
            });
        } else {
            let (slot, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
            let (text, color) = match &found {
                Some(m) => (m.words(), tokens.accent_text),
                None => (sub::REMINDER.to_string(), tokens.text),
            };
            // Its own id: the status card below paints a small status text too.
            ui.push_id("subwoofer-words", |ui| {
                crate::measure_loop::status_text(ui, slot, &[text], &TextStyle::Small, color, rows);
            });
        }
        ui.allocate_ui_with_layout(vec2(w, 28.0), Layout::left_to_right(Align::Center), |ui| {
            ui.set_min_size(vec2(w, 28.0));
            match &found {
                Some(m) => {
                    let label = format!("Measure spot {} again", m.spot() + 1);
                    let ready = !self.is_playing()
                        && self.connected.ready_to_measure().is_ok()
                        && self.stereo_output_problem().is_none();
                    if ui.add_enabled(ready, egui::Button::new(label)).clicked() {
                        clicked = Some(SubClick::Remeasure(m.spot()));
                    }
                }
                None if self.needs_sub_answer() => small(ui, "Answer this, then measure."),
                None => small(ui, done),
            }
        });
        clicked
    }

    /// What the subwoofer check found, above Review and Export, with the way back to
    /// that spot. It never blocks going on.
    fn draw_missing_sub(&mut self, ui: &mut egui::Ui, tokens: &Tokens) {
        let Some(found) = self.missing_sub() else {
            return;
        };
        let mut go = false;
        card_frame(tokens, 12).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                paint_warn_glyph(ui, 16.0, tokens.warn);
                ui.add(egui::Label::new(RichText::new(found.words()).color(tokens.text)).wrap());
            });
            go = ui
                .button(format!("Go to spot {}", found.spot() + 1))
                .clicked();
        });
        ui.add_space(SPACE_SM);
        if go {
            let ctx = ui.ctx().clone();
            self.run_action(Action::ShowSpot(found.spot()), &ctx);
        }
    }

    /// The top-down drawing; returns a clicked spot.
    fn draw_spot_diagram(&self, ui: &mut egui::Ui, tokens: &Tokens, width: f32) -> Option<usize> {
        // The close-mic bass step: the laptop, the mic at the speaker being measured.
        if let Some(label) = self.close_mic_label() {
            let left = speaker_word(&label).eq_ignore_ascii_case("left");
            spot_diagram::draw_close_mic(ui, tokens, width, left);
            return None;
        }
        let done: Vec<bool> = self.spots.iter().map(Option::is_some).collect();
        if self.kind == ScenarioKind::Stereo {
            return spot_diagram::stereo(
                ui,
                tokens,
                width,
                self.seats,
                &spot_diagram::Marks {
                    current: self.current_spot,
                    done: &done,
                    clickable: !self.is_measuring(),
                },
            );
        }
        let n = self.spots.len().min(self.spot_table.len());
        spot_diagram::draw(
            ui,
            tokens,
            width,
            &self.spot_table[..n],
            &spot_diagram::Marks {
                current: self.current_spot,
                done: &done,
                clickable: !self.is_measuring(),
            },
        )
    }

    fn draw_review_screen(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        tokens: &Tokens,
        compact: bool,
    ) {
        if let Some(notice) = &self.recovery_notice {
            ui.add(egui::Label::new(RichText::new(notice).color(tokens.text)).wrap());
            ui.add_space(SPACE_SM);
        }
        if let Some(notice) = self.session_calibration_notice() {
            ui.add(egui::Label::new(RichText::new(notice).color(tokens.warn)).wrap());
            ui.add_space(SPACE_SM);
        }
        self.draw_missing_sub(ui, tokens);
        let cal = if self.opened_from_disk {
            self.session_calibration
                .as_ref()
                .and_then(SessionCalibration::cal)
        } else {
            self.connected.calibration()
        };
        if self.review.draw(ui, ctx, tokens, &self.spots, cal, compact) {
            self.change_target_and_remeasure();
            ctx.request_discard("change target and re-measure");
        }
    }

    fn draw_export_screen(&mut self, ui: &mut egui::Ui, tokens: &Tokens, compact: bool) {
        self.draw_missing_sub(ui, tokens);
        let busy = self.review.is_solving();
        self.export.set_subwoofer(self.has_subwoofer());
        self.export
            .draw(ui, tokens, self.review.solved(), busy, compact);
    }

    fn skip_close_mic(&mut self) {
        let mut d = self.review.decisions().clone();
        d.close_mic_skipped = true;
        self.review.set_decisions(d.clone());
        if let Some(auto) = &self.autosave
            && let Ok(mut g) = auto.lock()
        {
            let _ = g.set_decisions(serde_json::to_value(&d).unwrap_or_default());
        }
        self.error_message = None;
        self.retry = None;
        self.spot_status = None;
        self.rebuild_overall();
    }

    /// Draws the banner; returns which action button was pressed.
    fn draw_error_banner(&self, ui: &mut egui::Ui, tokens: &Tokens, msg: &str) -> (bool, bool) {
        let busy = self.is_playing() || self.devices_loading();
        let close_mic_retry = self.retry == Some(Retry::CloseMic);
        let narrow = ui.available_width() < 560.0;
        Frame::new()
            .fill(tokens.accent_tint)
            .stroke(Stroke::new(1.0, tokens.border))
            .corner_radius(CornerRadius::same(RADIUS_CARD))
            .inner_margin(Margin::symmetric(16, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let (mut again, mut skip) = (false, false);
                let draw_msg = |ui: &mut egui::Ui| {
                    ui.vertical(|ui| {
                        ui.add(egui::Label::new(RichText::new(msg).color(tokens.text)).wrap());
                        if close_mic_retry {
                            ui.add_space(4.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(
                                        "If you continue, the deepest bass is left as it is.",
                                    )
                                    .color(tokens.text_muted),
                                )
                                .wrap(),
                            );
                        }
                    });
                };
                if self.retry.is_some() && narrow {
                    ui.horizontal_top(|ui| {
                        paint_warn_glyph(ui, 16.0, tokens.warn);
                        draw_msg(ui);
                    });
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        let try_btn =
                            egui::Button::new("Try again").min_size(vec2(96.0, MIN_HIT_TARGET));
                        again = ui.add_enabled(!busy, try_btn).clicked();
                        if close_mic_retry {
                            let skip_btn = egui::Button::new("Continue without it")
                                .min_size(vec2(148.0, MIN_HIT_TARGET));
                            skip = ui.add_enabled(!busy, skip_btn).clicked();
                        }
                    });
                } else {
                    ui.horizontal(|ui| {
                        paint_warn_glyph(ui, 16.0, tokens.warn);
                        if self.retry.is_some() {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if close_mic_retry {
                                    let skip_btn = egui::Button::new("Continue without it")
                                        .min_size(vec2(148.0, MIN_HIT_TARGET));
                                    skip = ui.add_enabled(!busy, skip_btn).clicked();
                                }
                                let btn = egui::Button::new("Try again")
                                    .min_size(vec2(96.0, MIN_HIT_TARGET));
                                again = ui.add_enabled(!busy, btn).clicked();
                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    draw_msg(ui);
                                });
                            });
                        } else {
                            draw_msg(ui);
                        }
                    });
                }
                (again, skip)
            })
            .inner
    }

    /// Measure as if the Level step had read `r` at the listening spot, when it was not
    /// run (a scripted session on a fake device); a real Level reading wins.
    pub fn assume_level_reading(&mut self, r: crate::safe_level::LevelReading) {
        let _ = self.connected.accept_assumed_reading(r);
        self.safe_ceiling = None;
    }

    /// Measure with this safe ceiling instead of probing the speakers first (a scripted
    /// session on a fake device that counts its play calls); a new Level setting clears it.
    pub fn set_safe_ceiling(&mut self, c: Vec<crate::safe_level::Ceiling>) {
        self.safe_ceiling = Some(c);
    }

    /// The Level page's sentence on how much louder Measure may play: the most the
    /// hard, digital and ear caps allow at this reading (the speaker probe may hold
    /// bands lower).
    #[must_use]
    pub fn safe_level_sentence(&self) -> String {
        let most = self
            .level_view
            .as_ref()
            .filter(|v| v.assessment.is_some())
            .map(|v| {
                let calibrated = self.connected.trusted();
                let reading = crate::safe_level::LevelReading::from_update(v, calibrated);
                let mut base = MeasureRequest::new("", "");
                base.level_dbfs = v.digital_dbfs;
                base.ceiling_dbfs = DEFAULT_CEILING_DBFS;
                crate::safe_level::pre_ceiling(Some(&reading), &base)
                    .0
                    .into_iter()
                    .fold(0.0, f64::max)
            });
        crate::safe_level::level_sentence(most)
    }

    /// The plain instruction line for the Level screen.
    fn level_instruction_text(&self) -> String {
        let running = self.is_level_running();
        let Some(view) = &self.level_view else {
            if running {
                return "Listening to the room — keep it quiet for a moment…".to_string();
            }
            return self.level_note.clone().unwrap_or_else(|| {
                "Press Start test sound, then turn your volume control while it plays.".to_string()
            });
        };
        if !running && let Some(note) = &self.level_note {
            return note.clone();
        }
        match &view.assessment {
            None if view.quieter_db > 0.0 => "Starting quietly…".to_string(),
            None => "Listening to the test sound…".to_string(),
            Some(a) => match &a.instruction {
                Instruction::RoomTooLoud => format!(
                    "{}. Turn off fans or wait for quiet, then press Start again.",
                    room_noise_text(view)
                ),
                Instruction::TurnUp { .. } if a.usable => format!(
                    "{}. If it's already all the way up, that's fine — continue.",
                    a.instruction.plain()
                ),
                other => other.plain(),
            },
        }
    }

    fn draw_level_screen(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        tokens: &Tokens,
        compact: bool,
    ) {
        let pad = if compact { 16 } else { CARD_PADDING as i8 };
        let gutter = if compact { 12.0 } else { CARD_GUTTER };
        let running = self.is_level_running();
        let assessment = self.level_view.as_ref().and_then(|v| v.assessment.clone());
        let reading = assessment.as_ref().and_then(|a| a.reading_spl);
        let (win_lo, win_hi) = level_window();
        let instruction = self.level_instruction_text();

        // With a subwoofer (or still to be answered): said first.
        if self.has_subwoofer() || self.needs_sub_answer() {
            let mut answer = None;
            card_frame(tokens, 12).show(ui, |ui| {
                ui.set_width(ui.available_width());
                if self.needs_sub_answer() {
                    answer = sub::question(ui, tokens, self.stored_sub_answer());
                } else {
                    ui.add(
                        egui::Label::new(RichText::new(sub::REMINDER).color(tokens.text)).wrap(),
                    );
                }
            });
            ui.add_space(gutter);
            if let Some(yes) = answer {
                self.set_sub_answer(yes);
                ui.ctx().request_discard("subwoofer answered");
            }
        }

        // Meter card: huge readout, segmented meter, one instruction line.
        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            // Fixed-height row: a bottom-aligned row would otherwise take all
            // the height it is offered.
            let row_w = ui.available_width();
            ui.allocate_ui_with_layout(
                vec2(row_w, 116.0),
                Layout::left_to_right(Align::Max),
                |ui| {
                    ui.set_min_size(vec2(row_w, 116.0));
                    let txt = reading.map_or_else(|| "--.-".to_string(), |r| format!("{r:.1}"));
                    ui.label(
                        RichText::new(txt)
                            .text_style(readout_xl_style())
                            .color(tokens.text),
                    );
                    // On a narrow window the unit and its note go under the
                    // number: beside it they would run past the window's edge.
                    if !compact {
                        ui.add_space(SPACE_XS);
                        ui.add(egui::Label::new(
                            RichText::new("dB SPL")
                                .text_style(heading_style())
                                .color(tokens.text_muted),
                        ));
                        ui.with_layout(Layout::right_to_left(Align::Max), |ui| {
                            ui.label(
                                RichText::new("typical band level")
                                    .text_style(TextStyle::Small)
                                    .color(tokens.text_muted),
                            );
                        });
                    }
                },
            );
            if compact {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("dB SPL")
                            .text_style(heading_style())
                            .color(tokens.text_muted),
                    );
                    ui.label(
                        RichText::new("typical band level")
                            .text_style(TextStyle::Small)
                            .color(tokens.text_muted),
                    );
                });
            }
            ui.add_space(SPACE_SM);
            draw_level_meter(ui, tokens, reading, (win_lo, win_hi), compact);
            ui.add_space(SPACE_SM);
            // Fixed two-line slot so the card height never changes with the text.
            let w = ui.available_width();
            ui.allocate_ui_with_layout(vec2(w, 52.0), Layout::top_down(Align::LEFT), |ui| {
                ui.set_min_size(vec2(w, 52.0));
                ui.add(
                    egui::Label::new(
                        RichText::new(&instruction)
                            .text_style(heading_style())
                            .color(tokens.text),
                    )
                    .wrap(),
                );
            });
        });

        ui.add_space(gutter);

        // Start or restart the test sound, straight under the reading: below the
        // tiles it started out of sight (on a phone, and on a desktop window with
        // the subwoofer card), with only "Next: Measure" to see. Moving on is that
        // bottom bar button, which notes the setting.
        let info = match &self.level_view {
            Some(v) => format!(
                "{} · target {win_lo:.0}–{win_hi:.0} dB per band",
                room_noise_text(v)
            ),
            None => format!("Target {win_lo:.0}–{win_hi:.0} dB per band"),
        };
        let info = RichText::new(info)
            .text_style(TextStyle::Small)
            .color(tokens.text_muted);
        let label = if self.level_view.is_some() {
            "Start again"
        } else {
            "Start test sound"
        };
        let btn = egui::Button::new(label).min_size(vec2(160.0, PRIMARY_BTN_HEIGHT));
        let start = if compact {
            ui.add_enabled(!running, btn).clicked()
        } else {
            ui.horizontal(|ui| {
                ui.label(info.clone());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_enabled(!running, btn).clicked()
                })
                .inner
            })
            .inner
        };
        if start {
            self.start_level(ctx);
        }

        ui.add_space(gutter);

        // Per-band tiles.
        card_frame(tokens, if compact { 12 } else { 16 }).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Each band, through your mic")
                    .text_style(TextStyle::Small)
                    .color(tokens.text_muted),
            );
            ui.add_space(SPACE_XS);
            self.draw_band_tiles(ui, tokens);
        });

        ui.add_space(gutter);
        ui.add(
            egui::Label::new(RichText::new(self.safe_level_sentence()).color(tokens.text)).wrap(),
        );

        // On a narrow window the note comes last and wraps: it grows a line when a
        // reading arrives without moving anything, and never runs past the window.
        if compact {
            ui.add_space(gutter);
            ui.add(egui::Label::new(info).wrap());
        }
    }

    fn draw_band_tiles(&self, ui: &mut egui::Ui, tokens: &Tokens) {
        let bands = self.level_bands();
        let n = bands.len().max(1);
        let gap = SPACE_XS;
        let w = ui.available_width();
        // Every band shows, whole: one row where the tiles fit at their narrowest (room
        // for "out of range"), else balanced rows (nine tiles at phone width: 3 × 3).
        let fit = (((w + gap) / (LEVEL_TILE_MIN_W + gap)).floor() as usize).clamp(1, n);
        let rows = n.div_ceil(fit);
        let cols = n.div_ceil(rows);
        let tile_w = (w - gap * (cols as f32 - 1.0)) / cols as f32;
        let tile_h = if rows == 1 { 76.0 } else { 64.0 };
        let (rect, _) = ui.allocate_exact_size(
            vec2(w, rows as f32 * tile_h + (rows - 1) as f32 * gap),
            egui::Sense::hover(),
        );
        let painter = ui.painter_at(rect);
        let view = self.level_view.as_ref();
        let assessment = view.and_then(|v| v.assessment.as_ref());
        let mono = egui::FontId::new(18.0, egui::FontFamily::Monospace);
        let small = egui::FontId::proportional(12.0);
        for (i, &fc) in bands.iter().enumerate() {
            let x = rect.left() + (i % cols) as f32 * (tile_w + gap);
            let y = rect.top() + (i / cols) as f32 * (tile_h + gap);
            let r = egui::Rect::from_min_size(egui::pos2(x, y), vec2(tile_w, tile_h));
            painter.rect(
                r,
                CornerRadius::same(RADIUS_CHIP),
                tokens.surface_input,
                Stroke::new(1.0, tokens.border),
                egui::StrokeKind::Inside,
            );
            let label = if fc >= 1_000.0 {
                format!("{}k", fc / 1_000.0)
            } else {
                fc.to_string()
            };
            painter.text(
                r.left_top() + vec2(10.0, 8.0),
                egui::Align2::LEFT_TOP,
                label,
                small.clone(),
                tokens.text_muted,
            );
            let status = assessment.and_then(|a| a.bands.get(i));
            let level = view.and_then(|v| v.level_spl.get(i).copied().flatten());
            let shown = status.and_then(|b| b.signal_spl).or(level);
            let value = match (status, shown) {
                (Some(b), _) if b.signal_spl.is_none() => "—".to_string(),
                (_, Some(v)) => format!("{v:.0}"),
                _ => "—".to_string(),
            };
            painter.text(
                r.left_center() + vec2(10.0, 0.0),
                egui::Align2::LEFT_CENTER,
                value,
                mono.clone(),
                tokens.text,
            );
            let (dot, text) = match status {
                None => (None, ""),
                Some(b) if !b.in_range => (None, "out of range"),
                Some(b)
                    if b.loudest && b.signal_spl.unwrap_or(0.0) > LEVEL_TARGETS.max_band_spl =>
                {
                    (Some(tokens.warn), "too loud")
                }
                Some(b) if b.snr_db.unwrap_or(0.0) < LEVEL_TARGETS.min_snr_db => {
                    (Some(tokens.warn), "noisy")
                }
                Some(_) => (Some(tokens.ok), "ok"),
            };
            let mut tx = r.left_bottom() + vec2(10.0, -14.0);
            if let Some(c) = dot {
                painter.circle_filled(tx + vec2(3.0, 0.0), 3.0, c);
                tx.x += 10.0;
            }
            painter.text(
                tx,
                egui::Align2::LEFT_CENTER,
                text,
                small.clone(),
                tokens.text_muted,
            );
        }
    }
}

/// The Measure bar's primary wording on a window too narrow for the whole words:
/// "Measure left speaker up close" -> "Left speaker up close".
fn short_primary(label: &str) -> String {
    match label
        .strip_prefix("Measure ")
        .filter(|r| r.ends_with(" up close"))
    {
        Some(rest) => {
            let mut c = rest.chars();
            c.next()
                .map(|f| f.to_uppercase().chain(c).collect())
                .unwrap_or_default()
        }
        None => label.to_string(),
    }
}

/// The widths of the Measure bar's two wrapping buttons (`labels`: "Measure this spot
/// again" if shown, then the primary), sharing `free` px: each gets what its words need
/// on two lines, and what is left over is shared out, so neither runs into the other,
/// into Back or off the window. `.1` of the result says whether the words fit whole.
fn shared_button_widths(
    ui: &egui::Ui,
    labels: [Option<String>; 2],
    free: f32,
) -> ((f32, f32), bool) {
    let font = TextStyle::Button.resolve(ui.style());
    let pad = 2.0 * SPACE_XS + 4.0;
    let rows = |text: &str, w: f32| {
        ui.painter()
            .layout(text.to_string(), font.clone(), Color32::WHITE, w)
            .rows
            .len()
    };
    // The narrowest width that holds `text` in two lines, and in one.
    let need = |text: &str| {
        let one = ui
            .painter()
            .layout_no_wrap(text.to_string(), font.clone(), Color32::WHITE)
            .size()
            .x;
        let (mut lo, mut hi) = (one / 3.0, one);
        for _ in 0..7 {
            let mid = (lo + hi) / 2.0;
            if rows(text, mid) <= 2 {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        (hi + pad, one + pad)
    };
    let [a, p] = labels.map(|l| l.map(|t| need(&t)));
    let Some(p) = p else {
        return ((0.0, 0.0), true);
    };
    let Some(a) = a else {
        return ((0.0, free.max(0.0)), p.0 <= free);
    };
    let spare = free - a.0 - p.0;
    let share = |(need, one): (f32, f32)| (need + spare.max(0.0) / 2.0).min(one);
    ((share(a), share(p)), spare >= 0.0)
}

impl eframe::App for FlatfieldApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let tokens = apply_theme_to_ui(ui, self.theme_mode);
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

        // Rail and bottom bar first, so a click there shows the new screen
        // in this same frame.
        self.draw_rail(ui, &tokens, window_size.x);
        self.draw_bottom_bar(ui, &ctx, &tokens);

        // Content: 24 px margins on every side. The scroll area runs to the
        // window's right and bottom edges (scrollbar at the edge) and carries
        // the right/bottom margin inside, so cards are never clipped.
        const M: i8 = 24;
        egui::CentralPanel::default()
            .frame(Frame::new().fill(tokens.bg).inner_margin(Margin {
                left: M,
                right: 0,
                top: if compact { 16 } else { M },
                bottom: 0,
            }))
            .show(ui, |ui| {
                Frame::new()
                    .inner_margin(Margin {
                        right: M,
                        ..Margin::ZERO
                    })
                    .show(ui, |ui| self.draw_header(ui, &tokens, compact));
                ui.add_space(if compact { 8.0 } else { SPACE_MD });

                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let page = Frame::new()
                            .inner_margin(Margin {
                                right: M,
                                bottom: M,
                                ..Margin::ZERO
                            })
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                if let Some(msg) = self.error_message.clone() {
                                    let (again, skip) = self.draw_error_banner(ui, &tokens, &msg);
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
        if self.wait_for_packing(deadline) {
            self.start_packing();
            self.wait_for_packing(deadline);
        }
    }
}

/// Size of the header's "Stop sound" button.
/// A click on the subwoofer part of the spot card.
enum SubClick {
    Answer(bool),
    Remeasure(usize),
}

/// Write the subwoofer answer into `auto`'s manifest, when it differs.
fn store_sub_answer(auto: &mut AutosaveSession, answer: Option<bool>) -> Result<(), SessionError> {
    if auto.session().manifest.has_subwoofer != answer {
        auto.update_manifest(|m| m.has_subwoofer = answer)?;
    }
    Ok(())
}

const STOP_SOUND_SIZE: Vec2 = Vec2::new(140.0, 38.0);
const STOP_SOUND_NARROW: Vec2 = Vec2::new(84.0, 38.0);

/// A row of small label widgets in a fixed-height slot above a picker.
fn small_label_row(
    ui: &mut egui::Ui,
    w: f32,
    add: impl FnOnce(&mut egui::Ui) -> egui::Response,
) -> egui::Response {
    ui.allocate_ui_with_layout(vec2(w, 18.0), Layout::left_to_right(Align::Center), |ui| {
        ui.spacing_mut().interact_size.y = 18.0;
        add(ui)
    })
    .inner
}

/// One scenario card: line icon + title; selected = amber border and amber tint.
/// Returns true when clicked while `enabled`.
fn scenario_card(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    sc: Scenario,
    selected: bool,
    enabled: bool,
    stacked: bool,
    size: Vec2,
) -> bool {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    resp.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::RadioButton, enabled, selected, sc.title())
    });
    let hovered = enabled && resp.hovered();
    let clicked = enabled && resp.clicked();
    let resp = resp.on_hover_text(sc.description());
    if !enabled {
        let _ = resp.on_disabled_hover_text(
            "Setup is locked once measurement has started. Start a new measurement from Home to switch setups.",
        );
    }

    let p = ui.painter_at(rect.expand(1.0));
    let (fill, stroke) = if selected {
        (tokens.accent_tint, Stroke::new(2.0, tokens.accent))
    } else if hovered {
        (tokens.surface_card, Stroke::new(1.0, tokens.text_muted))
    } else {
        (tokens.surface_card, Stroke::new(1.0, tokens.border))
    };
    p.rect(
        rect,
        CornerRadius::same(RADIUS_CARD),
        fill,
        stroke,
        egui::StrokeKind::Inside,
    );

    let icon_color = if selected {
        tokens.accent_text
    } else if enabled {
        tokens.text_muted
    } else {
        tokens.text_muted.gamma_multiply(0.55)
    };
    let title_color = if selected || enabled {
        tokens.text
    } else {
        tokens.text_muted
    };

    if stacked {
        let icon = egui::Rect::from_center_size(
            pos2(rect.center().x, rect.top() + 20.0),
            vec2(24.0, 22.0),
        );
        paint_scenario_icon(&p, icon, sc, icon_color);
        let galley = p.layout(
            sc.title().to_string(),
            egui::FontId::new(12.0, egui::FontFamily::Name("semibold".into())),
            title_color,
            rect.width() - 8.0,
        );
        let top = icon.bottom() + 4.0;
        let gx = rect.center().x - galley.size().x * 0.5;
        let gy = top + ((rect.bottom() - 4.0 - top) - galley.size().y).max(0.0) * 0.5;
        p.galley(pos2(gx, gy), galley, title_color);
    } else {
        let icon_size = vec2(26.0, 24.0);
        let font = egui::FontId::new(14.0, egui::FontFamily::Name("semibold".into()));
        let galley = p.layout_no_wrap(sc.title().to_string(), font, title_color);
        let gap = 10.0;
        let group_w = icon_size.x + gap + galley.size().x;
        let start_x = rect.center().x - group_w * 0.5;
        let icon = egui::Rect::from_min_size(
            pos2(start_x, rect.center().y - icon_size.y * 0.5),
            icon_size,
        );
        paint_scenario_icon(&p, icon, sc, icon_color);
        p.galley(
            pos2(icon.right() + gap, rect.center().y - galley.size().y * 0.5),
            galley,
            title_color,
        );
        if selected && rect.width() >= 190.0 {
            let c = pos2(rect.right() - 18.0, rect.center().y);
            p.circle_filled(c, 8.5, tokens.accent);
            p.line(
                vec![
                    pos2(c.x - 3.8, c.y + 0.4),
                    pos2(c.x - 0.8, c.y + 3.2),
                    pos2(c.x + 4.2, c.y - 2.8),
                ],
                Stroke::new(1.7, tokens.accent_on),
            );
        }
    }
    clicked
}

/// Simple line icons for the three scenario cards (matching Stereo-setup.html).
fn paint_scenario_icon(p: &egui::Painter, r: egui::Rect, sc: Scenario, color: Color32) {
    let s = Stroke::new(1.5, color);
    let sx = r.width() / 26.0;
    let sy = r.height() / 26.0;
    let pt = |x: f32, y: f32| pos2(r.left() + x * sx, r.top() + y * sy);
    let box_r =
        |x: f32, y: f32, w: f32, h: f32| egui::Rect::from_min_size(pt(x, y), vec2(w * sx, h * sy));
    match sc {
        Scenario::Laptop => {
            p.rect_stroke(
                box_r(4.0, 4.0, 18.0, 14.0),
                CornerRadius::same(2),
                s,
                egui::StrokeKind::Inside,
            );
            p.line_segment([pt(1.0, 21.5), pt(25.0, 21.5)], s);
            p.line_segment([pt(10.0, 18.5), pt(16.0, 18.5)], s);
        }
        Scenario::Stereo => {
            for (x, cx) in [(2.0_f32, 6.25_f32), (15.5, 19.75)] {
                p.rect_stroke(
                    box_r(x, 3.5, 8.5, 19.0),
                    CornerRadius::same(2),
                    s,
                    egui::StrokeKind::Inside,
                );
                p.circle_filled(pt(cx, 8.0), (1.3 * sx).max(1.0), color);
                p.circle_stroke(pt(cx, 16.0), 2.7 * sx.min(sy), s);
            }
        }
        Scenario::HomeTheater => {
            p.rect_stroke(
                box_r(4.0, 4.0, 18.0, 12.0),
                CornerRadius::same(2),
                s,
                egui::StrokeKind::Inside,
            );
            p.line_segment([pt(10.0, 19.0), pt(16.0, 19.0)], s);
            p.line(
                vec![pt(1.0, 16.0), pt(1.0, 22.0), pt(5.0, 22.0), pt(5.0, 19.0)],
                s,
            );
            p.line(
                vec![
                    pt(21.0, 19.0),
                    pt(21.0, 22.0),
                    pt(25.0, 22.0),
                    pt(25.0, 16.0),
                ],
                s,
            );
        }
    }
}

/// Why the Level sound ended by itself, and what to do (AUDIO-1, AUDIO-14).
fn level_end_text(why: flatfield_audio::level::LevelEnd) -> String {
    use flatfield_audio::level::LevelEnd;
    match why {
        LevelEnd::NotHeard => "I can't hear the speakers. Check that:\n\
             • the speakers are on, and picked on Connect\n\
             • the microphone isn't muted, and this app may use it\n\
             • the right microphone input is picked\n\
             Then press Start again."
            .to_string(),
        LevelEnd::TooLoud => "Too loud, so the test sound stopped. Turn your volume well down, \
             then press Start again."
            .to_string(),
        LevelEnd::TimeLimit => {
            "The test sound stopped after 2 minutes. Press Start again when you're ready.".into()
        }
        LevelEnd::Paused => {
            "The test sound stopped because the computer paused. Press Start again.".into()
        }
    }
}

fn room_noise_text(view: &LevelUpdate) -> String {
    let (noise, limit) = room_noise(view);
    if !noise.is_finite() {
        return "Room noise not measured yet".to_string();
    }
    let verdict = if noise > limit { "too loud" } else { "fine" };
    format!("Room noise {noise:.0} dB — {verdict} (limit {limit:.0} dB)")
}

/// Loudest core-band room noise and its limit, dB SPL.
fn room_noise(view: &LevelUpdate) -> (f64, f64) {
    let limit = LEVEL_TARGETS.max_band_spl - LEVEL_TARGETS.min_snr_db;
    let (lo, hi) = flatfield_audio::level::CORE_BAND_HZ;
    let noise = view
        .bands
        .iter()
        .zip(&view.noise_spl)
        .filter(|(f, _)| (lo..=hi).contains(*f))
        .map(|(_, n)| *n)
        .fold(f64::NEG_INFINITY, f64::max);
    (noise, limit)
}

pub(crate) fn card_frame(tokens: &Tokens, pad: i8) -> Frame {
    Frame::new()
        .fill(tokens.surface_card)
        .stroke(Stroke::new(1.0, tokens.border))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin::same(pad))
}

/// The arrival readout, or `None` when it carries no meaning for a person.
///
/// `arrival_s` is the onset of the sweep's response measured against the
/// timing-reference chirp, which plays through the same speaker and mic, so
/// for a single speaker it is zero by construction: what is left is
/// sub-millisecond alignment jitter of either sign ("-0.15 ms"), not a
/// distance, and the real speaker-to-mic delay is not recoverable from it.
/// It is shown only when the reference came from another channel and the
/// difference exceeds 1 ms, as a signed delay of the measured channel.
#[must_use]
pub fn arrival_text(arrival_s: f64) -> Option<String> {
    (arrival_s.abs() >= 1e-3).then(|| format!("{:+.1} ms", arrival_s * 1e3))
}

/// Segmented level meter: one segment per dB from `METER_MIN` to `METER_MAX`,
/// the target window marked with an amber tint, a tick label every 10 dB.
fn draw_level_meter(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    reading: Option<f64>,
    window: (f64, f64),
    compact: bool,
) {
    let w = ui.available_width();
    let bar_h = if compact { 24.0 } else { 32.0 };
    let label_h = 16.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, label_h + bar_h + 20.0), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    let bar = egui::Rect::from_min_size(rect.left_top() + vec2(0.0, label_h + 4.0), vec2(w, bar_h));
    let segs = (METER_MAX - METER_MIN) as usize;
    let gap = 2.0;
    let seg_w = (w - gap * (segs as f32 - 1.0)) / segs as f32;
    let x_of = |db: f64| bar.left() + ((db - METER_MIN) / (METER_MAX - METER_MIN)) as f32 * w;
    let small = egui::FontId::proportional(12.0);
    for k in 0..segs {
        let lo = METER_MIN + k as f64;
        let in_window = lo >= window.0 && lo < window.1;
        let lit = reading.is_some_and(|r| r >= lo + 0.5);
        let color = match (lit, in_window) {
            (true, true) => tokens.accent,
            (true, false) if lo >= window.1 => tokens.text,
            (true, false) => tokens.data_measured,
            (false, true) => tokens.accent_tint,
            (false, false) => tokens.surface_input,
        };
        let x = bar.left() + k as f32 * (seg_w + gap);
        painter.rect_filled(
            egui::Rect::from_min_size(egui::pos2(x, bar.top()), vec2(seg_w, bar_h)),
            CornerRadius::same(2),
            color,
        );
    }
    // Target window label above the meter.
    let mid = x_of(0.5 * (window.0 + window.1));
    painter.text(
        egui::pos2(mid, rect.top()),
        egui::Align2::CENTER_TOP,
        format!("Target {:.0}–{:.0}", window.0, window.1),
        small.clone(),
        tokens.accent_text,
    );
    // Scale.
    let mut db = METER_MIN;
    while db <= METER_MAX {
        let align = if db <= METER_MIN {
            egui::Align2::LEFT_TOP
        } else if db >= METER_MAX {
            egui::Align2::RIGHT_TOP
        } else {
            egui::Align2::CENTER_TOP
        };
        painter.text(
            egui::pos2(x_of(db), bar.bottom() + 4.0),
            align,
            format!("{db:.0}"),
            small.clone(),
            tokens.text_muted,
        );
        db += 10.0;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn arrival_is_hidden_unless_it_means_something() {
        assert_eq!(super::arrival_text(-0.15e-3), None);
        assert_eq!(super::arrival_text(0.0), None);
        assert_eq!(super::arrival_text(0.4e-3), None);
        assert_eq!(super::arrival_text(2.5e-3).as_deref(), Some("+2.5 ms"));
        assert_eq!(super::arrival_text(-2.5e-3).as_deref(), Some("-2.5 ms"));
    }

    use super::*;
    use crate::review::TargetPreset;

    /// 2.3's gap: a UMIK-2 whose volume nothing checks (raw ALSA) reads as uncalibrated
    /// with its margin; where it is checked (PipeWire) the request is exactly main's.
    #[test]
    fn umik2_is_trusted_only_where_its_volume_is_checked() {
        let cal = Calibration::parse_bytes(include_bytes!("../tests/fixtures/umik2_8199999.txt"))
            .unwrap();
        let bands = band_centers(50.0, 20_000.0);
        let req = |checked| {
            level_request_in_bands(
                "o".into(),
                "i".into(),
                0,
                Some(&cal),
                bands.clone(),
                checked,
            )
        };
        let raw = req(false);
        assert_eq!(raw.sensitivity_dbfs_at_94, NOMINAL_SENSITIVITY_DBFS);
        assert!(!raw.needs_full_mic_volume);
        assert_eq!(raw.ear_limit_spl, 79.0);
        let pw = req(true);
        // main (3183701): these two lines, unchanged.
        let main_sens =
            crate::safe_level::trusted_sensitivity(&cal).unwrap_or(NOMINAL_SENSITIVITY_DBFS);
        let main_full = crate::safe_level::needs_full_mic_volume(Some(&cal));
        assert_eq!(pw.sensitivity_dbfs_at_94.to_bits(), main_sens.to_bits());
        assert_eq!(pw.needs_full_mic_volume, main_full);
        assert!(main_full, "a UMIK-2 is trusted on Linux");
        assert_eq!(
            pw.cal_db, raw.cal_db,
            "per-band corrections apply either way"
        );
        assert_eq!(pw.ear_limit_spl, 85.0);
    }
    use flatfield_audio::level::{BandReading, LevelJudge};
    use flatfield_dsp::curves::HouseCurve;

    /// A fake whose device listing can crash once and whose sweeps play until
    /// stopped, then take 150 ms to fall silent.
    struct Stubborn {
        fake: flatfield_audio::FakeBackend,
        crash_listing: AtomicBool,
        playing: Arc<AtomicBool>,
    }

    impl Backend for Stubborn {
        fn devices(&self) -> flatfield_audio::Result<Vec<DeviceInfo>> {
            let crash = self.crash_listing.swap(false, Ordering::SeqCst);
            assert!(!crash, "forced device listing failure");
            self.fake.devices()
        }
        fn play_record(
            &self,
            _: &str,
            _: &str,
            req: flatfield_audio::PlayRecordRequest,
        ) -> flatfield_audio::Result<Capture> {
            self.playing.store(true, Ordering::SeqCst);
            while !req.stop.is_stopped() {
                std::thread::sleep(Duration::from_millis(2));
            }
            std::thread::sleep(Duration::from_millis(150));
            self.playing.store(false, Ordering::SeqCst);
            Ok(Capture {
                samples: Vec::new(),
                input_sample_rate: req.sample_rate,
                output_sample_rate: req.sample_rate,
                playback_start: 0,
                stopped: true,
            })
        }
        fn record(
            &self,
            input: &str,
            req: flatfield_audio::RecordRequest,
        ) -> flatfield_audio::Result<Capture> {
            self.fake.record(input, req)
        }
        fn play_loop(
            &self,
            output: &str,
            input: &str,
            req: flatfield_audio::LoopStreamRequest,
            on_chunk: &mut dyn FnMut(&[f64]),
        ) -> flatfield_audio::Result<()> {
            self.fake.play_loop(output, input, req, on_chunk)
        }
    }

    fn stubborn(crash_listing: bool) -> (Stubborn, Arc<AtomicBool>) {
        let playing = Arc::new(AtomicBool::new(false));
        let fake = flatfield_audio::FakeBackend::delay_gain(240, 0.1);
        let crash_listing = AtomicBool::new(crash_listing);
        let playing2 = Arc::clone(&playing);
        let backend = Stubborn {
            fake,
            crash_listing,
            playing: playing2,
        };
        (backend, playing)
    }

    /// Review 2.5-F2: a device search that crashes says so and offers Try again.
    #[test]
    fn a_crashed_device_search_offers_try_again() {
        let (backend, _) = stubborn(true);
        let mut h = egui_kittest::Harness::builder()
            .build_eframe(move |cc| FlatfieldApp::new(cc, Arc::new(backend), true));
        let start = Instant::now();
        while h.state().devices_loading() {
            assert!(start.elapsed() < Duration::from_secs(5), "stuck looking");
            std::thread::sleep(Duration::from_millis(5));
            h.step();
        }
        assert!(h.state().error_message().is_some());
        assert_eq!(h.state().retry, Some(Retry::Devices));
        let ctx = h.state().repaint_ctx.clone();
        h.state_mut().try_again(&ctx);
        while h.state().devices_loading() {
            std::thread::sleep(Duration::from_millis(5));
            h.step();
        }
        assert!(h.state().error_message().is_none() && !h.state().devices.is_empty());
    }

    /// Review 2.5-F3: closing the window mid-sweep waits until the sound has
    /// stopped and the measurement is saved, at most a second.
    #[test]
    fn closing_the_window_mid_sweep_waits_for_silence_and_the_save() {
        let root = std::env::temp_dir().join(format!("flatfield-close-{}", std::process::id()));
        let (backend, playing) = stubborn(false);
        let mut h = fake_measurement(backend, &root);
        let app = h.state_mut();
        app.ensure_autosave().unwrap();
        let path = app.active_session_path.clone().unwrap();
        let ctx = app.repaint_ctx.clone();
        app.start_spot(&ctx);
        while !playing.load(Ordering::SeqCst) {
            app.poll_spot(&ctx);
            std::thread::sleep(Duration::from_millis(2));
        }
        let closing = Instant::now();
        eframe::App::on_exit(app);
        assert!(closing.elapsed() < Duration::from_millis(1100));
        assert!(!playing.load(Ordering::SeqCst), "still playing");
        assert!(path.is_file() && !work_dir_for(&path).exists(), "not saved");
        std::fs::remove_dir_all(root).unwrap();
    }

    fn fake_measurement(
        backend: impl Backend + 'static,
        root: &Path,
    ) -> egui_kittest::Harness<'static, FlatfieldApp> {
        use crate::safe_level::{Ceiling, HeldBy};
        use flatfield_dsp::push;
        let mut h = egui_kittest::Harness::builder()
            .build_eframe(move |cc| FlatfieldApp::new(cc, Arc::new(backend), true));
        let app = h.state_mut();
        app.start_new_measurement();
        app.devices = app.backend.devices().unwrap();
        let _ = app
            .connected
            .reconcile(&app.devices, &[], app.scenario(), false);
        app.assume_level_reading(crate::safe_level::LevelReading {
            bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
            calibrated: false,
        });
        app.set_countdown_s(0.0);
        app.set_session_store(Some(root.to_path_buf()), None);
        app.screen = Screen::Measure;
        let n = push::centres().len();
        app.set_safe_ceiling(
            ["Left", "Right"]
                .map(|name| Ceiling {
                    label: name.to_string(),
                    db: vec![push::CEILING_DB; n],
                    held_by: vec![HeldBy::Hard; n],
                    probe: push::Limits::new(),
                })
                .to_vec(),
        );
        h
    }

    fn run_measurement(app: &mut FlatfieldApp) {
        let ctx = app.repaint_ctx.clone();
        app.start_spot(&ctx);
        let start = Instant::now();
        while app.is_measuring() {
            assert!(start.elapsed() < Duration::from_secs(120), "spot timed out");
            app.poll_spot(&ctx);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn full_disk_gives_a_plain_message() {
        let err = SessionError::Io(std::io::ErrorKind::StorageFull.into());
        let message = save_error(&err);
        assert!(message.contains("disk is full") && message.contains("try again"));
        assert!(!message.contains("error"));
    }

    #[test]
    fn saves_the_channel_mode_review_choices_and_each_changed_level() {
        use crate::review::ChannelModeChoice;
        let root = std::env::temp_dir().join(format!("flatfield-settings-{}", std::process::id()));
        let mut h = fake_measurement(flatfield_audio::FakeBackend::delay_gain(240, 0.1), &root);
        let app = h.state_mut();
        let mut choices = app.decisions().clone();
        choices.channel_mode = ChannelModeChoice::PerSpeaker;
        choices.bass_db = 2.0;
        choices.treble_tilt_db_per_oct = -0.5;
        choices.correct_up_to_hz = 12_500.0;
        app.review.set_decisions(choices);
        for digital_dbfs in [-28., -25., -25., -22.] {
            app.connected
                .record_level(LevelUpdate {
                    bands: vec![1_000.],
                    noise_spl: vec![30.],
                    level_spl: vec![Some(65.)],
                    t_s: 3.,
                    assessment: Some(flatfield_dsp::level::LevelAssessment {
                        instruction: Instruction::Good,
                        reading_spl: Some(65.0),
                        bands: vec![],
                        usable: true,
                    }),
                    digital_dbfs,
                    quieter_db: 0.0,
                    ended: None,
                })
                .unwrap();
            app.ensure_autosave().unwrap();
        }
        let path = app.active_session_path.clone().unwrap();
        let checkpoint = Session::open(&path).unwrap().session;
        assert_eq!(
            checkpoint.decisions,
            serde_json::to_value(app.decisions()).unwrap()
        );
        let mut changed = app.decisions().clone();
        changed.max_boost_db = 3.0;
        app.review.set_decisions(changed);
        app.finish_autosave();
        let packed = Session::open(&path).unwrap().session;
        assert_eq!(
            packed.decisions,
            serde_json::to_value(app.decisions()).unwrap()
        );
        assert_eq!(packed.manifest.level.as_ref().unwrap().digital_dbfs, -22.);
        assert_eq!(
            packed
                .manifest
                .level_history
                .iter()
                .map(|l| l.digital_dbfs)
                .collect::<Vec<_>>(),
            [-28., -25.]
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unreadable_saved_choices_do_not_open_with_defaults() {
        let root =
            std::env::temp_dir().join(format!("flatfield-bad-settings-{}", std::process::id()));
        let path = root.join("saved.flatfield");
        let mut session =
            Session::new(Manifest::new(ScenarioKind::Laptop, ChannelLayout::stereo()));
        session.decisions = serde_json::json!({"channel_mode":"unreadable"});
        session.save(&path).unwrap();
        let Err(message) = read_session(path) else {
            panic!("opened damaged settings")
        };
        assert!(message.contains("settings"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_sweep_save_never_counts_as_measured() {
        let root = std::env::temp_dir().join(format!("flatfield-sweep-{}", std::process::id()));
        let fake = flatfield_audio::FakeBackend::delay_gain(240, 0.1);
        let mut h = fake_measurement(fake, &root);
        let app = h.state_mut();
        app.ensure_autosave().unwrap();
        let path = app.active_session_path.clone().unwrap();
        // No new file can be made in a read-only folder.
        use std::os::unix::fs::PermissionsExt as _;
        let captures = work_dir_for(&path).join("captures");
        let mode = |m| std::fs::Permissions::from_mode(m);
        std::fs::set_permissions(&captures, mode(0o555)).unwrap();
        run_measurement(app);
        assert_eq!(app.measured_spots(), 0);
        assert!(app.error_message().unwrap().contains("save"));
        assert_eq!(app.retry, Some(Retry::Measure));
        assert!(Session::open(&path).unwrap().session.captures.is_empty());
        std::fs::set_permissions(&captures, mode(0o755)).unwrap();
        app.finish_autosave();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_partial_round_is_saved_but_does_not_change_reopened_curves_or_limits() {
        use flatfield_dsp::sim::Rng;
        use flatfield_dsp::{sweep::Sweep, timing::StimulusPlan};
        let _pool_guard = crate::review::pool_test_read();
        let root = std::env::temp_dir().join(format!("flatfield-partial-{}", std::process::id()));
        let saved = Arc::new(OnceLock::<PathBuf>::new());
        let path_in_loop = Arc::clone(&saved);
        let observed = Arc::new(OnceLock::new());
        let seen = Arc::clone(&observed);
        let count = AtomicUsize::new(0);
        let fake = flatfield_audio::FakeBackend::with_closure(move |played| {
            let k = count.fetch_add(1, Ordering::SeqCst);
            // A delayed loopback. Make the extra Left sweep 3 dB quieter so
            // including it in the saved curve would be easy to detect (6 dB is a
            // volume change: the sweep guard ends the run there).
            let gain = if k == 3 { 0.0708 } else { 0.1 };
            let mut y = vec![0.0; 240];
            y.extend(played.iter().map(|s| gain * s));
            if k >= 4 {
                if k == 4 {
                    let s = Session::open(path_in_loop.get().unwrap()).unwrap().session;
                    seen.set(s.manifest.unfinished).unwrap();
                }
                // The timing chirp is obscured on every retry of Right in round 2.
                let base = MeasureRequest::new("out", "in");
                let sweep = Sweep::new(base.preset.params(48_000.0, 1.0));
                let plan = StimulusPlan::new(
                    1,
                    0,
                    0,
                    &sweep,
                    &RefParams::default_at(48_000.0),
                    base.tail_s,
                );
                let mut noise = Rng::new(k as u64);
                for sample in y.iter_mut().take(plan.sweep_pos) {
                    *sample += noise.gaussian();
                }
            }
            y
        });
        let mut h = fake_measurement(fake, &root);
        let app = h.state_mut();
        app.ensure_autosave().unwrap();
        let path = app.active_session_path.clone().unwrap();
        saved.set(path.clone()).unwrap();
        run_measurement(app);
        assert_eq!(app.error_message(), None);
        let pending = observed.get().unwrap();
        assert_eq!(pending.len(), 4);
        assert_eq!(
            (pending[3].target_label.as_str(), pending[3].take),
            ("Left", 2)
        );
        assert_eq!(app.loop_view_of(0).unwrap().rounds, 1);
        let live = app.spot_measurement(0).unwrap().clone();
        let learned = app.decisions().proven.clone();
        assert!(!learned.is_empty());
        let checkpoint = Session::open(&path).unwrap().session;
        assert_eq!(checkpoint.captures.len(), 3);
        assert!(checkpoint.captures.iter().all(|c| c.entry.take == 1));
        let d: Decisions = serde_json::from_value(checkpoint.decisions).unwrap();
        assert_eq!(d.proven, learned);
        app.finish_autosave();
        app.open_session(&path);
        assert_eq!(app.error_message(), None);
        assert_eq!(app.decisions().proven, learned);
        let after = app.spot_measurement(0).unwrap();
        assert_eq!(after.curves.len(), live.curves.len());
        for (a, b) in live.curves.iter().zip(&after.curves) {
            assert_eq!(a.label, b.label);
            assert_eq!(a.curve.uncalibrated_db.len(), b.curve.uncalibrated_db.len());
            for (x, y) in a.curve.uncalibrated_db.iter().zip(&b.curve.uncalibrated_db) {
                assert!(
                    (x - y).abs() < 0.1,
                    "{} differs by {} dB after reopening",
                    a.label,
                    x - y
                );
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cannot_start_a_measurement_without_its_save_folder() {
        let root = std::env::temp_dir().join(format!("flatfield-denied-{}", std::process::id()));
        std::fs::write(&root, "not a folder").unwrap();
        let mut h = egui_kittest::Harness::builder().build_eframe(|cc| {
            FlatfieldApp::new(
                cc,
                Arc::new(flatfield_audio::FakeBackend::delay_gain(240, 0.1)),
                true,
            )
        });
        let app = h.state_mut();
        app.start_new_measurement();
        app.devices = app.backend.devices().unwrap();
        let _ = app
            .connected
            .reconcile(&app.devices, &[], app.scenario(), false);
        app.assume_level_reading(crate::safe_level::LevelReading {
            bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
            calibrated: false,
        });
        app.set_session_store(Some(root.clone()), None);
        app.start_spot(&app.repaint_ctx.clone());
        std::fs::remove_file(&root).unwrap();
        assert!(!app.is_measuring());
        assert_eq!(app.measured_spots(), 0);
        assert!(app.error_message().unwrap().contains("save"));
        assert_eq!(app.retry, Some(Retry::Measure));
    }

    #[test]
    fn packing_failure_offers_retry_and_keeps_the_autosave() {
        let root = std::env::temp_dir().join(format!("flatfield-retry-{}", std::process::id()));
        let path = root.join("retry.flatfield");
        let mut h = egui_kittest::Harness::builder().build_eframe(|cc| {
            FlatfieldApp::new(
                cc,
                Arc::new(flatfield_audio::FakeBackend::delay_gain(240, 0.1)),
                true,
            )
        });
        let app = h.state_mut();
        let auto = AutosaveSession::create(&path, app.build_session_manifest()).unwrap();
        app.active_session_path = Some(path.clone());
        app.autosave = Some(Arc::new(Mutex::new(auto)));
        std::fs::create_dir(&path).unwrap(); // Prevent promotion of the packed file.
        app.start_packing();
        // The worker can finish after the person has already started another measurement.
        app.start_new_measurement();
        app.wait_for_packing(None);
        assert!(app.error_message().unwrap().contains("save"));
        assert!(app.retry.is_some());
        assert!(Session::open(work_dir_for(&path)).is_ok());
        std::fs::remove_dir(&path).unwrap();
        app.try_again(&app.repaint_ctx.clone());
        app.wait_for_packing(None);
        assert!(path.is_file());
        assert!(app.active_session_path.is_none());
        assert!(!work_dir_for(&path).exists());
        assert!(app.error_message().is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stereo_requires_a_pair_even_when_the_sub_plays_with_it() {
        let mut h = egui_kittest::Harness::builder().build_eframe(|cc| {
            FlatfieldApp::new(
                cc,
                Arc::new(flatfield_audio::FakeBackend::delay_gain(240, 0.1)),
                true,
            )
        });
        let app = h.state_mut();
        app.start_new_measurement();
        app.kind = ScenarioKind::StereoRoom;
        app.sub_count = Some(1);
        app.screen = Screen::Connect;
        app.devices = app.backend.devices().unwrap();
        let sc = app.scenario();
        app.connected.reconcile(&app.devices, &[], sc, false);
        let output = app.devices.iter().position(|d| d.is_output).unwrap();
        for channels in [2, 8, 1] {
            app.devices[output].max_channels = channels;
            assert_eq!(app.primary().unwrap().1, channels >= 2);
            if channels >= 2 {
                assert_eq!(
                    app.spot_channels()
                        .iter()
                        .map(|c| c.index)
                        .collect::<Vec<_>>(),
                    [0, 1]
                );
            }
        }
        assert_eq!(app.level_bands().first(), Some(&31.5));
        assert!(app.device_hint().contains("two channels"));
    }

    /// Flat speaker reading `level` dB SPL in every band over a quiet room.
    fn judge_flat(level: f64) -> Instruction {
        let readings: Vec<BandReading> = band_centers(50.0, 20_000.0)
            .into_iter()
            .map(|fc| BandReading {
                center_hz: fc,
                level_spl: level,
                noise_spl: 25.0,
            })
            .collect();
        LevelJudge::new(LEVEL_TARGETS).assess(&readings).instruction
    }

    /// A session on disk of `kind`, opened in a fresh app with its own folders.
    fn opened(
        path: &std::path::Path,
        dir: &std::path::Path,
    ) -> egui_kittest::Harness<'static, FlatfieldApp> {
        let backend = Arc::new(flatfield_audio::FakeBackend::delay_gain(240, 0.1));
        let sessions = dir.join("sessions");
        let recents = RecentSessions::at(dir.join("recent.json"));
        let mut h = egui_kittest::Harness::builder().build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, backend, true);
            a.set_session_store(Some(sessions), Some(recents));
            a
        });
        h.state_mut().open_session(path);
        assert_eq!(h.state().error_message(), None);
        h
    }

    /// Fault 38: a Stereo room session reopened and saved again is stored as Stereo
    /// room (not Desktop, which shares its measuring steps), and its export is named
    /// for a Stereo room; a Desktop session stays Desktop even with the Harman room
    /// sound chosen.
    #[test]
    fn session_kind_survives_save_reopen_save() {
        let dir =
            std::env::temp_dir().join(format!("flatfield-app-session-kind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        for (kind, title) in [
            (ScenarioKind::StereoRoom, "Stereo room"),
            (ScenarioKind::Desktop, "Desktop speakers"),
            (ScenarioKind::DesktopWorkstation, "Desktop workstation"),
            (ScenarioKind::Stereo, "Stereo"),
            (ScenarioKind::Car, "Car"),
            (ScenarioKind::Van, "Van"),
        ] {
            let first = dir.join(format!("{kind:?}-1.flatfield"));
            Session::new(Manifest::new(kind, ChannelLayout::stereo()))
                .save(&first)
                .expect("save");
            let mut path = first;
            for round in 2..4 {
                let mut h = opened(&path, &dir);
                let app = h.state_mut();
                let mut d = app.decisions().clone();
                d.target = TargetPreset::from_curve(HouseCurve::HarmanRoom);
                app.set_decisions(d);
                assert_eq!(app.scenario(), Scenario::Stereo);
                let name = app.export_state().name().to_string();
                assert!(name.ends_with(title), "{kind:?}: export named {name:?}");
                // Saved again as a new file, from what the app holds.
                let manifest = app.build_session_manifest();
                assert_eq!(manifest.scenario, kind, "round {round}");
                path = dir.join(format!("{kind:?}-{round}.flatfield"));
                Session::new(manifest).save(&path).expect("save again");
                assert_eq!(
                    Session::open(&path)
                        .expect("reopen")
                        .session
                        .manifest
                        .scenario,
                    kind
                );
            }
            // Starting afresh offers what the picker shows, and saves that.
            let mut h = opened(&path, &dir);
            h.state_mut().start_new_measurement();
            assert_eq!(
                h.state().build_session_manifest().scenario,
                ScenarioKind::Stereo
            );
            assert!(h.state().export_state().name().ends_with("Stereo"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The window drawn on the meter and the Good decision are the same
    /// thing: every reading inside it says Good, none outside does.
    #[test]
    fn drawn_target_window_is_exactly_the_good_range() {
        let (lo, hi) = level_window();
        assert!((hi - lo - 2.0 * LEVEL_GOOD_DB).abs() < 1e-9);
        for k in 0..=200 {
            let level = 60.03 + f64::from(k) * 0.1;
            let good = judge_flat(level) == Instruction::Good;
            let inside = level >= lo && level <= hi;
            assert_eq!(good, inside, "{level} dB: good={good} inside={inside}");
        }
    }
}

#[cfg(test)]
mod louder_tests {
    use super::*;

    /// The levels tried when nothing under `heard_at` dBFS is heard.
    fn tried(from: f64, max: f64, heard_at: f64) -> (Vec<f64>, bool, Option<f64>) {
        let (mut levels, louder) = (Vec::new(), Mutex::new(None));
        let heard = louder_until_heard(from, max, &StopHandle::new(), &louder, |level| {
            levels.push(level);
            if level >= heard_at {
                Ok(())
            } else {
                Err(MeasureError::Timing(TimingError::RefNotFound))
            }
        })
        .is_ok();
        let said = *louder.lock().unwrap();
        (levels, heard, said)
    }

    #[test]
    fn louder_in_6_db_steps_and_never_past_the_safe_level() {
        // Heard at once: one try, nothing to say.
        assert_eq!(tried(-28.0, -10.0, -30.0), (vec![-28.0], true, None));
        // Heard only 6 and 12 dB louder.
        assert_eq!(
            tried(-28.0, -10.0, -23.0),
            (vec![-28.0, -22.0], true, Some(-22.0))
        );
        assert_eq!(
            tried(-28.0, -10.0, -17.0),
            (vec![-28.0, -22.0, -16.0], true, Some(-16.0))
        );
        // Never heard: ends on the safe level itself, and nothing above it.
        assert_eq!(
            tried(-28.0, -13.0, 0.0),
            (vec![-28.0, -22.0, -16.0, -13.0], false, Some(-13.0))
        );
        // No room: one try.
        assert_eq!(tried(-11.0, -11.0, 0.0), (vec![-11.0], false, None));
    }

    #[test]
    fn other_errors_and_a_stop_are_not_tried_louder() {
        let louder = Mutex::new(None);
        let mut n = 0;
        let r: Result<(), _> =
            louder_until_heard(-28.0, -10.0, &StopHandle::new(), &louder, |_| {
                n += 1;
                Err(MeasureError::SolveFailed)
            });
        assert_eq!((r, n), (Err(MeasureError::SolveFailed), 1));
        let stop = StopHandle::new();
        stop.stop();
        let r: Result<(), _> = louder_until_heard(-28.0, -10.0, &stop, &louder, |_| {
            n += 1;
            Err(MeasureError::Timing(TimingError::RefNotFound))
        });
        assert!(r.is_err());
        assert_eq!(n, 2);
    }

    #[test]
    fn session_filename_uses_local_timestamp_while_manifest_stays_utc() {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()) as i64;
        let expected_hm = crate::export_step::local_timestamp_hm(secs);
        assert_eq!(
            session_filename_at(secs, ScenarioKind::Laptop),
            format!("{expected_hm} Laptop.flatfield")
        );
        let manifest = Manifest::new(ScenarioKind::Laptop, ChannelLayout::stereo());
        assert!(
            manifest.created_at.ends_with('Z'),
            "manifest created_at must remain ISO-8601 UTC: {}",
            manifest.created_at
        );
    }
}
