//! Sound devices and microphone calibration: listing, hotplug, and calibration files.

use crate::worker::Worker;
use flatfield_audio::{AudioError, MeasureError};
use flatfield_cal::StoredCal;
use flatfield_session::ScenarioKind;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{RawWaker, RawWakerVTable, Waker};
use std::time::{Duration, Instant};

use crate::app::*;

/// Where a microphone sits, told from the device's own identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicPlace {
    /// Part of the computer: it cannot be moved to the listening spots.
    BuiltIn,
    /// Plugged in: it can be held at each spot.
    External,
    /// Its identity does not say.
    Unknown,
}

/// Where the microphone `name` (with its card's description) sits.
#[must_use]
pub fn mic_place(name: &str, card_desc: Option<&str>) -> MicPlace {
    let plain = flatfield_audio::device::plain_name(name, card_desc, true);
    let lower = plain.to_ascii_lowercase();
    if flatfield_audio::device::is_measurement_mic(name) || lower.contains("measurement microphone")
    {
        MicPlace::External
    } else if lower.starts_with("built-in") || lower.contains("built-in audio") {
        MicPlace::BuiltIn
    } else if plain == name || lower.contains("system default") || lower.contains("webcam") {
        MicPlace::Unknown
    } else {
        MicPlace::External
    }
}

/// Whether a device is reached over Bluetooth.
fn is_bluetooth(d: &flatfield_audio::DeviceInfo) -> bool {
    let all = format!("{} {}", d.name, d.card_desc.as_deref().unwrap_or("")).to_ascii_lowercase();
    all.contains("bluez") || all.contains("bluetooth")
}

impl FlatfieldApp {
    /// What is wrong with the chosen devices for this setup: `(refused, words)`. A
    /// laptop's own microphone is refused for the Laptop setup; a microphone whose place
    /// cannot be told, and Bluetooth, get a warning.
    #[must_use]
    pub fn mic_problem(&self) -> Option<(bool, String)> {
        let chosen = |name: Option<&str>, input: bool| {
            self.devices.iter().find(|d| {
                Some(d.name.as_str()) == name && if input { d.is_input } else { d.is_output }
            })
        };
        let mic = chosen(self.connected.input_name(), true);
        let out = chosen(self.connected.output_name(), false);
        if mic.into_iter().chain(out).any(is_bluetooth) {
            return Some((
                false,
                "Bluetooth adds its own delay and sound processing, so the result won't be \
                 accurate. Use wired speakers and a USB microphone if you can."
                    .to_string(),
            ));
        }
        let mic = mic?;
        if self.kind != ScenarioKind::Laptop {
            return None;
        }
        match mic_place(&mic.name, mic.card_desc.as_deref()) {
            MicPlace::BuiltIn => Some((
                true,
                "The laptop's own microphone can't be used: it is fixed next to the speakers, \
                 so it can't go to your ears. Plug in a USB microphone, ideally a UMIK-1 or \
                 UMIK-2 measurement microphone. It shows up here by itself."
                    .to_string(),
            )),
            MicPlace::Unknown => Some((
                false,
                format!(
                    "Flatfield can't tell whether the {} is part of the laptop. If it is, it \
                     can't go to your ears: use a USB microphone instead.",
                    mic.plain_name(true)
                ),
            )),
            MicPlace::External => None,
        }
    }

    /// The plain name of a device, by its technical id.
    pub(crate) fn label_of(&self, name: &str, input: bool) -> String {
        self.devices
            .iter()
            .find(|d| d.name == name && (if input { d.is_input } else { d.is_output }))
            .map_or_else(
                || flatfield_audio::device::plain_name(name, None, input),
                |d| d.plain_name(input),
            )
    }

    /// The connected measurement mic's model ("UMIK-2"), if one is selected.
    pub(crate) fn mic_model(&self) -> Option<String> {
        if !self.selected_input_is_umik() {
            return None;
        }
        let name = self.label_of(self.connected.input_name()?, true);
        Some(name.trim_end_matches(" measurement microphone").to_string())
    }

