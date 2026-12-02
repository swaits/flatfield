//! Main Flatfield M1 eframe application.

use crate::icons::{
    StepKind, paint_brand_mark, paint_status_dot, paint_step_indicator, paint_stop_glyph,
    paint_theme_glyph, paint_warn_glyph,
};
use crate::plot::{MeasuredCurve, draw_response_plot};
use crate::theme::{
    CARD_GUTTER, CARD_PADDING, MIN_HIT_TARGET, PRIMARY_BTN_HEIGHT, PRIMARY_BTN_MIN_WIDTH,
    RADIUS_CARD, RADIUS_CHIP, RAIL_COLLAPSE_BREAKPOINT, RAIL_COLLAPSED_WIDTH, RAIL_WIDTH, SPACE_MD,
    SPACE_SM, SPACE_XS, ThemeMode, Tokens, apply_theme, apply_theme_to_ui, heading_style,
    install_fonts, readout_style, readout_xl_style,
};
use egui::{
    Align, Color32, ComboBox, CornerRadius, DragValue, Frame, Key, Layout, Margin, RichText,
    ScrollArea, Stroke, TextStyle, Vec2, vec2,
};
use flatfield_audio::level::band_centers;
use flatfield_audio::safety::DEFAULT_CEILING_DBFS;
use flatfield_audio::{
    AudioError, Backend, DEFAULT_LEVEL_DBFS, DeviceInfo, Exclusive, Instruction, LevelOutcome,
    LevelRequest, LevelTargets, LevelUpdate, MeasureError, MeasureRequest, MeasureResult,
    NOMINAL_SENSITIVITY_DBFS, StopHandle, SweepPreset, measure, run_level,
};
use flatfield_cal::Calibration;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
use std::time::Duration;

const MIN_LEVEL_DBFS: f64 = -80.0;

#[derive(Clone, Debug)]
struct LoadedCalibration {
    file_name: String,
    cal: Calibration,
}

#[derive(Clone, Debug)]
pub struct CompletedMeasurement {
    pub result: MeasureResult,
    pub curve: MeasuredCurve,
}

struct ActiveMeasure {
    stop: StopHandle,
    outcome: Arc<Mutex<Option<Result<CompletedMeasurement, MeasureError>>>>,
}

/// Which wizard screen is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Devices,
    Level,
    Measure,
}

#[derive(Default)]
struct LevelShared {
    latest: Option<LevelUpdate>,
    done: Option<Result<LevelOutcome, AudioError>>,
}

struct ActiveLevel {
    stop: StopHandle,
    shared: Arc<Mutex<LevelShared>>,
    /// Stopped because the person pressed Continue (not Stop / Esc).
    continue_after: bool,
}

/// "Good" means the reading is within this many dB of the target. The drawn
/// target window and the Good decision both use it (no hysteresis band that
/// makes a reading inside the window say "turn it up").
const LEVEL_GOOD_DB: f64 = 1.0;
/// Level-step targets for the M1 (laptop) scenario.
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
    let mut req = LevelRequest::new(output_device, input_device);
    req.output_channel = output_channel;
    req.bands = band_centers(50.0, 20_000.0);
    req.targets = LEVEL_TARGETS;
    req.sensitivity_dbfs_at_94 = cal
        .and_then(Calibration::sensitivity_dbfs_at_94)
        .unwrap_or(NOMINAL_SENSITIVITY_DBFS);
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
type DeviceSlot = Arc<Mutex<Option<Result<Vec<DeviceInfo>, AudioError>>>>;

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

/// Top-level `eframe::App` state for Flatfield M1.
pub struct FlatfieldApp {
    backend: Arc<dyn Backend>,
    is_fake_audio: bool,
    theme_mode: ThemeMode,
    devices: Vec<DeviceInfo>,
    selected_output: Option<String>,
    selected_input: Option<String>,
    output_channel: usize,
    level_dbfs: f64,
    calibration: Option<LoadedCalibration>,
    active_measure: Option<ActiveMeasure>,
    last_measurement: Option<CompletedMeasurement>,
    error_message: Option<String>,
    pending_file_pick: Option<FilePickFuture>,
    screen: Screen,
    active_level: Option<ActiveLevel>,
    level_view: Option<LevelUpdate>,
    level_setting: Option<LevelUpdate>,
    level_note: Option<String>,
    /// Result slot of a device enumeration running on a background thread.
    pending_devices: Option<DeviceSlot>,
    /// "EasyEffects is on — ..." once the backend verified the bypass.
    effects_note: Option<String>,
    repaint_ctx: egui::Context,
    /// What the error banner's "Try again" button repeats.
    retry: Option<Retry>,
}

/// The action an error banner's "Try again" button repeats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Retry {
    Devices,
    Level,
    Measure,
}

