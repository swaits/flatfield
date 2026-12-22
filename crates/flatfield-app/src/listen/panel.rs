//! The "Listen" card on Review and its background prepare/play polling.

use super::{
    CacheKey, ListenSource, Mode, PreparedListen, audio, export_correction_for_listen,
    prepare_program,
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
    Align, Color32, CornerRadius, Key, Layout, Modifiers, RichText, Stroke, TextStyle, vec2,
};
use flatfield_audio::{AudioError, ListenControls, ListenStreamRequest, StopHandle};
use std::sync::{Arc, atomic::Ordering};
use std::task::{Context, Poll};

const FILTER_WARN: &str = "A sound filter (such as EasyEffects or a filter chain) may already be \
    running. Turn it off while listening so the correction isn't applied twice.";

fn small_lbl(ui: &mut egui::Ui, txt: &str, col: Color32) {
    ui.add(egui::Label::new(RichText::new(txt).text_style(TextStyle::Small).color(col)).wrap());
}

fn chip(ui: &mut egui::Ui, t: &Tokens, txt: &str, on: bool) -> bool {
    let (f, b) = if on {
        (t.accent_tint, t.accent)
    } else {
        (t.surface_input, t.border)
    };
    let w = egui::Button::new(txt)
        .fill(f)
        .stroke(Stroke::new(1.0, b))
        .corner_radius(CornerRadius::same(RADIUS_CHIP))
        .min_size(vec2(0.0, MIN_HIT_TARGET));
    ui.add(w).clicked()
}

fn seg(ui: &mut egui::Ui, t: &Tokens, txt: &str, on: bool, w: f32) -> bool {
    let (f, c, b, bw) = if on {
        (t.accent, t.accent_on, t.accent, 1.5)
    } else {
        (t.surface_input, t.text, t.border, 1.0)
    };
    let s = vec2(w, PRIMARY_BTN_HEIGHT);
    let btn = egui::Button::new(RichText::new(txt).color(c).strong())
        .fill(f)
        .stroke(Stroke::new(bw, b))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .min_size(s)
        .wrap();
    ui.add_sized(s, btn).clicked()
}

fn stop_btn(ui: &mut egui::Ui, t: &Tokens, playing: bool, enabled: bool, s: egui::Vec2) -> bool {
    let (c, b) = if playing {
        (t.danger, t.danger)
    } else {
        (t.text_muted, t.border)
    };
    let btn = egui::Button::new(RichText::new("Stop").color(c))
        .fill(t.surface_card)
        .stroke(Stroke::new(1.0, b))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .min_size(s);
    ui.add_enabled_ui(enabled, |ui| ui.add_sized(s, btn))
        .inner
        .clicked()
}

impl FlatfieldApp {
    fn launch_listen(&mut self, ctx: &egui::Context, out: String, p: PreparedListen) {
        if p.truncated {
            self.listen.note = Some(format!(
                "Playing the first {} seconds of this song.",
                audio::MAX_SONG_SECS
            ));
        }
        let (stop, ctrl) = (
            StopHandle::new(),
            Arc::new(ListenControls::new(self.listen.corrected)),
        );
        let req = ListenStreamRequest {
            dry: Arc::clone(&p.dry),
            wet: Arc::clone(&p.wet),
            sample_rate: p.sample_rate,
            ceiling_dbfs: p.ceiling_dbfs,
            stop: stop.clone(),
            controls: Arc::clone(&ctrl),
        };
        let be = Arc::clone(&self.backend);
        let done = Worker::start(ctx, move || be.play_listen(&out, req));
        self.listen.mode = Mode::Playing {
            stop,
            ctrl,
            total: p.dry[0].len(),
            rate: p.sample_rate,
            done,
        };
    }

