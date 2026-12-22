//! The setup page: what you're tuning, the seats, and the target curve.

use crate::sub::{self};
use crate::theme::{MIN_HIT_TARGET, RADIUS_CARD, SPACE_XS, Tokens, heading_style};
use egui::{
    Align, Color32, CornerRadius, Layout, RichText, Sense, Stroke, TextStyle, Vec2, pos2, vec2,
};
use flatfield_session::ScenarioKind;

use crate::views::chrome::*;

impl FlatfieldApp {
    pub(crate) fn draw_scenario_screen(
        &mut self,
        ui: &mut egui::Ui,
        tokens: &Tokens,
        compact: bool,
    ) {
        let locked = self.opened_from_disk || self.is_measuring() || self.measured_spots() > 0;
        let gap = if compact { 6. } else { 12. };
        let cols = Scenario::ALL.len().max(1) as f32;
        let w = (ui.available_width() - (cols - 1.) * gap) / cols;
        let stacked = w < 160.;
        let body_h = ui.text_style_height(&TextStyle::Body);
        let card = vec2(
            w.floor(),
            if stacked {
                68.0_f32.max(body_h * 2.0 + 34.0)
            } else {
                54.0_f32.max(body_h + 24.0)
            },
        );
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
        } else {
            let mut count = self.sub_count.unwrap_or_default();
            ui.add_enabled_ui(!locked, |ui| {
                crate::views::chrome::setup::equipment(ui, tokens, laptop, &mut count)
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
                    crate::views::chrome::setup::listening(ui, tokens, &mut self.seats, laptop)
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
    pub(crate) fn invalidate_setup(&mut self) {
        self.scenario_confirmed = false;
        self.connect_confirmed = false;
        self.connected.clear_level();
        self.clear_level_ui();
    }

    pub(crate) fn draw_target_curve_card(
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
                        .wrap()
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
}

/// One scenario card: line icon + title; selected = amber border and amber tint.
/// Returns true when clicked while `enabled`.
pub(crate) fn scenario_card(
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

    let body_size = TextStyle::Body.resolve(ui.style()).size;
    if stacked {
        let icon = egui::Rect::from_center_size(
            pos2(rect.center().x, rect.top() + 18.0),
            vec2(24.0, 22.0),
        );
        paint_scenario_icon(&p, icon, sc, icon_color);
        let galley = p.layout(
            sc.title().to_string(),
            egui::FontId::new(
                (body_size * 0.9).max(12.0),
                egui::FontFamily::Name("semibold".into()),
            ),
            title_color,
            rect.width() - 8.0,
        );
        let top = icon.bottom() + 4.0;
        let gx = rect.center().x - galley.size().x * 0.5;
        let gy = top + ((rect.bottom() - 4.0 - top) - galley.size().y).max(0.0) * 0.5;
        p.galley(pos2(gx, gy), galley, title_color);
    } else {
        let icon_size = vec2(26.0, 24.0);
        let font = egui::FontId::new(body_size, egui::FontFamily::Name("semibold".into()));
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
pub(crate) fn paint_scenario_icon(p: &egui::Painter, r: egui::Rect, sc: Scenario, color: Color32) {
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
