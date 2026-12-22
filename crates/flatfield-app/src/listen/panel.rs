//! The "Listen" card on Review and its background prepare/play polling.

use super::{
    CacheKey, ListenSource, Mode, PreparedListen, export_correction_for_listen, prepare_program,
    song,
};
use crate::app::{FlatfieldApp, NotReady, Screen};
use crate::icons::paint_warn_glyph;
use crate::theme::{
    CARD_PADDING, MIN_HIT_TARGET, PRIMARY_BTN_HEIGHT, RADIUS_CARD, RADIUS_CHIP, SPACE_SM, SPACE_XS,
    Tokens, heading_style,
};
use crate::views::chrome::card_frame;
use crate::worker::Worker;
use egui::{
    Align, Color32, CornerRadius, Key, Layout, Modifiers, RichText, Stroke, TextStyle, WidgetInfo,
    vec2,
};
use flatfield_audio::{AudioError, ListenControls, ListenStreamRequest, SinkGain, StopHandle};
use std::sync::{Arc, atomic::Ordering};
use std::task::{Context, Poll};

const FILTER_WARN: &str = "A sound filter (such as EasyEffects or a filter chain) may already be \
    running. Turn it off while listening so the correction isn't applied twice.";
const VOLUME_CHANGED_BEFORE_PLAY: &str =
    "The volume changed since Level, so check it on the Level page before listening.";

fn small_label(ui: &mut egui::Ui, text: &str, color: Color32) {
    let rich = RichText::new(text)
        .text_style(TextStyle::Small)
        .color(color);
    ui.add(egui::Label::new(rich).wrap());
}

fn source_chip(ui: &mut egui::Ui, tokens: &Tokens, text: &str, selected: bool) -> bool {
    let (fill, border) = if selected {
        (tokens.accent_tint, tokens.accent)
    } else {
        (tokens.surface_input, tokens.border)
    };
    let button = egui::Button::new(text)
        .fill(fill)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(RADIUS_CHIP))
        .min_size(vec2(0.0, MIN_HIT_TARGET))
        .wrap();
    ui.add(button).clicked()
}

fn switch_button(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    text: &str,
    active: bool,
    width: f32,
    height: f32,
) -> bool {
    // Tinted like the chosen source: solid amber is only for the screen's next step.
    let (fill, border, border_width) = if active {
        (tokens.accent_tint, tokens.accent, 1.5)
    } else {
        (tokens.surface_input, tokens.border, 1.0)
    };
    let button = egui::Button::new(RichText::new(text).color(tokens.text).strong())
        .fill(fill)
        .stroke(Stroke::new(border_width, border))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .min_size(vec2(width, height))
        .wrap();
    ui.add(button).clicked()
}

impl FlatfieldApp {
    fn refuse_if_volume_moved(&mut self, output: &str, expected: Option<&SinkGain>) -> bool {
        let moved = expected.is_some_and(|b| {
            self.backend
                .output_volume(output)
                .is_some_and(|c| c.moved_from(b))
        });
        if moved {
            self.invalidate_level_check();
            self.listen.error = Some(VOLUME_CHANGED_BEFORE_PLAY.into());
        }
        moved
    }

    fn launch_listen(
        &mut self,
        ctx: &egui::Context,
        ready: &crate::app::ReadyToMeasure,
        prep: PreparedListen,
    ) {
        if self.refuse_if_volume_moved(ready.output_name(), ready.output_volume()) {
            return;
        }
        if prep.truncated {
            self.listen.note = Some("Playing the first minute.".into());
        }
        let stop = StopHandle::new();
        let controls = Arc::new(
            ListenControls::new(self.listen.corrected)
                .with_expected_volume(ready.output_volume().cloned()),
        );
        let request = ListenStreamRequest {
            dry: Arc::clone(&prep.dry),
            wet: Arc::clone(&prep.wet),
            sample_rate: prep.sample_rate,
            ceiling_dbfs: prep.ceiling_dbfs,
            stop: stop.clone(),
            controls: Arc::clone(&controls),
        };
        let (backend, output_name) = (Arc::clone(&self.backend), ready.output_name().to_string());
        let done = Worker::start(ctx, move || backend.play_listen(&output_name, request));
        self.listen.mode = Mode::Playing {
            stop,
            controls,
            total_frames: prep.dry[0].len(),
            sample_rate: prep.sample_rate,
            done,
        };
    }