    fn start_listen(&mut self, ctx: &egui::Context) {
        (self.listen.error, self.listen.note) = (None, None);
        if !matches!(self.listen.mode, Mode::Idle) {
            return;
        }
        let (Ok(ready), Some(solved)) = (self.connected.ready_to_measure(), self.review.solved())
        else {
            return;
        };
        let rate = self
            .connected
            .output_name()
            .and_then(|n| self.devices.iter().find(|d| d.is_output && d.name == n))
            .and_then(|d| d.default_output_config.as_ref())
            .map_or(48_000, |c| c.sample_rate);
        let (sub, bits) = (self.has_subwoofer(), ready.digital_dbfs().to_bits());
        let key: CacheKey = (
            solved.generation,
            self.listen.source.clone(),
            rate,
            bits,
            sub,
        );
        if let Some((k, p)) = &self.listen.cached
            && *k == key
        {
            return self.launch_listen(ctx, ready.output_name().into(), p.clone());
        }
        let (src, solved) = (self.listen.source.clone(), solved.clone());
        self.listen.want_play = true;
        self.listen.mode = Mode::Preparing(Worker::start(ctx, move || {
            let (raw, trunc) = match &src {
                ListenSource::Music => (audio::builtin_music(rate), false),
                ListenSource::Noise => (audio::builtin_noise(rate), false),
                ListenSource::Song { path, .. } => {
                    let d = audio::decode_song(path, rate)?;
                    (d.samples, d.truncated)
                }
            };
            let (corr, hp) = export_correction_for_listen(&solved, sub);
            let mut p = prepare_program(raw, rate, &corr, hp, &ready)?;
            p.truncated = trunc;
            Ok((key, p))
        }));
    }

