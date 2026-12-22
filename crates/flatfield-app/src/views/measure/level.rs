//! The Level page: the level check's loop, its meter, and its words.

use crate::sub::{self};
use crate::theme::{
    CARD_GUTTER, CARD_PADDING, PRIMARY_BTN_HEIGHT, RADIUS_CHIP, SPACE_SM, SPACE_XS, Tokens,
    readout_style,
};
use crate::worker::Worker;
use egui::{CornerRadius, RichText, Stroke, TextStyle, vec2};
use flatfield_audio::level::band_centers;
use flatfield_audio::safety::DEFAULT_CEILING_DBFS;
use flatfield_audio::{
    Instruction, LevelRequest, LevelTargets, LevelUpdate, MeasureError, MeasureRequest,
    NOMINAL_SENSITIVITY_DBFS, run_level,
};
use flatfield_cal::Calibration;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::views::measure::*;

impl FlatfieldApp {
    /// Whether the level test sound is playing.
    #[must_use]
    pub fn is_level_running(&self) -> bool {
        self.active_level.is_some()
    }

    /// Latest live level reading, if any.
    #[must_use]
    pub fn level_view(&self) -> Option<&LevelUpdate> {
        self.level_view.as_ref()
    }

    /// The level setting noted when the person pressed Next.
    #[must_use]
    pub fn level_setting(&self) -> Option<&LevelUpdate> {
        self.connected.level_setting()
    }

    /// Digital playback level Measure will use (dBFS).
    #[must_use]
    pub fn level_dbfs(&self) -> f64 {
        self.connected.level_dbfs()
    }

    /// The measuring level, as the Level step would set it (tests; updates an existing
    /// checked level only, never creating one without a valid Level check).
    pub fn set_level_dbfs(&mut self, dbfs: f64) {
        self.connected.set_checked_level_dbfs(dbfs);
    }

    /// Clear transient Level UI state after a device/calibration change or invalidation.
    pub(crate) fn clear_level_ui(&mut self) {
        self.level_confirmed = false;
        self.level_view = None;
        self.level_output_volume = None;
        self.level_heard = None;
        self.safe_ceiling = None;
        self.noise_capture = None;
    }

    /// Clear the proven Level check after a volume or device change.
    pub(crate) fn invalidate_level_check(&mut self) {
        self.connected.clear_level();
        self.clear_level_ui();
        self.level_note = None;
        self.listen.cached = None;
    }

    /// Whether what the last level sound was started on is still what is chosen.
    fn level_still_selected(&self) -> bool {
        self.level_heard
            .as_ref()
            .is_some_and(|h| self.connected.still_selected(h))
    }

    /// Whether the reading on screen is good, and of the chosen devices.
    fn level_reading_usable(&self) -> bool {
        self.level_view.as_ref().is_some_and(level_reading_valid) && self.level_still_selected()
    }

    pub(crate) fn level_bands(&self) -> Vec<f64> {
        // A pair of full-range speakers can play deep bass without a separate sub.
        let low = if self.scenario() == Scenario::Stereo {
            20.0
        } else {
            50.0
        };
        band_centers(low, 20_000.0)
    }