    fn start_listen(&mut self, ctx: &egui::Context) {
        self.listen.error = None;
        self.listen.note = None;
        if !matches!(self.listen.mode, Mode::Idle) {
            return;
        }
        let Ok(ready) = self.connected.ready_to_measure() else {
            return;
        };
        if self.refuse_if_volume_moved(ready.output_name(), ready.output_volume()) {
            return;
        }
        let Some(solved) = self.review.solved() else {
            return;
        };
        let sample_rate = self
            .connected
            .output_name()
            .and_then(|name| {
                self.devices
                    .iter()
                    .find(|dev| dev.is_output && dev.name == name)
            })
            .and_then(|dev| dev.default_output_config.as_ref())
            .map_or(48_000, |cfg| cfg.sample_rate);
        let has_subwoofer = self.has_subwoofer();
        let key = CacheKey {
            generation: solved.generation,
            source: self.listen.source.clone(),
            sample_rate,
            digital_dbfs_bits: ready.digital_dbfs().to_bits(),
            has_subwoofer,
        };
        if let Some((cached_key, prepared)) = &self.listen.cached
            && *cached_key == key
        {
            let prepared = prepared.clone();
            return self.launch_listen(ctx, &ready, prepared);
        }
        let source = self.listen.source.clone();
        let solved = solved.clone();
        self.listen.want_play = true;
        self.listen.mode = Mode::Preparing(Worker::start(ctx, move || {
            let (raw, truncated) = match &source {
                ListenSource::Music => (song::builtin_music(sample_rate), false),
                ListenSource::Noise => (song::builtin_noise(sample_rate), false),
                ListenSource::Song { path, .. } => {
                    let decoded = song::decode_song(path, sample_rate)?;
                    (decoded.samples, decoded.truncated)
                }
            };
            let (correction, high_pass) = export_correction_for_listen(&solved, has_subwoofer);
            let mut prepared = prepare_program(raw, sample_rate, &correction, high_pass, &ready)?;
            prepared.truncated = truncated;
            Ok((key, prepared))
        }));
    }

    pub(crate) fn poll_listen(&mut self, ctx: &egui::Context) {
        let ready = self.connected.ready_to_measure().ok();
        if (self.screen != Screen::Review || ready.is_none()) && self.listen.is_playing() {
            self.listen.stop();
        }
        if let Some(mut future) = self.listen.pending_pick.take() {
            let waker = crate::app::devices::repaint_waker(ctx);
            match future.as_mut().poll(&mut Context::from_waker(&waker)) {
                Poll::Ready(Some(path)) => {
                    let name = path
                        .file_name()
                        .map_or_else(|| "Song".into(), |name| name.to_string_lossy().into());
                    self.listen.set_source(ListenSource::Song { name, path });
                    self.listen.want_play = ready.is_some();
                }
                Poll::Ready(None) => {}
                Poll::Pending => self.listen.pending_pick = Some(future),
            }
        }
        match &self.listen.mode {
            Mode::Preparing(worker) => {
                if let Some(result) = worker.poll() {
                    self.listen.mode = Mode::Idle;
                    match result {
                        Ok(Ok((key, prepared))) => {
                            self.listen.cached = Some((key, prepared.clone()));
                            if std::mem::take(&mut self.listen.want_play)
                                && let Some(proof) = &ready
                            {
                                self.launch_listen(ctx, proof, prepared);
                            }
                        }
                        Ok(Err(message)) => {
                            self.listen.want_play = false;
                            self.listen.error = Some(message);
                        }
                        Err(()) => {
                            self.listen.want_play = false;
                            self.listen.error = Some("Couldn't prepare this audio.".into());
                        }
                    }
                }
            }
            Mode::Playing { done, .. } => {
                if let Some(result) = done.audio_result() {
                    self.listen.mode = Mode::Idle;
                    if let Err(err) = result {
                        let invalidates = match &err {
                            AudioError::Backend(m) => {
                                let l = m.to_ascii_lowercase();
                                ["volume", "disconnect", "device", "stream error"]
                                    .iter()
                                    .any(|k| l.contains(k))
                            }
                            _ => true,
                        };
                        if invalidates {
                            self.invalidate_level_check();
                        }
                        let message = match err {
                            AudioError::Backend(msg) | AudioError::NotDirect(msg) => msg,
                            other => other.to_string(),
                        };
                        self.listen.error = Some(message);
                    }
                } else {
                    ctx.request_repaint_after(std::time::Duration::from_millis(50));
                }
            }
            Mode::Idle => {
                if self.listen.want_play && ready.is_some() {
                    self.start_listen(ctx);
                }
            }
        }
    }