    pub(crate) fn poll_listen(&mut self, ctx: &egui::Context) {
        let ready = self.connected.ready_to_measure().ok();
        if (self.screen != Screen::Review || ready.is_none()) && self.listen.is_playing() {
            self.listen.stop();
        }
        if let Some(mut fut) = self.listen.pending_pick.take() {
            let w = crate::app::devices::repaint_waker(ctx);
            match fut.as_mut().poll(&mut Context::from_waker(&w)) {
                Poll::Ready(Some(path)) => {
                    let name = path
                        .file_name()
                        .map_or_else(|| "Song".into(), |n| n.to_string_lossy().into());
                    self.listen.set_source(ListenSource::Song { name, path });
                    self.listen.want_play = ready.is_some();
                }
                Poll::Ready(None) => {}
                Poll::Pending => self.listen.pending_pick = Some(fut),
            }
        }
        match &self.listen.mode {
            Mode::Preparing(w) => {
                if let Some(res) = w.poll() {
                    self.listen.mode = Mode::Idle;
                    match res {
                        Ok(Ok((k, p))) => {
                            self.listen.cached = Some((k, p.clone()));
                            if std::mem::take(&mut self.listen.want_play)
                                && let Some(r) = &ready
                            {
                                self.launch_listen(ctx, r.output_name().into(), p);
                            }
                        }
                        Ok(Err(m)) => (self.listen.want_play, self.listen.error) = (false, Some(m)),
                        Err(()) => {
                            (self.listen.want_play, self.listen.error) =
                                (false, Some("Couldn't prepare this audio.".into()))
                        }
                    }
                }
            }
            Mode::Playing { done, .. } => {
                if let Some(res) = done.audio_result() {
                    self.listen.mode = Mode::Idle;
                    if let Err(e) = res {
                        self.listen.error = Some(match e {
                            AudioError::Backend(m) | AudioError::NotDirect(m) => m,
                            o => o.to_string(),
                        });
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
        t: &Tokens,
        compact: bool,
    ) {
        if self.review.solved().is_none() {
            return;
        }
        let ready = self.connected.ready_to_measure();
        let (playing, prep) = (
            self.listen.is_playing(),
            matches!(self.listen.mode, Mode::Preparing(_)),
        );
        if playing
            && !ctx.egui_wants_keyboard_input()
            && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Space))
        {
            self.listen.set_corrected(!self.listen.corrected);
            ctx.request_repaint();
        }
        ui.add_space(SPACE_SM);
        card_frame(t, if compact { 12 } else { CARD_PADDING as i8 }).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Listen")
                    .text_style(heading_style())
                    .color(t.text),
            );
            small_lbl(
                ui,
                "Compare without and with correction at the same loudness. Space switches.",
                t.text_muted,
            );
            let warn = self
                .backend
                .listen_effects_warning()
                .or_else(|| self.effects_note.as_ref().map(|_| FILTER_WARN.into()));
            if let Some(w) = warn {
                ui.add_space(SPACE_XS);
                ui.horizontal_wrapped(|ui| {
                    paint_warn_glyph(ui, 16.0, t.warn);
                    small_lbl(ui, &w, t.warn);
                });
            }
            if let Err(err) = ready {
                let msg = match err {
                    NotReady::LevelNotChecked => {
                        "Check the volume on the Level page before listening.".into()
                    }
                    o => o.plain_message(),
                };
                ui.add_space(SPACE_XS);
                ui.add(egui::Label::new(RichText::new(msg).color(t.text_muted)).wrap());
                return;
            }
            ui.add_space(SPACE_SM);
            ui.horizontal_wrapped(|ui| {
                if chip(
                    ui,
                    t,
                    "Music passage",
                    self.listen.source == ListenSource::Music,
                ) {
                    self.listen.set_source(ListenSource::Music);
                }
                if chip(
                    ui,
                    t,
                    "Shaped noise",
                    self.listen.source == ListenSource::Noise,
                ) {
                    self.listen.set_source(ListenSource::Noise);
                }
                let (sl, is_s) = match &self.listen.source {
                    ListenSource::Song { name, .. } => (format!("Song: {name}"), true),
                    _ => ("Choose a song…".into(), false),
                };
                if chip(ui, t, &sl, is_s) && self.listen.pending_pick.is_none() {
                    self.listen.pending_pick = Some(Box::pin(async {
                        rfd::AsyncFileDialog::new()
                            .set_title("Choose a song (WAV, FLAC, or MP3)")
                            .add_filter("Audio", &["wav", "flac", "mp3"])
                            .pick_file()
                            .await
                            .map(|h| h.path().to_path_buf())
                    }));
                }
            });
            ui.add_space(SPACE_SM);
            let (aw, gap, stop_w) = (ui.available_width(), ui.spacing().item_spacing.x, 96.0);
            let narrow = aw < 520.0;
            let seg_w = if narrow {
                ((aw - gap) / 2.0).max(90.0)
            } else {
                ((aw - stop_w - gap * 2.0) / 2.0).max(140.0)
            };
            let (corr, mut side, mut stopped) = (self.listen.corrected, None, false);
            ui.horizontal(|ui| {
                if seg(ui, t, "Without correction", playing && !corr, seg_w) {
                    side = Some(false);
                }
                if seg(ui, t, "With correction", playing && corr, seg_w) {
                    side = Some(true);
                }
                if !narrow
                    && stop_btn(
                        ui,
                        t,
                        playing,
                        playing || prep,
                        vec2(stop_w, PRIMARY_BTN_HEIGHT),
                    )
                {
                    stopped = true;
                }
            });
            if narrow {
                ui.add_space(SPACE_XS);
                stopped |= stop_btn(ui, t, playing, playing || prep, vec2(aw, MIN_HIT_TARGET));
            }
            if stopped {
                self.listen.stop();
            } else if let Some(on) = side {
                self.listen.set_corrected(on);
                if !playing {
                    self.start_listen(ctx);
                }
            }
            ui.add_space(SPACE_SM);
            let (pos, total, rate) = match (&self.listen.mode, &self.listen.cached) {
                (
                    Mode::Playing {
                        ctrl, total, rate, ..
                    },
                    _,
                ) => (ctrl.pos_frames.load(Ordering::Relaxed), *total, *rate),
                (_, Some((_, p))) => (0, p.dry[0].len(), p.sample_rate),
                _ => (0, 0, 48_000),
            };
            let (rf, mut frac) = (
                f64::from(rate.max(1)),
                if total > 0 {
                    pos as f32 / total as f32
                } else {
                    0.0
                },
            );
            ui.horizontal(|ui| {
                let ts = |ui: &mut egui::Ui, s: f64| {
                    let sec = s.max(0.0).floor() as u64;
                    let rt = RichText::new(format!("{}:{:02}", sec / 60, sec % 60))
                        .monospace()
                        .text_style(TextStyle::Small)
                        .color(t.text_muted);
                    ui.label(rt);
                };
                ts(ui, pos as f64 / rf);
                ui.spacing_mut().slider_width = (ui.available_width() - 48.0).max(80.0);
                if ui
                    .add_enabled(
                        total > 0,
                        egui::Slider::new(&mut frac, 0.0..=1.0).show_value(false),
                    )
                    .changed()
                    && let Mode::Playing { ctrl, total, .. } = &self.listen.mode
                {
                    ctrl.seek_to.store(
                        ((frac * *total as f32).round() as usize).min(total.saturating_sub(1)),
                        Ordering::SeqCst,
                    );
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ts(ui, total as f64 / rf)
                });
            });
            let msg = self
                .listen
                .error
                .as_deref()
                .map(|e| (e, t.danger))
                .or_else(|| prep.then_some(("Preparing loudness-matched audio…", t.text_muted)))
                .or_else(|| self.listen.note.as_deref().map(|n| (n, t.text_muted)));
            if let Some((m, col)) = msg {
                ui.add_space(SPACE_XS);
                small_lbl(ui, m, col);
            }
        });
    }
}