impl FlatfieldApp {
    /// Construct the app with an injected audio [`Backend`] (real or fake).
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
            selected_output: None,
            selected_input: None,
            output_channel: 0,
            level_dbfs: DEFAULT_LEVEL_DBFS,
            calibration: None,
            active_measure: None,
            last_measurement: None,
            error_message: None,
            pending_file_pick: None,
            screen: Screen::Measure,
            active_level: None,
            level_view: None,
            level_setting: None,
            level_note: None,
            pending_devices: None,
            effects_note: None,
            repaint_ctx: cc.egui_ctx.clone(),
        };
        app.refresh_devices();
        app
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

    /// Whether a measurement is currently playing/recording.
    #[must_use]
    pub fn is_measuring(&self) -> bool {
        self.active_measure.is_some()
    }

    /// Current wizard screen.
    #[must_use]
    pub fn screen(&self) -> Screen {
        self.screen
    }

    /// Switch screens (ignored while sound is playing).
    pub fn set_screen(&mut self, screen: Screen) {
        if !self.is_playing() {
            self.screen = screen;
        }
    }

    /// Whether the level test sound is playing.
    #[must_use]
    pub fn is_level_running(&self) -> bool {
        self.active_level.is_some()
    }

    /// Whether any sound is playing (measurement or level test).
    #[must_use]
    pub fn is_playing(&self) -> bool {
        self.is_measuring() || self.is_level_running()
    }

    /// Latest live level reading, if any.
    #[must_use]
    pub fn level_view(&self) -> Option<&LevelUpdate> {
        self.level_view.as_ref()
    }

    /// The level setting noted when the person pressed Continue (for Verify).
    #[must_use]
    pub fn level_setting(&self) -> Option<&LevelUpdate> {
        self.level_setting.as_ref()
    }

    /// Digital playback level Measure will use (dBFS).
    #[must_use]
    pub fn level_dbfs(&self) -> f64 {
        self.level_dbfs
    }

    /// Most recent completed measurement, if any.
    #[must_use]
    pub fn last_measurement(&self) -> Option<&CompletedMeasurement> {
        self.last_measurement.as_ref()
    }

    /// Current plain-language error banner text, if any.
    #[must_use]
    pub fn error_message(&self) -> Option<&str> {
        self.error_message.as_deref()
    }

    fn show_error(&mut self, msg: String, retry: Option<Retry>) {
        self.error_message = Some(msg);
        self.retry = retry;
    }

    /// Repeat what failed (the error banner's "Try again").
    fn try_again(&mut self, ctx: &egui::Context) {
        let Some(retry) = self.retry.take() else {
            return;
        };
        self.error_message = None;
        match retry {
            Retry::Devices => self.refresh_devices(),
            Retry::Level => {
                self.screen = Screen::Level;
                self.start_level(ctx);
            }
            Retry::Measure => {
                self.screen = Screen::Measure;
                self.start_measurement(ctx);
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

    /// One line under the device pickers saying why these were chosen and
    /// what is next.
    fn device_hint(&self) -> String {
        if self.devices_loading() && self.devices.is_empty() {
            return "Looking for your speakers and microphone…".to_string();
        }
        let Some(input) = self.selected_input.as_deref() else {
            return "No microphone found. Plug in your UMIK, then press Refresh.".to_string();
        };
        let mic = self.label_of(input, true);
        if !self.selected_input_is_umik() {
            return format!(
                "Using the {mic}. For accurate results plug in a UMIK measurement microphone \
                 and press Refresh."
            );
        }
        let model = mic.trim_end_matches(" measurement microphone");
        if self.calibration.is_some() {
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
                let is_mic = self.selected_input.as_deref() == Some(name.as_str());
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
            // Already plain, with what to do; never measured.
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
            return;
        }
        let slot = Arc::new(Mutex::new(None));
        self.pending_devices = Some(Arc::clone(&slot));
        let backend = Arc::clone(&self.backend);
        let ctx = self.repaint_ctx.clone();
        std::thread::spawn(move || {
            let res = backend.devices();
            if let Ok(mut g) = slot.lock() {
                *g = Some(res);
            }
            ctx.request_repaint();
        });
    }

    fn poll_devices(&mut self) {
        let Some(slot) = &self.pending_devices else {
            return;
        };
        let done = slot.lock().ok().and_then(|mut g| g.take());
        let Some(res) = done else {
            return;
        };
        self.pending_devices = None;
        match res {
            Ok(devs) => {
                self.devices = devs;
                self.effects_note = self.backend.effects_note();
                self.reconcile_selected_devices();
            }
            // The sound server is there but its routes can't be checked:
            // nothing is listed or selected, so nothing can be measured.
            // The message is already plain, with what to do.
            Err(AudioError::NotDirect(msg)) => {
                self.devices.clear();
                self.selected_output = None;
                self.selected_input = None;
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
    }

    fn reconcile_selected_devices(&mut self) {
        let outputs: Vec<&DeviceInfo> = self.devices.iter().filter(|d| d.is_output).collect();
        let inputs: Vec<&DeviceInfo> = self.devices.iter().filter(|d| d.is_input).collect();

        let keep_out = self
            .selected_output
            .as_ref()
            .is_some_and(|name| outputs.iter().any(|d| &d.name == name));
        if !keep_out {
            // The laptop's own speakers are the obvious first choice (M1).
            self.selected_output = outputs
                .iter()
                .find(|d| d.plain_name(false) == "Built-in speakers")
                .or_else(|| outputs.iter().find(|d| d.is_default_output))
                .or_else(|| outputs.first())
                .map(|d| d.name.clone());
        }

        let keep_in = self
            .selected_input
            .as_ref()
            .is_some_and(|name| inputs.iter().any(|d| &d.name == name));
        if !keep_in {
            // Prefer UMIK measurement mic (SPEC §4 step 2).
            self.selected_input = inputs
                .iter()
                .find(|d| d.is_measurement_mic)
                .or_else(|| inputs.iter().find(|d| d.is_default_input))
                .or_else(|| inputs.first())
                .map(|d| d.name.clone());
        }

        let max_ch = self.selected_output_max_channels();
        if self.output_channel >= max_ch {
            self.output_channel = 0;
        }
    }

    fn selected_output_max_channels(&self) -> usize {
        self.selected_output
            .as_ref()
            .and_then(|name| self.devices.iter().find(|d| d.is_output && &d.name == name))
            .map(|d| d.max_channels.max(1) as usize)
            .unwrap_or(2)
    }

    fn selected_input_is_umik(&self) -> bool {
        self.selected_input
            .as_ref()
            .and_then(|name| self.devices.iter().find(|d| d.is_input && &d.name == name))
            .is_some_and(|d| d.is_measurement_mic)
    }

    fn selected_input_rate_text(&self) -> Option<String> {
        let name = self.selected_input.as_deref()?;
        let dev = self.devices.iter().find(|d| d.is_input && d.name == name)?;
        dev.default_input_config.as_ref().map(|c| {
            format!(
                "{} · {} kHz",
                dev.plain_name(true),
                c.sample_rate as f64 / 1000.0
            )
        })
    }

    /// Load and parse a calibration file from raw bytes (used by drag-drop, picker, and tests).
    pub fn load_cal_bytes(&mut self, file_name: &str, bytes: &[u8]) {
        match Calibration::parse_bytes(bytes) {
            Ok(cal) => {
                self.error_message = None;
                self.calibration = Some(LoadedCalibration {
                    file_name: file_name.to_string(),
                    cal,
                });
                if let Some(m) = &mut self.last_measurement {
                    let cal_ref = self.calibration.as_ref().map(|c| &c.cal);
                    m.curve.apply_calibration(cal_ref);
                }
            }
            Err(err) => {
                self.error_message = Some(format!(
                    "Couldn't load calibration file ({file_name}): {err}"
                ));
            }
        }
    }

    fn clear_calibration(&mut self) {
        self.calibration = None;
        if let Some(m) = &mut self.last_measurement {
            m.curve.apply_calibration(None);
        }
    }

    fn start_measurement(&mut self, ctx: &egui::Context) {
        if self.active_measure.is_some() {
            return;
        }
        let Some(output_device) = self.selected_output.clone() else {
            self.show_error(
                "No speaker output is selected. Pick one on the Devices page.".to_string(),
                None,
            );
            return;
        };
        let Some(input_device) = self.selected_input.clone() else {
            self.show_error(
                "No microphone found. Plug in the UMIK, then press Try again.".to_string(),
                Some(Retry::Devices),
            );
            return;
        };

        self.error_message = None;
        self.retry = None;
        let stop = StopHandle::new();
        let clamped_level = self.level_dbfs.clamp(MIN_LEVEL_DBFS, DEFAULT_CEILING_DBFS);
        self.level_dbfs = clamped_level;

        let mut req = MeasureRequest::new(output_device, input_device);
        req.output_channel = self.output_channel;
        req.ref_channel = self.output_channel;
        req.level_dbfs = clamped_level;
        req.ceiling_dbfs = DEFAULT_CEILING_DBFS;
        req.preset = SweepPreset::Laptop;
        req.stop = stop.clone();

        let cal_snapshot = self.calibration.as_ref().map(|c| c.cal.clone());
        let outcome = Arc::new(Mutex::new(None));
        let outcome_tx = Arc::clone(&outcome);
        let backend = Arc::clone(&self.backend);
        let ctx_clone = ctx.clone();

        std::thread::spawn(move || {
            let res = measure(&*backend, req).map(|result| {
                let curve = MeasuredCurve::from_ir(&result.ir, cal_snapshot.as_ref());
                CompletedMeasurement { result, curve }
            });
            if let Ok(mut guard) = outcome_tx.lock() {
                *guard = Some(res);
            }
            ctx_clone.request_repaint();
        });

        self.active_measure = Some(ActiveMeasure { stop, outcome });
        ctx.request_repaint();
    }

    fn trigger_stop(&self) {
        if let Some(active) = &self.active_measure {
            active.stop.stop();
        }
        if let Some(active) = &self.active_level {
            active.stop.stop();
        }
    }

    fn start_level(&mut self, ctx: &egui::Context) {
        if self.is_playing() {
            return;
        }
        let Some(output_device) = self.selected_output.clone() else {
            self.show_error(
                "No speaker output is selected. Pick one on the Devices page.".to_string(),
                None,
            );
            return;
        };
        let Some(input_device) = self.selected_input.clone() else {
            self.show_error(
                "No microphone found. Plug in the UMIK, then press Try again.".to_string(),
                Some(Retry::Devices),
            );
            return;
        };
        self.error_message = None;
        self.retry = None;
        self.level_note = None;
        self.level_view = None;

        let mut req = level_request(
            output_device,
            input_device,
            self.output_channel,
            self.calibration.as_ref().map(|c| &c.cal),
        );
        // The noise plays on every channel of the device at the same level
        // (both laptop speakers), so the level is the real listening level.
        req.output_channels = (0..self.selected_output_max_channels().min(8)).collect();
        let stop = req.stop.clone();
        let shared = Arc::new(Mutex::new(LevelShared::default()));
        let tx = Arc::clone(&shared);
        let backend = Arc::clone(&self.backend);
        let ctx_clone = ctx.clone();
        std::thread::spawn(move || {
            let res = run_level(&*backend, req, &mut |u| {
                if let Ok(mut g) = tx.lock() {
                    g.latest = Some(u.clone());
                }
                ctx_clone.request_repaint();
            });
            if let Ok(mut g) = tx.lock() {
                g.done = Some(res);
            }
            ctx_clone.request_repaint();
        });
        self.active_level = Some(ActiveLevel {
            stop,
            shared,
            continue_after: false,
        });
        ctx.request_repaint();
    }

    /// Note the current setting and move on to Measure at the same digital level.
    fn continue_to_measure(&mut self) {
        if let Some(active) = &mut self.active_level {
            active.continue_after = true;
            active.stop.stop();
        } else if let Some(view) = self.level_view.clone() {
            self.level_dbfs = view.digital_dbfs;
            self.level_setting = Some(view);
            self.screen = Screen::Measure;
        }
    }

    fn poll_level(&mut self, ctx: &egui::Context) {
        let Some(active) = &self.active_level else {
            return;
        };
        let (latest, done) = match active.shared.lock() {
            Ok(mut g) => (g.latest.take(), g.done.take()),
            Err(_) => (None, None),
        };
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
                self.level_view = Some(out.last.clone());
                if continue_after {
                    self.level_dbfs = out.last.digital_dbfs;
                    self.level_setting = Some(out.last);
                    self.screen = Screen::Measure;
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

    fn poll_background(&mut self, ctx: &egui::Context) {
        self.poll_devices();
        self.poll_level(ctx);
        if let Some(active) = &self.active_measure {
            let finished = active
                .outcome
                .lock()
                .ok()
                .and_then(|mut guard| guard.take());
            if let Some(res) = finished {
                self.active_measure = None;
                match res {
                    Ok(completed) => {
                        self.error_message = None;
                        self.last_measurement = Some(completed);
                    }
                    Err(MeasureError::Stopped) => {
                        self.error_message = Some("Measurement stopped.".to_string());
                    }
                    Err(err) => {
                        let msg = self.plain_error(&err);
                        self.show_error(msg, Some(Retry::Measure));
                    }
                }
            } else {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
        }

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

                // Wizard steps.
                let has_devices = self.selected_output.is_some() && self.selected_input.is_some();
                let has_measurement = self.last_measurement.is_some();

                for step in StepKind::ALL {
                    let enabled = step.enabled_in_m1();
                    let target_screen = match step {
                        StepKind::Devices => Some(Screen::Devices),
                        StepKind::Level => Some(Screen::Level),
                        StepKind::Measure => Some(Screen::Measure),
                        _ => None,
                    };
                    let active = target_screen == Some(self.screen);
                    let completed = match step {
                        StepKind::Devices => has_devices && has_measurement,
                        StepKind::Level => self.level_setting.is_some(),
                        StepKind::Measure => has_measurement && !self.is_measuring(),
                        _ => false,
                    };

                    let row_fill = if active {
                        tokens.accent_tint
                    } else {
                        Color32::TRANSPARENT
                    };
                    let row_stroke = if active {
                        Stroke::new(1.0, tokens.accent)
                    } else {
                        Stroke::NONE
                    };
                    let text_color = if active || enabled {
                        tokens.text
                    } else {
                        tokens.text_muted.gamma_multiply(0.6)
                    };

                    // The whole row is the click target, registered up front so
                    // the very first click lands (no one-frame sense delay).
                    let row_h = 40.0;
                    let row_w = ui.available_width();
                    let sense = if target_screen.is_some() {
                        egui::Sense::click()
                    } else {
                        egui::Sense::hover()
                    };
                    let (rect, resp) = ui.allocate_exact_size(vec2(row_w, row_h), sense);
                    if collapsed {
                        // Expanded rows are named by their visible label.
                        resp.widget_info(|| {
                            egui::WidgetInfo::labeled(egui::Role::Button, enabled, step.label())
                        });
                    }
                    let fill = if active {
                        row_fill
                    } else if resp.hovered() && target_screen.is_some() {
                        tokens.border.gamma_multiply(0.25)
                    } else {
                        Color32::TRANSPARENT
                    };
                    ui.painter().rect(
                        rect,
                        CornerRadius::same(RADIUS_CARD),
                        fill,
                        row_stroke,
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
                            paint_step_indicator(ui, 18.0, active, completed, enabled, tokens);
                            if !collapsed {
                                ui.add_space(4.0);
                                ui.label(RichText::new(step.label()).color(text_color));
                            }
                        },
                    );

                    if let Some(target) = target_screen {
                        if resp.clicked() {
                            self.set_screen(target);
                        }
                    } else if !enabled {
                        resp.on_hover_text("Available in a later milestone");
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
            Screen::Devices => (
                "Choose devices",
                "Pick the speaker output and the microphone, and load the mic's calibration file."
                    .to_string(),
            ),
            Screen::Level => (
                "Set the volume",
                "Turn your own volume control while the test sound plays. The app never changes it."
                    .to_string(),
            ),
            Screen::Measure => (
                "Measure response",
                if let Some(rate_info) = self.selected_input_rate_text() {
                    format!("Nearfield sweep · 50 Hz–20 kHz · {rate_info}")
                } else {
                    "Single-channel nearfield sweep · 50 Hz–20 kHz".to_string()
                },
            ),
        };
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new(title).heading().color(tokens.text));
                ui.label(
                    RichText::new(subtitle)
                        .text_style(if compact {
                            TextStyle::Small
                        } else {
                            TextStyle::Body
                        })
                        .color(tokens.text_muted),
                );
            });

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.is_playing() {
                    let resp = ui.allocate_response(vec2(140.0, 38.0), egui::Sense::click());
                    resp.widget_info(|| {
                        egui::WidgetInfo::labeled(egui::Role::Button, true, "Stop sound")
                    });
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
                        "Stop sound",
                        egui::FontId::new(14.0, egui::FontFamily::Name("semibold".into())),
                        tokens.danger,
                    );
                    if resp.clicked() {
                        self.trigger_stop();
                    }
                }
            });
        });
    }

    fn draw_devices_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        tokens: &Tokens,
        compact: bool,
    ) {
        let pad = if compact { 12 } else { CARD_PADDING as i8 };
        let is_measuring = self.is_measuring();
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
        let max_channels = self.selected_output_max_channels();
        let input_is_umik = self.selected_input_is_umik();

        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            // Card title row.
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Devices & calibration")
                        .text_style(heading_style())
                        .color(tokens.text),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let refresh = egui::Button::new(
                        RichText::new("Refresh")
                            .text_style(TextStyle::Small)
                            .color(tokens.text),
                    )
                    .min_size(vec2(72.0, MIN_HIT_TARGET));
                    if ui
                        .add_enabled(!is_measuring && !self.devices_loading(), refresh)
                        .clicked()
                    {
                        self.refresh_devices();
                    }
                });
            });

            ui.add_space(if compact { 4.0 } else { SPACE_SM });

            // Output device, output channel, and input device row.
            let avail = ui.available_width();
            let combo_w = ((avail - 150.0) * 0.45).clamp(160.0, 320.0);

            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    let out_lbl = ui
                        .allocate_ui_with_layout(
                            vec2(combo_w, 18.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.spacing_mut().interact_size.y = 18.0;
                                ui.label(
                                    RichText::new("Output device")
                                        .text_style(TextStyle::Small)
                                        .color(tokens.text_muted),
                                )
                            },
                        )
                        .inner;
                    let out_label = self.selected_output.as_deref().map_or_else(
                        || "No output device".to_string(),
                        |n| self.label_of(n, false),
                    );
                    ui.add_enabled_ui(!is_measuring, |ui| {
                        ComboBox::from_id_salt("output_device_combo")
                            .width(combo_w)
                            .selected_text(out_label)
                            .show_ui(ui, |ui| {
                                for dev in &outputs {
                                    let selected =
                                        self.selected_output.as_deref() == Some(dev.name.as_str());
                                    if ui
                                        .selectable_label(selected, dev.plain_name(false))
                                        .on_hover_text(format!("Details: {}", dev.name))
                                        .clicked()
                                    {
                                        self.selected_output = Some(dev.name.clone());
                                        let new_max = dev.max_channels.max(1) as usize;
                                        if self.output_channel >= new_max {
                                            self.output_channel = 0;
                                        }
                                    }
                                }
                            })
                            .response
                            .labelled_by(out_lbl.id);
                    });
                });

                ui.vertical(|ui| {
                    let ch_lbl = ui
                        .allocate_ui_with_layout(
                            vec2(96.0, 18.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.spacing_mut().interact_size.y = 18.0;
                                ui.label(
                                    RichText::new("Channel")
                                        .text_style(TextStyle::Small)
                                        .color(tokens.text_muted),
                                )
                            },
                        )
                        .inner;
                    let ch_label = channel_label(self.output_channel);
                    ui.add_enabled_ui(!is_measuring, |ui| {
                        ComboBox::from_id_salt("output_channel_combo")
                            .width(96.0)
                            .selected_text(ch_label)
                            .show_ui(ui, |ui| {
                                for ch in 0..max_channels {
                                    ui.selectable_value(
                                        &mut self.output_channel,
                                        ch,
                                        channel_label(ch),
                                    );
                                }
                            })
                            .response
                            .labelled_by(ch_lbl.id);
                    });
                });

                ui.vertical(|ui| {
                    let in_lbl = ui
                        .allocate_ui_with_layout(
                            vec2(combo_w, 18.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.spacing_mut().interact_size.y = 18.0;
                                let lbl = ui.label(
                                    RichText::new("Input microphone")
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
                            },
                        )
                        .inner;
                    let in_label = self.selected_input.as_deref().map_or_else(
                        || "No microphone found".to_string(),
                        |n| self.label_of(n, true),
                    );
                    ui.add_enabled_ui(!is_measuring, |ui| {
                        ComboBox::from_id_salt("input_device_combo")
                            .width(combo_w)
                            .selected_text(in_label)
                            .show_ui(ui, |ui| {
                                for dev in &inputs {
                                    let selected =
                                        self.selected_input.as_deref() == Some(dev.name.as_str());
                                    if ui
                                        .selectable_label(selected, dev.plain_name(true))
                                        .on_hover_text(format!("Details: {}", dev.name))
                                        .clicked()
                                    {
                                        self.selected_input = Some(dev.name.clone());
                                    }
                                }
                            })
                            .response
                            .labelled_by(in_lbl.id);
                    });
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
            ui.add_space(if compact { 4.0 } else { SPACE_SM });
            ui.painter().line_segment(
                [
                    ui.cursor().min,
                    ui.cursor().min + vec2(ui.available_width(), 0.0),
                ],
                Stroke::new(1.0, tokens.border),
            );
            ui.add_space(if compact { 4.0 } else { SPACE_SM });

            // Calibration row.
            ui.horizontal(|ui| {
                let load_btn = egui::Button::new("Load calibration file…")
                    .min_size(vec2(160.0, MIN_HIT_TARGET));
                if ui.add_enabled(!is_measuring, load_btn).clicked() {
                    self.open_cal_picker(ctx);
                }

                if let Some(loaded) = &self.calibration {
                    paint_status_dot(ui, 7.0, tokens.ok);
                    let mut parts = vec![loaded.file_name.clone()];
                    if let Some(serial) = &loaded.cal.serial {
                        parts.push(format!("S/N {serial}"));
                    }
                    if let Some(sens) = loaded.cal.sens_factor_db {
                        parts.push(format!("Sens {sens:+.2} dB"));
                    }
                    ui.label(
                        RichText::new(parts.join(" · "))
                            .text_style(TextStyle::Small)
                            .color(tokens.text),
                    );
                    if ui
                        .add_enabled(
                            !is_measuring,
                            egui::Button::new(
                                RichText::new("Clear")
                                    .text_style(TextStyle::Small)
                                    .color(tokens.text_muted),
                            )
                            .min_size(vec2(48.0, MIN_HIT_TARGET)),
                        )
                        .clicked()
                    {
                        self.clear_calibration();
                    }
                } else {
                    ui.label(
                        RichText::new("Optional · drop .txt or .cal file here")
                            .text_style(TextStyle::Small)
                            .color(tokens.text_muted),
                    );
                }
            });

            ui.add_space(if compact { 4.0 } else { SPACE_SM });
        });
    }

    fn draw_measure_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        tokens: &Tokens,
        compact: bool,
    ) {
        let pad = if compact { 12 } else { CARD_PADDING as i8 };
        let is_measuring = self.is_measuring();
        let summary = format!(
            "{} → {}",
            self.selected_output.as_deref().map_or_else(
                || "no speaker output".to_string(),
                |n| self.label_of(n, false)
            ),
            self.selected_input
                .as_deref()
                .map_or_else(|| "no microphone".to_string(), |n| self.label_of(n, true)),
        );
        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new(summary)
                    .text_style(TextStyle::Small)
                    .color(tokens.text_muted),
            );
            ui.add_space(if compact { 4.0 } else { SPACE_SM });
            // Level field + Primary Measure CTA row.
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Level")
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                );
                let drag = DragValue::new(&mut self.level_dbfs)
                    .range(MIN_LEVEL_DBFS..=DEFAULT_CEILING_DBFS)
                    .speed(0.5)
                    .max_decimals(1)
                    .suffix(" dBFS");
                ui.add_enabled(!is_measuring, drag);
                ui.label(
                    RichText::new(format!("Ceiling {DEFAULT_CEILING_DBFS:.0} dBFS"))
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                );
                let set_label = if self.level_setting.is_some() {
                    "Level set ✓"
                } else {
                    "Set level…"
                };
                let set_btn =
                    egui::Button::new(RichText::new(set_label).text_style(TextStyle::Small))
                        .min_size(vec2(88.0, MIN_HIT_TARGET));
                if ui.add_enabled(!is_measuring, set_btn).clicked() {
                    self.screen = Screen::Level;
                }

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let measure_label = if is_measuring {
                        "Measuring…"
                    } else {
                        "Measure"
                    };
                    let btn_fill = if is_measuring {
                        tokens.accent_tint
                    } else {
                        tokens.accent
                    };
                    let btn_text = if is_measuring {
                        tokens.text
                    } else {
                        tokens.accent_on
                    };
                    let measure_btn =
                        egui::Button::new(RichText::new(measure_label).color(btn_text).strong())
                            .fill(btn_fill)
                            .stroke(if is_measuring {
                                Stroke::new(1.0, tokens.accent)
                            } else {
                                Stroke::NONE
                            })
                            .corner_radius(CornerRadius::same(RADIUS_CARD))
                            .min_size(vec2(PRIMARY_BTN_MIN_WIDTH, PRIMARY_BTN_HEIGHT));

                    let can_measure = !is_measuring
                        && self.selected_output.is_some()
                        && self.selected_input.is_some();
                    let resp = ui.add_enabled(can_measure, measure_btn);
                    if resp.clicked() {
                        self.start_measurement(ctx);
                    }
                });
            });
        });
    }

    /// Draws the banner; returns true when "Try again" was pressed.
    fn draw_error_banner(&self, ui: &mut egui::Ui, tokens: &Tokens, msg: &str) -> bool {
        let busy = self.is_playing() || self.devices_loading();
        Frame::new()
            .fill(tokens.accent_tint)
            .stroke(Stroke::new(1.0, tokens.border))
            .corner_radius(CornerRadius::same(RADIUS_CARD))
            .inner_margin(Margin::symmetric(16, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    paint_warn_glyph(ui, 16.0, tokens.warn);
                    let mut pressed = false;
                    if self.retry.is_some() {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let btn =
                                egui::Button::new("Try again").min_size(vec2(96.0, MIN_HIT_TARGET));
                            pressed = ui.add_enabled(!busy, btn).clicked();
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.add(
                                    egui::Label::new(RichText::new(msg).color(tokens.text)).wrap(),
                                );
                            });
                        });
                    } else {
                        ui.add(egui::Label::new(RichText::new(msg).color(tokens.text)).wrap());
                    }
                    pressed
                })
                .inner
            })
            .inner
    }

    fn draw_results_area(&self, ui: &mut egui::Ui, tokens: &Tokens, compact: bool) {
        let pad = if compact { 10 } else { CARD_PADDING as i8 };
        let gutter = if compact { 8.0 } else { CARD_GUTTER };
        let Some(m) = &self.last_measurement else {
            card_frame(tokens, pad).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_min_height(if compact { 140.0 } else { 240.0 });
                ui.centered_and_justified(|ui| {
                    let msg = if self.is_measuring() {
                        "Playing sweep and analysing impulse response…"
                    } else {
                        "Click Measure to capture a sweep and plot the frequency response."
                    };
                    ui.label(RichText::new(msg).color(tokens.text_muted));
                });
            });
            return;
        };

        // Plot card. Fixed height per layout so content height never depends
        // on the window's height; the content area scrolls instead.
        let plot_height = if compact { 200.0 } else { 260.0 };

        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Frequency response")
                        .text_style(heading_style())
                        .color(tokens.text),
                );
                let mut meta = "FDW nearfield (6 cycles) · variable smoothing".to_string();
                if m.curve.calibrated {
                    meta.push_str(" · cal applied");
                }
                ui.label(
                    RichText::new(meta)
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new("Measured")
                            .text_style(TextStyle::Small)
                            .color(tokens.text),
                    );
                    let (swatch, _) =
                        ui.allocate_exact_size(vec2(18.0, 10.0), egui::Sense::hover());
                    ui.painter().line_segment(
                        [swatch.left_center(), swatch.right_center()],
                        Stroke::new(2.0, tokens.data_measured),
                    );
                });
            });
            ui.add_space(if compact { 4.0 } else { SPACE_XS });
            draw_response_plot(ui, tokens, &m.curve, plot_height);
        });

        ui.add_space(gutter);

        // Summary strip (monospace `readout` 18 px).
        card_frame(tokens, if compact { 10 } else { 16 }).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let mut tiles: Vec<(&str, String, Option<&str>, bool)> = Vec::new();
            if let Some(delay) = arrival_text(m.result.arrival_s) {
                tiles.push(("Delay vs reference", delay, None, false));
            }
            tiles.push((
                "Clock drift",
                format!("{:+.1} ppm", m.result.drift_ppm),
                m.result.drift_corrected.then_some("corrected"),
                false,
            ));
            tiles.push(("SNR", format!("{:.1} dB", m.result.snr_db), None, false));
            tiles.push((
                "Peak",
                format!("{:.1} dBFS", m.result.peak_dbfs),
                m.result.clipping.then_some("clipping"),
                m.result.clipping,
            ));
            ui.columns(tiles.len(), |cols| {
                for (col, (label, value, note, warn)) in cols.iter_mut().zip(&tiles) {
                    draw_readout_tile(col, tokens, label, value, *note, *warn);
                }
            });
        });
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
            None => "Listening to the test sound…".to_string(),
            Some(a) => match &a.instruction {
                Instruction::TurnUp { .. } if a.reading_spl.is_none() => {
                    "Turn it up — the mic can't hear the speaker yet".to_string()
                }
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
                },
            );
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

        // Action row.
        ui.horizontal(|ui| {
            let info = match &self.level_view {
                Some(v) => format!(
                    "{} · target {win_lo:.0}–{win_hi:.0} dB per band",
                    room_noise_text(v)
                ),
                None => format!("Target {win_lo:.0}–{win_hi:.0} dB per band"),
            };
            ui.label(
                RichText::new(info)
                    .text_style(TextStyle::Small)
                    .color(tokens.text_muted),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let can_continue = assessment
                    .as_ref()
                    .is_some_and(|a| a.instruction.is_settled() || a.usable);
                let (label, enabled) = if running || can_continue {
                    ("Continue to Measure", can_continue)
                } else if self.level_view.is_some() {
                    ("Start again", true)
                } else {
                    ("Start test sound", true)
                };
                let btn = egui::Button::new(RichText::new(label).color(tokens.accent_on).strong())
                    .fill(tokens.accent)
                    .corner_radius(CornerRadius::same(RADIUS_CARD))
                    .min_size(vec2(PRIMARY_BTN_MIN_WIDTH, PRIMARY_BTN_HEIGHT));
                if ui.add_enabled(enabled, btn).clicked() {
                    if label == "Continue to Measure" {
                        self.continue_to_measure();
                    } else {
                        self.start_level(ctx);
                    }
                }
                if !running && can_continue {
                    let again =
                        egui::Button::new("Start again").min_size(vec2(120.0, PRIMARY_BTN_HEIGHT));
                    if ui.add(again).clicked() {
                        self.start_level(ctx);
                    }
                }
            });
        });
    }

    fn draw_band_tiles(&self, ui: &mut egui::Ui, tokens: &Tokens) {
        let bands = band_centers(50.0, 20_000.0);
        let n = bands.len().max(1);
        let gap = SPACE_XS;
        let w = ui.available_width();
        let tile_w = ((w - gap * (n as f32 - 1.0)) / n as f32).max(40.0);
        let tile_h = 76.0;
        let (rect, _) = ui.allocate_exact_size(vec2(w, tile_h), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        let view = self.level_view.as_ref();
        let assessment = view.and_then(|v| v.assessment.as_ref());
        let mono = egui::FontId::new(18.0, egui::FontFamily::Monospace);
        let small = egui::FontId::proportional(12.0);
        for (i, &fc) in bands.iter().enumerate() {
            let x = rect.left() + i as f32 * (tile_w + gap);
            let r = egui::Rect::from_min_size(egui::pos2(x, rect.top()), vec2(tile_w, tile_h));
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
                format!("{fc:.0}")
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

impl eframe::App for FlatfieldApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let tokens = apply_theme_to_ui(ui, self.theme_mode);
        let ctx = ui.ctx().clone();

        // Esc stops any playing sound immediately (SPEC §11).
        if self.is_playing() && ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.trigger_stop();
        }

        self.poll_background(&ctx);
        self.handle_dropped_files(&ctx);

        let window_size = ctx.input(|i| i.viewport_rect().size());
        let compact = window_size.y < 680.0 || window_size.x < 1040.0;

        self.draw_rail(ui, &tokens, window_size.x);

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
                        Frame::new()
                            .inner_margin(Margin {
                                right: M,
                                bottom: M,
                                ..Margin::ZERO
                            })
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                if let Some(msg) = self.error_message.clone() {
                                    if self.draw_error_banner(ui, &tokens, &msg) {
                                        self.try_again(&ctx);
                                    }
                                    ui.add_space(SPACE_SM);
                                }
                                match self.screen {
                                    Screen::Level => {
                                        self.draw_level_screen(ui, &ctx, &tokens, compact)
                                    }
                                    Screen::Devices => {
                                        self.draw_devices_card(ui, &ctx, &tokens, compact);
                                    }
                                    Screen::Measure => {
                                        self.draw_measure_card(ui, &ctx, &tokens, compact);
                                        ui.add_space(if compact { 8.0 } else { CARD_GUTTER });
                                        self.draw_results_area(ui, &tokens, compact);
                                    }
                                }
                            });
                    });
            });
    }
}