    /// Draw the "Listen" panel on Review. Called once from `draw_review_screen`.
    pub(crate) fn draw_listen_panel(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        tokens: &Tokens,
        compact: bool,
    ) {
        if self.review.solved().is_none() {
            return;
        }
        let ready = self.connected.ready_to_measure();
        let playing = self.listen.is_playing();
        let preparing = matches!(self.listen.mode, Mode::Preparing(_));
        if playing
            && !ctx.egui_wants_keyboard_input()
            && ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Space))
        {
            self.listen.set_corrected(!self.listen.corrected);
            ctx.request_repaint();
        }
        ui.add_space(SPACE_SM);
        let pad = if compact { 12 } else { CARD_PADDING as i8 };
        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Listen")
                    .text_style(heading_style())
                    .color(tokens.text),
            );
            small_label(
                ui,
                "Compare without and with correction at the same loudness. Space switches.",
                tokens.text_muted,
            );
            let effects_warning = self
                .backend
                .listen_effects_warning()
                .or_else(|| self.effects_note.as_ref().map(|_| FILTER_WARN.into()));
            if let Some(warning) = effects_warning {
                ui.add_space(SPACE_XS);
                ui.horizontal(|ui| {
                    paint_warn_glyph(ui, 16.0, tokens.warn);
                    small_label(ui, &warning, tokens.warn);
                });
            }
            if let Err(not_ready) = &ready {
                let (msg, color) = self.listen.error.as_deref().map_or_else(
                    || {
                        let m = match not_ready {
                            NotReady::LevelNotChecked => {
                                "Check the volume on the Level page before listening.".into()
                            }
                            other => other.plain_message(),
                        };
                        (m, tokens.text_muted)
                    },
                    |e| (e.to_string(), tokens.danger),
                );
                ui.add_space(SPACE_XS);
                ui.add(egui::Label::new(RichText::new(msg).color(color)).wrap());
                if matches!(not_ready, NotReady::LevelNotChecked)
                    && self.step_unlocked(Screen::Level)
                {
                    ui.add_space(SPACE_XS);
                    if ui
                        .add(egui::Button::new("Go to Level").min_size(vec2(120.0, MIN_HIT_TARGET)))
                        .clicked()
                    {
                        self.set_screen(Screen::Level);
                        ctx.request_discard("go to level");
                    }
                }
                return;
            }
            ui.add_space(SPACE_SM);
            ui.horizontal_wrapped(|ui| {
                if source_chip(
                    ui,
                    tokens,
                    "Music passage",
                    self.listen.source == ListenSource::Music,
                ) {
                    self.listen.set_source(ListenSource::Music);
                }
                if source_chip(
                    ui,
                    tokens,
                    "Shaped noise",
                    self.listen.source == ListenSource::Noise,
                ) {
                    self.listen.set_source(ListenSource::Noise);
                }
                let (song_label, is_song) = match &self.listen.source {
                    ListenSource::Song { name, .. } => (format!("Song: {name}"), true),
                    _ => ("Choose a song…".into(), false),
                };
                if source_chip(ui, tokens, &song_label, is_song)
                    && self.listen.pending_pick.is_none()
                {
                    self.listen.pending_pick = Some(Box::pin(async {
                        rfd::AsyncFileDialog::new()
                            .set_title("Choose a song (WAV, FLAC, or MP3)")
                            .add_filter("Audio", &["wav", "flac", "mp3"])
                            .pick_file()
                            .await
                            .map(|handle| handle.path().to_path_buf())
                    }));
                }
            });
            ui.add_space(SPACE_SM);
            let avail_w = ui.available_width();
            let gap = ui.spacing().item_spacing.x;
            let body_h = ui.text_style_height(&TextStyle::Body);
            let stack_switch = avail_w < 19.0 * body_h;
            let corrected = self.listen.corrected;
            let mut chosen_side = None;
            if stack_switch {
                if switch_button(
                    ui,
                    tokens,
                    "Without correction",
                    playing && !corrected,
                    avail_w,
                    PRIMARY_BTN_HEIGHT,
                ) {
                    chosen_side = Some(false);
                }
                ui.add_space(SPACE_XS);
                if switch_button(
                    ui,
                    tokens,
                    "With correction",
                    playing && corrected,
                    avail_w,
                    PRIMARY_BTN_HEIGHT,
                ) {
                    chosen_side = Some(true);
                }
            } else {
                let half_w = ((avail_w - gap) / 2.0).max(90.0);
                let btn_h = PRIMARY_BTN_HEIGHT.max(body_h * 1.9);
                ui.horizontal(|ui| {
                    if switch_button(
                        ui,
                        tokens,
                        "Without correction",
                        playing && !corrected,
                        half_w,
                        btn_h,
                    ) {
                        chosen_side = Some(false);
                    }
                    if switch_button(
                        ui,
                        tokens,
                        "With correction",
                        playing && corrected,
                        half_w,
                        btn_h,
                    ) {
                        chosen_side = Some(true);
                    }
                });
            }
            if let Some(side) = chosen_side {
                self.listen.set_corrected(side);
                if !playing {
                    self.start_listen(ctx);
                }
            }
            ui.add_space(SPACE_SM);
            let (pos_frames, total_frames, sample_rate) =
                match (&self.listen.mode, &self.listen.cached) {
                    (
                        Mode::Playing {
                            controls,
                            total_frames,
                            sample_rate,
                            ..
                        },
                        _,
                    ) => (
                        controls.pos_frames.load(Ordering::Relaxed),
                        *total_frames,
                        *sample_rate,
                    ),
                    (_, Some((_, prepared))) => (0, prepared.dry[0].len(), prepared.sample_rate),
                    _ => (0, 0, 48_000),
                };
            let rate_f = f64::from(sample_rate.max(1));
            let mut fraction = if total_frames > 0 {
                pos_frames as f32 / total_frames as f32
            } else {
                0.0
            };
            let small_font = TextStyle::Small.resolve(ui.style());
            let time_w = ui
                .fonts_mut(|fonts| {
                    fonts
                        .layout_no_wrap("0:00".into(), small_font, tokens.text_muted)
                        .size()
                        .x
                })
                .ceil()
                + 6.0;
            ui.horizontal(|ui| {
                let draw_time = |ui: &mut egui::Ui, secs: f64| {
                    let whole = secs.max(0.0).floor() as u64;
                    let text = RichText::new(format!("{}:{:02}", whole / 60, whole % 60))
                        .monospace()
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted);
                    ui.label(text);
                };
                draw_time(ui, pos_frames as f64 / rate_f);
                let slider_w = (ui.available_width() - time_w - gap * 2.0).max(40.0);
                ui.spacing_mut().slider_width = slider_w;
                let slider = ui.add_enabled(
                    total_frames > 0,
                    egui::Slider::new(&mut fraction, 0.0..=1.0).show_value(false),
                );
                slider.widget_info(|| {
                    WidgetInfo::slider(total_frames > 0, f64::from(fraction), "Playback position")
                });
                if slider.changed()
                    && let Mode::Playing {
                        controls,
                        total_frames,
                        ..
                    } = &self.listen.mode
                {
                    let target = ((fraction * *total_frames as f32).round() as usize)
                        .min(total_frames.saturating_sub(1));
                    controls.seek_to.store(target, Ordering::SeqCst);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    draw_time(ui, total_frames as f64 / rate_f);
                });
            });
            let status = self
                .listen
                .error
                .as_deref()
                .map(|err| (err, tokens.danger))
                .or_else(|| {
                    preparing.then_some(("Preparing loudness-matched audio…", tokens.text_muted))
                })
                .or_else(|| {
                    self.listen
                        .note
                        .as_deref()
                        .map(|note| (note, tokens.text_muted))
                });
            if let Some((message, color)) = status {
                ui.add_space(SPACE_XS);
                small_label(ui, message, color);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use crate::{FlatfieldApp, Screen, safe_level::LevelReading};
    use egui_kittest::{Harness, kittest::Queryable as _};
    use flatfield_audio::{Backend, FakeBackend, SinkGain};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    #[test]
    fn volume_changed_before_first_play_plays_nothing_and_offers_level() {
        let dir = std::env::temp_dir().join(format!("ff-prevol-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.flatfield");
        let fix = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/old_session_2spot.flatfield");
        std::fs::copy(fix, &path).unwrap();
        let fake = Arc::new(FakeBackend::delay_gain(0, 1.0));
        *fake.output_volume.lock().unwrap() = Some(SinkGain {
            volume: Some(1.0),
            mute: Some(false),
            channel_volumes: vec![1.0, 1.0],
        });
        let (store, be) = (dir.clone(), Arc::clone(&fake) as Arc<dyn Backend>);
        let mut h = Harness::builder()
            .with_size(egui::Vec2::new(1280.0, 900.0))
            .build_eframe(move |cc| {
                let mut app = FlatfieldApp::new(cc, be, true);
                app.set_session_store(Some(store), None);
                app
            });
        let wait = |h: &mut Harness<'_, FlatfieldApp>, f: fn(&FlatfieldApp) -> bool| {
            let t0 = Instant::now();
            while !f(h.state()) {
                assert!(t0.elapsed() < Duration::from_secs(60));
                h.step();
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        wait(&mut h, |s| !s.devices_loading());
        h.state_mut().open_session(&path);
        wait(&mut h, |s| s.solved_review().is_some());
        h.state_mut().assume_level_reading(LevelReading {
            bands: vec![(1_000.0, 72.0)],
            calibrated: true,
        });
        h.run_steps(2);
        fake.output_volume
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .channel_volumes = vec![0.5, 0.5];
        h.get_by_label("With correction").click_accesskit();
        h.run_steps(3);
        assert!(fake.loop_peaks.lock().unwrap().is_empty());
        assert!(h.state().connected().ready_to_measure().is_err());
        assert!(
            h.query_by_label_contains("The volume changed since Level")
                .is_some()
        );
        h.get_by_label("Go to Level").click_accesskit();
        h.run_steps(2);
        assert_eq!(h.state().screen(), Screen::Level);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
