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
    install_fonts, readout_style,
};
use egui::{
    Align, Color32, ComboBox, CornerRadius, DragValue, Frame, Key, Layout, Margin, RichText,
    ScrollArea, Stroke, TextStyle, Vec2, vec2,
};
use flatfield_audio::safety::DEFAULT_CEILING_DBFS;
use flatfield_audio::{
    Backend, DEFAULT_LEVEL_DBFS, DeviceInfo, MeasureError, MeasureRequest, MeasureResult,
    StopHandle, SweepPreset, measure,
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
            backend,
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
        };
        app.refresh_devices();
        app
    }

    /// Force dark or light theme (used by tests/screenshots and manual toggle).
    pub fn set_theme_mode(&mut self, mode: ThemeMode) {
        self.theme_mode = mode;
    }

    /// Whether a measurement is currently playing/recording.
    #[must_use]
    pub fn is_measuring(&self) -> bool {
        self.active_measure.is_some()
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

    /// Re-enumerate audio devices and auto-select default output and UMIK input.
    pub fn refresh_devices(&mut self) {
        match self.backend.devices() {
            Ok(devs) => {
                self.devices = devs;
                self.reconcile_selected_devices();
            }
            Err(err) => {
                self.error_message = Some(format!("Could not list audio devices: {err}"));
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
            self.selected_output = outputs
                .iter()
                .find(|d| d.is_default_output)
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
        dev.default_input_config
            .as_ref()
            .map(|c| format!("{name} · {} kHz", c.sample_rate as f64 / 1000.0))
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
            self.error_message = Some("No speaker output device is selected.".to_string());
            return;
        };
        let Some(input_device) = self.selected_input.clone() else {
            self.error_message = Some("The mic isn't plugged in.".to_string());
            return;
        };

        self.error_message = None;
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
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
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
                        self.error_message = Some(err.plain_message());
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
                    let active = step == StepKind::Measure;
                    let completed = match step {
                        StepKind::Devices => has_devices && has_measurement,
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

                    let frame = Frame::new()
                        .fill(row_fill)
                        .stroke(row_stroke)
                        .corner_radius(CornerRadius::same(RADIUS_CARD))
                        .inner_margin(Margin::symmetric(if collapsed { 8 } else { 12 }, 8));

                    let resp = frame
                        .show(ui, |ui| {
                            ui.set_min_height(24.0);
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                paint_step_indicator(ui, 18.0, active, completed, enabled, tokens);
                                if !collapsed {
                                    ui.add_space(4.0);
                                    ui.label(RichText::new(step.label()).color(text_color));
                                }
                            });
                        })
                        .response;

                    if !enabled {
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
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(
                    RichText::new("Measure response")
                        .heading()
                        .color(tokens.text),
                );
                let subtitle = if let Some(rate_info) = self.selected_input_rate_text() {
                    format!("Nearfield sweep · 50 Hz–20 kHz · {rate_info}")
                } else {
                    "Single-channel nearfield sweep · 50 Hz–20 kHz".to_string()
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
            });

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if self.is_measuring() {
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
                    if ui.add_enabled(!is_measuring, refresh).clicked() {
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
                    let out_label = self
                        .selected_output
                        .as_deref()
                        .unwrap_or("No output device")
                        .to_string();
                    ui.add_enabled_ui(!is_measuring, |ui| {
                        ComboBox::from_id_salt("output_device_combo")
                            .width(combo_w)
                            .selected_text(out_label)
                            .show_ui(ui, |ui| {
                                for dev in &outputs {
                                    let selected =
                                        self.selected_output.as_deref() == Some(dev.name.as_str());
                                    if ui.selectable_label(selected, &dev.name).clicked() {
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
                    let in_label = self
                        .selected_input
                        .as_deref()
                        .unwrap_or("No microphone found")
                        .to_string();
                    ui.add_enabled_ui(!is_measuring, |ui| {
                        ComboBox::from_id_salt("input_device_combo")
                            .width(combo_w)
                            .selected_text(in_label)
                            .show_ui(ui, |ui| {
                                for dev in &inputs {
                                    let selected =
                                        self.selected_input.as_deref() == Some(dev.name.as_str());
                                    if ui.selectable_label(selected, &dev.name).clicked() {
                                        self.selected_input = Some(dev.name.clone());
                                    }
                                }
                            })
                            .response
                            .labelled_by(in_lbl.id);
                    });
                });
            });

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

    fn draw_error_banner(&self, ui: &mut egui::Ui, tokens: &Tokens, msg: &str) {
        Frame::new()
            .fill(tokens.accent_tint)
            .stroke(Stroke::new(1.0, tokens.border))
            .corner_radius(CornerRadius::same(RADIUS_CARD))
            .inner_margin(Margin::symmetric(16, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    paint_warn_glyph(ui, 16.0, tokens.warn);
                    ui.label(RichText::new(msg).color(tokens.text));
                });
            });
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

        // Plot card.
        let avail_h = ui.available_height();
        let summary_reserve = if compact { 84.0 } else { 98.0 };
        let card_chrome = if compact { 58.0 } else { 88.0 };
        let plot_height = (avail_h - summary_reserve - card_chrome - gutter).clamp(72.0, 260.0);

        card_frame(tokens, pad).show(ui, |ui| {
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
            ui.columns(4, |cols| {
                draw_readout_tile(
                    &mut cols[0],
                    tokens,
                    "Arrival",
                    &format!("{:.2} ms", m.result.arrival_s * 1e3),
                    None,
                    false,
                );
                let drift_note = if m.result.drift_corrected {
                    Some("corrected")
                } else {
                    None
                };
                draw_readout_tile(
                    &mut cols[1],
                    tokens,
                    "Clock drift",
                    &format!("{:+.1} ppm", m.result.drift_ppm),
                    drift_note,
                    false,
                );
                draw_readout_tile(
                    &mut cols[2],
                    tokens,
                    "SNR",
                    &format!("{:.1} dB", m.result.snr_db),
                    None,
                    false,
                );
                let clip_note = if m.result.clipping {
                    Some("clipping")
                } else {
                    None
                };
                draw_readout_tile(
                    &mut cols[3],
                    tokens,
                    "Peak",
                    &format!("{:.1} dBFS", m.result.peak_dbfs),
                    clip_note,
                    m.result.clipping,
                );
            });
        });
    }
}

impl eframe::App for FlatfieldApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let tokens = apply_theme_to_ui(ui, self.theme_mode);
        let ctx = ui.ctx().clone();

        // Esc stops any playing sound immediately (SPEC §11).
        if self.is_measuring() && ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.trigger_stop();
        }

        self.poll_background(&ctx);
        self.handle_dropped_files(&ctx);

        let window_size = ctx.input(|i| i.viewport_rect().size());
        let compact = window_size.y < 680.0 || window_size.x < 1040.0;

        self.draw_rail(ui, &tokens, window_size.x);

        let content_margin = if compact { 12 } else { 24 };
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(tokens.bg)
                    .inner_margin(Margin::same(content_margin)),
            )
            .show(ui, |ui| {
                self.draw_header(ui, &tokens, compact);
                ui.add_space(if compact { 6.0 } else { SPACE_MD });

                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.draw_devices_card(ui, &ctx, &tokens, compact);

                        if let Some(msg) = &self.error_message {
                            ui.add_space(SPACE_SM);
                            self.draw_error_banner(ui, &tokens, msg);
                        }

                        ui.add_space(if compact { 8.0 } else { CARD_GUTTER });
                        self.draw_results_area(ui, &tokens, compact);
                    });
            });
    }
}

fn card_frame(tokens: &Tokens, pad: i8) -> Frame {
    Frame::new()
        .fill(tokens.surface_card)
        .stroke(Stroke::new(1.0, tokens.border))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin::same(pad))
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