/// The room-noise check in plain words, with the number and the limit:
/// "Room noise 38 dB — fine (limit 46 dB)". The number is the loudest core
/// band (250 Hz–4 kHz), the bands the too-loud rule judges.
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

fn card_frame(tokens: &Tokens, pad: i8) -> Frame {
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

fn channel_label(ch: usize) -> String {
    match ch {
        0 => "Ch 1 (L)".to_string(),
        1 => "Ch 2 (R)".to_string(),
        n => format!("Ch {}", n + 1),
    }
}

fn draw_readout_tile(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    label: &str,
    value: &str,
    badge: Option<&str>,
    warn: bool,
) {
    ui.vertical(|ui| {
        ui.label(
            RichText::new(label)
                .text_style(TextStyle::Small)
                .color(tokens.text_muted),
        );
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(value)
                    .text_style(readout_style())
                    .color(if warn { tokens.warn } else { tokens.text }),
            );
            if let Some(b) = badge {
                Frame::new()
                    .fill(tokens.accent_tint)
                    .corner_radius(CornerRadius::same(RADIUS_CHIP))
                    .inner_margin(Margin::symmetric(6, 2))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(b)
                                .text_style(TextStyle::Small)
                                .color(tokens.accent_text),
                        );
                    });
            }
        });
    });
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
    use flatfield_audio::level::{BandReading, LevelJudge};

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
