//! The frame around every page: side rail, header, bottom bar, banners, and shared buttons and cards.

use crate::icons::{
    paint_brand_mark, paint_home_indicator, paint_status_dot, paint_step_indicator,
    paint_stop_glyph, paint_theme_glyph, paint_warn_glyph,
};
use crate::theme::{
    BOTTOM_BAR_HEIGHT, MIN_HIT_TARGET, PRIMARY_BTN_HEIGHT, PRIMARY_BTN_MIN_WIDTH, RADIUS_CARD,
    RAIL_COLLAPSE_BREAKPOINT, RAIL_COLLAPSED_WIDTH, RAIL_WIDTH, SPACE_MD, SPACE_SM, SPACE_XS,
    ThemeMode, Tokens, heading_style,
};
use egui::{
    Align, Color32, CornerRadius, Frame, Layout, Margin, Rect, RichText, Stroke, TextStyle, Vec2,
    vec2,
};

use crate::app::steps::*;
use crate::app::*;
use crate::session_io::*;

pub mod connect;
pub mod home;
pub mod scenario;
pub mod setup;

impl FlatfieldApp {
    pub(crate) fn draw_rail(&mut self, ui: &mut egui::Ui, tokens: &Tokens, window_width: f32) {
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
                    let row_h = 40.0_f32.max(ui.text_style_height(&TextStyle::Body) + 16.0);
                    let row_w = ui.available_width();
                    let busy = self.is_measuring() || self.is_opening();
                    let clickable = !busy && unlocked;
                    let sense = if clickable {
                        egui::Sense::click()
                    } else {
                        egui::Sense::hover()
                    };
                    let (rect, resp) = ui.allocate_exact_size(vec2(row_w, row_h), sense);
                    let a11y_label = if locked {
                        format!("{label} (locked)")
                    } else {
                        label.to_string()
                    };
                    resp.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::Role::Button,
                            clickable,
                            active,
                            &a11y_label,
                        )
                    });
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
                    let btn_font = TextStyle::Small.resolve(ui.style());
                    let btn_h = 32.0_f32.max(ui.text_style_height(&TextStyle::Body) + 10.0);
                    let btn_size = vec2(
                        if collapsed {
                            40.0
                        } else {
                            ui.available_width()
                        },
                        btn_h,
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
                            btn_font,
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

    pub(crate) fn draw_header(&self, ui: &mut egui::Ui, tokens: &Tokens, compact: bool) {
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
        let stop_size = stop_sound_size(ui, narrow);
        let right = ui.available_rect_before_wrap().right();
        let title_rect = ui
            .horizontal(|ui| {
                let title_rect = ui
                    .vertical(|ui| {
                        let heading =
                            egui::Label::new(RichText::new(title).heading().color(tokens.text));
                        let title = if playing && narrow {
                            ui.scope(|ui| {
                                ui.set_max_width(
                                    (ui.available_width() - stop_size.x - SPACE_SM).max(80.0),
                                );
                                ui.add(heading.wrap())
                            })
                            .inner
                        } else {
                            ui.add(heading.wrap())
                        };
                        ui.add(
                            egui::Label::new(
                                RichText::new(subtitle)
                                    .text_style(if compact {
                                        TextStyle::Small
                                    } else {
                                        TextStyle::Body
                                    })
                                    .color(tokens.text_muted),
                            )
                            .wrap(),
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
                    right - stop_size.x,
                    title_rect.center().y - stop_size.y / 2.0,
                ),
                stop_size,
            );
            let mut slot = ui.new_child(egui::UiBuilder::new().max_rect(at));
            self.draw_stop_sound(&mut slot, tokens, true);
        }
    }

    /// The header's "Stop sound" button, shown while a sound plays.
    /// `narrow` says "Stop (Esc)" so a page title beside it on a phone-width window wraps cleanly.
    pub(crate) fn draw_stop_sound(&self, ui: &mut egui::Ui, tokens: &Tokens, narrow: bool) {
        let size = stop_sound_size(ui, narrow);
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
            resp.rect.left_center() + vec2(18.0, 0.0),
            Vec2::splat(16.0),
        );
        paint_stop_glyph(painter, glyph_rect, tokens.danger);
        let font = egui::FontId::new(
            TextStyle::Button.resolve(ui.style()).size,
            egui::FontFamily::Name("semibold".into()),
        );
        painter.text(
            resp.rect.left_center() + vec2(32.0, 0.0),
            egui::Align2::LEFT_CENTER,
            if narrow {
                "Stop (Esc)"
            } else {
                "Stop sound (Esc)"
            },
            font,
            tokens.danger,
        );
        if resp.clicked() {
            self.trigger_stop();
        }
        resp.on_hover_text("Stop sound (Esc)");
    }

    /// Height needed by the bottom bar at the current text scale.
    pub(crate) fn bottom_bar_height(&self, ui: &egui::Ui) -> f32 {
        let btn_line_h = ui.text_style_height(&TextStyle::Button);
        let btn_h = PRIMARY_BTN_HEIGHT.max(2.0 * btn_line_h + 10.0);
        BOTTOM_BAR_HEIGHT.max(btn_h + 28.0)
    }

    /// Bottom bar: Back on the left, status in the middle, the one primary
    /// "Next: …" on the right (plus "Measure this spot again" after a spot).
    pub(crate) fn draw_bottom_bar(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        tokens: &Tokens,
        rect: Rect,
    ) {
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
        let btn_font = TextStyle::Button.resolve(ui.style());
        let back_text_w = ui
            .painter()
            .layout_no_wrap("Back".to_string(), btn_font, tokens.text)
            .size()
            .x;
        let (back_w, primary_w) = if narrow {
            (56.0_f32.max(back_text_w + 18.0), 0.0)
        } else {
            (120.0_f32.max(back_text_w + 24.0), PRIMARY_BTN_MIN_WIDTH)
        };
        let btn_h = PRIMARY_BTN_HEIGHT.max(2.0 * ui.text_style_height(&TextStyle::Button) + 10.0);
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
        ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
            egui::Panel::bottom("bottom_bar")
                .exact_size(rect.height())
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
                        // to two lines (inside `btn_h`) and share the width left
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
                            let mut fit =
                                shared_button_widths(ui, labels(again_label, &primary), free);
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
                            let back = egui::Button::new("Back").min_size(vec2(back_w, btn_h));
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
                                .min_size(vec2(primary_w, btn_h));
                                let clicked = if narrow {
                                    ui.add_enabled_ui(enabled, |ui| {
                                        ui.add_sized(vec2(widths.1, btn_h), btn.wrap())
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
                                        ui.add_sized(vec2(widths.0, btn_h), again.wrap())
                                    })
                                    .inner
                                } else {
                                    ui.add_space(SPACE_XS);
                                    let again = again.min_size(vec2(120.0, btn_h));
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
        });
        if let Some(a) = action {
            self.run_action(a, ctx);
        }
    }

    /// Lay out each screen but the current one once, invisible and inert, so
    /// the first visit to it costs no more than the tenth (cold caches made a
    /// first click up to 18 ms).
    pub(crate) fn warm_other_screens(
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

    pub(crate) fn draw_review_screen(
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
        self.draw_listen_panel(ui, ctx, tokens, compact);
    }

    pub(crate) fn draw_export_screen(&mut self, ui: &mut egui::Ui, tokens: &Tokens, compact: bool) {
        self.draw_missing_sub(ui, tokens);
        let busy = self.review.is_solving();
        self.export.set_subwoofer(self.has_subwoofer());
        self.export
            .draw(ui, tokens, self.review.solved(), busy, compact);
    }

    /// Draws the banner; returns which action button was pressed.
    pub(crate) fn draw_error_banner(
        &self,
        ui: &mut egui::Ui,
        tokens: &Tokens,
        msg: &str,
    ) -> (bool, bool) {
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
}

/// The Measure bar's primary wording on a window too narrow for the whole words:
/// "Measure left speaker up close" -> "Left speaker up close".
pub(crate) fn short_primary(label: &str) -> String {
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
pub(crate) fn shared_button_widths(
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

pub(crate) fn stop_sound_size(ui: &egui::Ui, narrow: bool) -> Vec2 {
    let text = if narrow {
        "Stop (Esc)"
    } else {
        "Stop sound (Esc)"
    };
    let font = egui::FontId::new(
        TextStyle::Button.resolve(ui.style()).size,
        egui::FontFamily::Name("semibold".into()),
    );
    let text_w = ui
        .painter()
        .layout_no_wrap(text.to_string(), font, Color32::WHITE)
        .size()
        .x;
    let min_w: f32 = if narrow { 84.0 } else { 140.0 };
    let h = 38.0_f32.max(ui.text_style_height(&TextStyle::Button) + 14.0);
    vec2(min_w.max(text_w + 46.0), h)
}

pub(crate) fn card_frame(tokens: &Tokens, pad: i8) -> Frame {
    Frame::new()
        .fill(tokens.surface_card)
        .stroke(Stroke::new(1.0, tokens.border))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin::same(pad))
}