    pub(crate) fn start_level(&mut self, ctx: &egui::Context) {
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
        self.level_output_volume = None;
        self.listen.error = None;
        self.connected.clear_level();
        self.level_confirmed = false;
        self.safe_ceiling = None;

        // Match the measured pair even on interfaces with extra outputs.
        let req = ready.level_request(
            self.level_bands(),
            self.spot_channels().iter().map(|ch| ch.index).collect(),
        );
        self.level_heard = Some(ready);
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
            continue_after: std::cell::Cell::new(false),
        });
        ctx.request_repaint();
    }

    /// Whether the Level step has a valid reading (or existing checked level) to
    /// move on to Measure.
    pub(crate) fn can_continue_from_level(&self) -> bool {
        self.stereo_output_problem().is_none()
            && self.connected.ready_for_level().is_ok()
            && (self.level_reading_usable() || self.connected.has_valid_level())
    }

    /// Note the validated level setting and move on to Measure at the same digital
    /// level. Refuses unless the live reading (or an existing checked level for the
    /// same devices) is valid.
    pub(crate) fn continue_to_measure(&mut self) {
        if !self.can_continue_from_level() {
            return;
        }
        let usable = self.level_reading_usable();
        if let Some(active) = &mut self.active_level {
            if usable {
                active.continue_after.set(true);
                active.stop.stop();
            }
            return;
        }
        if usable && let Some(view) = self.level_view.clone() {
            if self.connected.record_level(view).is_ok() {
                self.connected
                    .set_checked_output_volume(self.level_output_volume.clone());
                self.safe_ceiling = None;
                self.level_confirmed = true;
                self.screen = Screen::Measure;
            }
        } else if self.connected.has_valid_level() {
            self.level_confirmed = true;
            self.screen = Screen::Measure;
        }
    }

    pub(crate) fn poll_level(&mut self, ctx: &egui::Context) {
        let current = self.level_still_selected();
        let Some(active) = &mut self.active_level else {
            return;
        };
        // Leaving the page takes back the wish to go on to Measure.
        active
            .continue_after
            .set(active.continue_after.get() && self.screen == Screen::Level);
        // Sound for devices that are no longer the chosen ones ends, and counts for nothing.
        if !current {
            active.stop.stop();
        }
        let latest = active.latest.lock().ok().and_then(|mut g| g.take());
        let done = active.done.audio_result();
        let continue_after = active.continue_after.get();
        if let Some(u) = latest
            && current
        {
            self.level_view = Some(u);
        }
        let Some(res) = done else {
            ctx.request_repaint_after(Duration::from_millis(100));
            return;
        };
        self.active_level = None;
        if !current {
            if self.screen == Screen::Level {
                self.level_note = Some("Test sound stopped.".to_string());
            }
            return;
        }
        match res {
            Ok(out) => {
                // Kept so the first spot's autosave includes the raw
                // room-silence recording (SPEC §5.5).
                self.noise_capture = Some(out.noise_capture);
                self.level_view = Some(out.last.clone());
                self.level_output_volume = out.output_volume.clone();
                let ended = out.last.ended;
                if continue_after && self.connected.record_level(out.last).is_ok() {
                    self.connected.set_checked_output_volume(out.output_volume);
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

    /// Measure as if the Level step had read `r` at the listening spot, when it was not
    /// run (a scripted session on a fake device); a real Level reading wins.
    pub fn assume_level_reading(&mut self, r: crate::safe_level::LevelReading) {
        if self.connected.accept_assumed_reading(r).is_ok() {
            let vol = self
                .connected
                .output_name()
                .and_then(|o| self.backend.output_volume(o));
            self.connected.set_checked_output_volume(vol);
        }
        self.listen.error = None;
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

    /// The Level page's one time: how long the test sound still plays.
    pub(crate) fn level_time(&self) -> String {
        match &self.level_view {
            Some(v) if self.is_level_running() => format!(
                "Test sound stops by itself in {}",
                crate::measure_loop::seconds_words(
                    (flatfield_audio::level::MAX_S - v.t_s).max(1.0)
                )
            ),
            _ if self.is_level_running() => "Test sound starts in a moment".to_string(),
            _ => String::new(),
        }
    }

    /// What to check when the speakers were not heard (help under the instruction).
    fn level_help(&self) -> Option<&'static str> {
        let ended = self.level_view.as_ref().and_then(|v| v.ended);
        (!self.is_level_running() && ended == Some(flatfield_audio::level::LevelEnd::NotHeard))
            .then_some(
                "Check that the speakers are on and picked on Connect, the microphone isn't \
                 muted and this app may use it, and the right microphone input is picked.",
            )
    }

    /// The plain instruction line for the Level screen.
    pub(crate) fn level_instruction_text(&self) -> String {
        if let Some(msg) = &self.error_message {
            return super::guide::split_error(msg).1;
        }
        let running = self.is_level_running();
        let Some(view) = &self.level_view else {
            if running {
                return "Listening to the room — keep it quiet for a moment…".to_string();
            }
            if let Some(note) = &self.level_note {
                return note.clone();
            }
            if let Some(lvl) = &self.saved_level {
                return lvl.measured_spl.map_or_else(
                    || "The level was right last time. Press Start test sound to check it again.".into(),
                    |spl| {
                        format!(
                            "Last time it was {spl:.0} dB at the microphone. Press Start test sound to check it again."
                        )
                    },
                );
            }
            return "Press Start test sound, then turn your volume control while it plays."
                .to_string();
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

    pub(crate) fn draw_level_screen(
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
        // Only what was really heard: a reading made while the sound still played
        // quieter is shown as heard, not as predicted at full level.
        let heard = self
            .level_view
            .as_ref()
            .map_or(0.0, |v| v.quieter_db.max(0.0));
        let reading = assessment
            .as_ref()
            .and_then(|a| a.reading_spl)
            .map(|r| r - heard);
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

        // Meter card: the one instruction and its time, the button, then the reading.
        let guide = super::guide::Guide {
            step: instruction,
            time: self.level_time(),
        };
        let mut info = match &self.level_view {
            Some(v) => format!(
                "{} · target {win_lo:.0}–{win_hi:.0} dB per band",
                room_noise_text(v)
            ),
            None => format!("Target {win_lo:.0}–{win_hi:.0} dB per band"),
        };
        if running {
            info.push_str(" · Esc stops sound anytime");
        }
        let info = RichText::new(info)
            .text_style(TextStyle::Small)
            .color(tokens.text_muted);
        let mut start = false;
        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            super::guide::draw_guide(ui, tokens, &guide, super::guide::LONGEST_LEVEL);
            if let Some(help) = self.level_help() {
                ui.add(
                    egui::Label::new(
                        RichText::new(help)
                            .text_style(TextStyle::Small)
                            .color(tokens.text_muted),
                    )
                    .wrap(),
                );
            }
            ui.add_space(SPACE_SM);
            // Start or restart the test sound, straight under the instruction, so it is in
            // sight whatever notice shows above. Moving on is the bottom bar's button.
            let label = if self.level_view.is_some() {
                "Start again"
            } else {
                "Start test sound"
            };
            let btn_h = PRIMARY_BTN_HEIGHT.max(ui.text_style_height(&TextStyle::Button) + 12.0);
            let btn = crate::views::chrome::action_button(
                label,
                !running && !self.can_continue_from_level() && self.retry.is_none(),
                tokens,
            )
            .min_size(vec2(160.0, btn_h));
            ui.horizontal_wrapped(|ui| {
                start = ui.add_enabled(!running, btn).clicked();
                ui.add_space(SPACE_SM);
                let txt = reading.map_or_else(|| "--.-".to_string(), |r| format!("{r:.1}"));
                // Never split: a reading moves to its own line whole, unit and all.
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{txt} dB SPL"))
                            .text_style(readout_style())
                            .color(tokens.text),
                    )
                    .extend(),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new("typical band level")
                            .text_style(TextStyle::Small)
                            .color(tokens.text_muted),
                    )
                    .extend(),
                );
            });
            ui.add_space(SPACE_SM);
            draw_level_meter(ui, tokens, reading, (win_lo, win_hi), compact);
            ui.add(egui::Label::new(info.clone()).wrap());
        });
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
    }

    pub(crate) fn draw_band_tiles(&self, ui: &mut egui::Ui, tokens: &Tokens) {
        let bands = self.level_bands();
        let n = bands.len().max(1);
        let gap = SPACE_XS;
        let w = ui.available_width();
        let small = TextStyle::Small.resolve(ui.style());
        let mono = TextStyle::Monospace.resolve(ui.style());
        let min_tile_w = LEVEL_TILE_MIN_W.max(
            ui.painter()
                .layout_no_wrap("out of range".to_string(), small.clone(), tokens.text)
                .size()
                .x
                + 20.0,
        );
        // Every band shows, whole: one row where the tiles fit at their narrowest (room
        // for "out of range"), else balanced rows (nine tiles at phone width: 3 × 3).
        let fit = (((w + gap) / (min_tile_w + gap)).floor() as usize).clamp(1, n);
        let rows = n.div_ceil(fit);
        let cols = n.div_ceil(rows);
        let tile_w = (w - gap * (cols as f32 - 1.0)) / cols as f32;
        let small_h = ui.text_style_height(&TextStyle::Small);
        let mono_h = ui.text_style_height(&TextStyle::Monospace);
        let min_tile_h = (small_h * 2.0 + mono_h + 18.0).ceil();
        let tile_h = if rows == 1 {
            76.0_f32.max(min_tile_h)
        } else {
            64.0_f32.max(min_tile_h)
        };
        let (rect, _) = ui.allocate_exact_size(
            vec2(w, rows as f32 * tile_h + (rows - 1) as f32 * gap),
            egui::Sense::hover(),
        );
        let painter = ui.painter_at(rect);
        let view = self.level_view.as_ref();
        let assessment = view.and_then(|v| v.assessment.as_ref());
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
                label.clone(),
                small.clone(),
                tokens.text_muted,
            );
            let status = assessment.and_then(|a| a.bands.get(i));
            let level = view.and_then(|v| v.level_spl.get(i).copied().flatten());
            let heard = view.map_or(0.0, |v| v.quieter_db.max(0.0));
            let shown = status
                .and_then(|b| b.signal_spl)
                .or(level)
                .map(|v| v - heard);
            // A verdict is for the full level; while quieter there is none to give.
            let status = status.filter(|_| heard == 0.0);
            let value = match (assessment.and_then(|a| a.bands.get(i)), shown) {
                (Some(b), _) if b.signal_spl.is_none() => "—".to_string(),
                // Under the quietest audible sound there is no reading, only its absence.
                (_, Some(v)) if v >= 0.0 => format!("{v:.0}"),
                _ => "—".to_string(),
            };
            painter.text(
                r.left_center() + vec2(10.0, 0.0),
                egui::Align2::LEFT_CENTER,
                value.clone(),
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
            let mut tx = r.left_bottom() + vec2(10.0, -(small_h * 0.6 + 4.0));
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
            let tile_summary = if text.is_empty() {
                format!("{label} Hz: {value}")
            } else {
                format!("{label} Hz: {value} dB, {text}")
            };
            ui.interact(
                r,
                ui.make_persistent_id(("band_tile", i)),
                egui::Sense::hover(),
            )
            .widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::Label, true, tile_summary.clone())
            });
        }
    }
}