    /// One line under the device pickers saying why these were chosen and
    /// what is next.
    pub(crate) fn device_hint(&self) -> String {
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
        if let Some((_, why)) = self.mic_problem() {
            return why;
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
    pub(crate) fn plain_error(&self, err: &MeasureError) -> String {
        match err {
            MeasureError::Audio(AudioError::AmbiguousDevice(_)) =>
                "Two or more sound devices have the same name. Unplug the one you aren't using, then press Try again.".into(),
            MeasureError::Audio(AudioError::ChannelOutOfRange { .. }) =>
                "The selected speakers are missing a channel. Check the speaker connections, then press Try again. If that fails, choose another output on Connect.".into(),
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
            // The system's own words are no help to the person (UX-16).
            MeasureError::Audio(AudioError::Backend(_)) => "The sound device stopped working. \
                 Press Try again. If it happens again, unplug the microphone, plug it back in \
                 and press Try again."
                .to_string(),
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

    pub(crate) fn poll_devices(&mut self) {
        let Some(res) = self.pending_devices.as_ref().and_then(Worker::audio_result) else {
            return;
        };
        self.pending_devices = None;
        match res {
            Ok(devs) => {
                if self.retry == Some(Retry::Devices) {
                    self.error_message = None;
                    self.retry = None;
                }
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
                    // Whatever is playing ends now; a level sound does because
                    // its reading is thrown away.
                    if let Some(run) = &mut self.spot_run {
                        run.stop.stop();
                        run.lost = true;
                    }
                    self.listen.stop();
                    self.level_heard = None;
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
                    self.listen.stop();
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
                // The devices can no longer be confirmed: any sound ends now (N6).
                if let Some(run) = &mut self.spot_run {
                    run.stop.stop();
                    run.lost = true;
                }
                if let Some(active) = &self.active_level {
                    active.continue_after.set(false);
                    active.stop.stop();
                }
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
    pub(crate) fn poll_devices_changed(&mut self, ctx: &egui::Context) {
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

    pub(crate) fn selected_output_max_channels(&self) -> usize {
        self.connected
            .output_name()
            .and_then(|name| self.devices.iter().find(|d| d.is_output && d.name == name))
            .map(|d| d.max_channels.max(1) as usize)
            .unwrap_or(2)
    }

    pub(crate) fn stereo_output_problem(&self) -> Option<&'static str> {
        (self.scenario() == Scenario::Stereo && self.selected_output_max_channels() < 2).then_some(
            "Stereo needs two channels. Choose a left and right speaker output on Connect.",
        )
    }

    pub(crate) fn selected_input_is_umik(&self) -> bool {
        self.connected
            .input_name()
            .and_then(|name| self.devices.iter().find(|d| d.is_input && d.name == name))
            .is_some_and(|d| d.is_measurement_mic)
    }

    pub(crate) fn selected_input_rate_text(&self) -> Option<String> {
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
    /// ceiling for a saved home theater measurement).
    pub(crate) fn wants_ninety_deg(&self) -> bool {
        self.kind == ScenarioKind::HomeTheater
    }

    /// Load a stored calibration for the connected mic model when none is loaded yet.
    /// Never writes to `cal_store` — the store changes only when the person loads a
    /// file for the connected microphone.
    pub(crate) fn sync_cal_store(&mut self) {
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
    pub(crate) fn use_stored(&mut self, entry: &StoredCal) {
        match self
            .connected
            .use_stored(entry, self.cal_store.as_ref(), self.wants_ninety_deg())
        {
            Ok(()) => {
                if let Some(s) = self
                    .connected
                    .mic_calibration()
                    .and_then(|c| c.cal.serial.as_deref())
                {
                    crate::session_io::support::note_serial(s);
                }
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
                if let Some(s) = self
                    .connected
                    .mic_calibration()
                    .and_then(|c| c.cal.serial.as_deref())
                {
                    crate::session_io::support::note_serial(s);
                }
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

    pub(crate) fn clear_calibration(&mut self) {
        self.connected.clear_calibration();
        self.clear_level_ui();
        if !self.opened_from_disk {
            self.recalibrate_curves();
        }
    }

    /// Re-apply the calibration to every kept curve and rebuild the overall view.
    pub(crate) fn recalibrate_curves(&mut self) {
        let cal = self.active_session_calibration().cloned();
        for m in self.spots.iter_mut().flatten() {
            for c in &mut m.curves {
                c.curve.apply_calibration(cal.as_ref());
            }
        }
        self.rebuild_overall();
    }

    pub(crate) fn handle_dropped_files(&mut self, ctx: &egui::Context) {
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

    pub(crate) fn open_cal_picker(&mut self, ctx: &egui::Context) {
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
}

pub(crate) type FilePickFuture = Pin<Box<dyn Future<Output = Option<(String, Vec<u8>)>>>>;

/// Repaint-notifying waker wrapping an `egui::Context` for polling async file dialogs
/// without platform-specific threads or `cfg(target_os)`.
pub(crate) fn repaint_waker(ctx: &egui::Context) -> Waker {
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

/// Watch sound cards on Linux and native endpoints on macOS and Windows.
pub(crate) fn spawn_device_watcher(changed: &Arc<AtomicBool>, ctx: egui::Context) -> Worker<()> {
    // Weak: the app owns the flag, and the watcher stops once the app is gone.
    let changed = Arc::downgrade(changed);
    Worker::start(&ctx.clone(), move || {
        #[cfg(target_os = "linux")]
        let snapshot = || std::fs::read_to_string("/proc/asound/cards").ok();
        #[cfg(not(target_os = "linux"))]
        let snapshot = flatfield_audio::endpoint_names;
        let mut seen = snapshot();
        loop {
            std::thread::sleep(Duration::from_secs(1));
            let Some(changed) = changed.upgrade() else {
                return;
            };
            if let Some(now) = snapshot()
                && seen.as_ref() != Some(&now)
            {
                seen = Some(now);
                changed.store(true, Ordering::SeqCst);
                ctx.request_repaint();
            }
        }
    })
}