/// "Good" means the reading is within this many dB of the target. The drawn
/// target window and the Good decision both use it (no hysteresis band that
/// makes a reading inside the window say "turn it up").
pub(crate) const LEVEL_GOOD_DB: f64 = 1.0;

/// Level-step targets for the laptop scenario.
pub(crate) const LEVEL_TARGETS: LevelTargets = LevelTargets {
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
    let trust = crate::safe_level::MicTrust::decide(cal, &[&input_device], true);
    level_request_in_bands(
        output_device,
        input_device,
        output_channel,
        cal,
        band_centers(50.0, 20_000.0),
        trust,
    )
}

pub(crate) fn level_request_in_bands(
    output_device: String,
    input_device: String,
    output_channel: usize,
    cal: Option<&Calibration>,
    bands: Vec<f64>,
    trust: crate::safe_level::MicTrust,
) -> LevelRequest {
    let mut req = LevelRequest::new(output_device, input_device);
    req.output_channel = output_channel;
    req.bands = bands;
    req.targets = LEVEL_TARGETS;
    let trusted = match trust {
        crate::safe_level::MicTrust::Calibrated(s) => Some(s),
        crate::safe_level::MicTrust::Nominal => None,
    };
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
pub(crate) fn level_window() -> (f64, f64) {
    (
        LEVEL_TARGETS.target_spl - LEVEL_GOOD_DB,
        LEVEL_TARGETS.target_spl + LEVEL_GOOD_DB,
    )
}

/// Meter scale (dB SPL per band).
pub(crate) const METER_MIN: f64 = 40.0;

pub(crate) const METER_MAX: f64 = 100.0;

/// The narrowest a Level band tile gets, px: its words ("out of range") fit inside.
pub(crate) const LEVEL_TILE_MIN_W: f32 = 88.0;

/// Why the Level sound ended by itself, and what to do (AUDIO-1, AUDIO-14).
pub(crate) fn level_end_text(why: flatfield_audio::level::LevelEnd) -> String {
    use flatfield_audio::level::LevelEnd;
    match why {
        LevelEnd::NotHeard => {
            "I can't hear the speakers. Check the list below, then press Start again.".into()
        }
        LevelEnd::TooLoud => "Too loud, so the test sound stopped. Turn your volume well down, \
             then press Start again."
            .to_string(),
        LevelEnd::TimeLimit => {
            "The test sound stopped after 2 minutes. Press Start again when you're ready.".into()
        }
        LevelEnd::Paused => {
            "The test sound stopped because the computer paused. Press Start again.".into()
        }
        LevelEnd::RoomLoud => "Other sound in the room is too loud to hear the test sound. \
             Wait for quiet, then press Start again."
            .to_string(),
        LevelEnd::MicAdjusts => "This microphone changes its own loudness, so it can't be used \
             to set the volume. Choose a measurement microphone on Connect."
            .to_string(),
    }
}

pub(crate) fn room_noise_text(view: &LevelUpdate) -> String {
    let (noise, limit) = room_noise(view);
    // Under 0 dB SPL is no reading of a room: the mic heard nothing to measure.
    if !noise.is_finite() || noise < 0.0 {
        return "Room noise not measured".to_string();
    }
    let verdict = if noise > limit { "too loud" } else { "fine" };
    format!("Room noise {noise:.0} dB — {verdict} (limit {limit:.0} dB)")
}

/// Loudest core-band room noise and its limit, dB SPL.
pub(crate) fn room_noise(view: &LevelUpdate) -> (f64, f64) {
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

/// Segmented level meter: one segment per dB from `METER_MIN` to `METER_MAX`,
/// the target window marked with an amber tint, a tick label every 10 dB.
pub(crate) fn draw_level_meter(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    reading: Option<f64>,
    window: (f64, f64),
    compact: bool,
) {
    let w = ui.available_width();
    let bar_h = if compact { 24.0 } else { 32.0 };
    let small = TextStyle::Small.resolve(ui.style());
    let label_h = ui.text_style_height(&TextStyle::Small).max(16.0);
    let (rect, meter_resp) = ui.allocate_exact_size(
        vec2(w, label_h + bar_h + label_h + 8.0),
        egui::Sense::hover(),
    );
    let meter_label = match reading {
        Some(r) => format!(
            "Level meter: {r:.1} dB SPL, target {:.0} to {:.0} dB",
            window.0, window.1
        ),
        None => format!(
            "Level meter: waiting for reading, target {:.0} to {:.0} dB",
            window.0, window.1
        ),
    };
    meter_resp
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, meter_label.clone()));
    let painter = ui.painter_at(rect);
    let bar = egui::Rect::from_min_size(rect.left_top() + vec2(0.0, label_h + 4.0), vec2(w, bar_h));
    let segs = (METER_MAX - METER_MIN) as usize;
    let gap = 2.0;
    let seg_w = (w - gap * (segs as f32 - 1.0)) / segs as f32;
    let x_of = |db: f64| bar.left() + ((db - METER_MIN) / (METER_MAX - METER_MIN)) as f32 * w;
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
