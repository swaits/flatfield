//! The Home page.

use crate::theme::{
    CARD_GUTTER, CARD_PADDING, PRIMARY_BTN_HEIGHT, PRIMARY_BTN_MIN_WIDTH, RADIUS_CARD, SPACE_SM,
    SPACE_XS, Tokens, heading_style,
};
use egui::{Align, CornerRadius, Layout, RichText, TextStyle, vec2};
use flatfield_session::work_dir_for;
use std::path::PathBuf;

use crate::views::chrome::*;

impl FlatfieldApp {
    /// Home: start a new measurement, or open a saved one (SPEC §4).
    pub(crate) fn draw_home_screen(&mut self, ui: &mut egui::Ui, tokens: &Tokens, compact: bool) {
        let pad = if compact { 12 } else { CARD_PADDING as i8 };
        let mut start_new = false;
        let mut open: Option<PathBuf> = None;
        let mut remove: Option<PathBuf> = None;
        let mut undo = false;
        let mut save_support = false;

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
                         correction for them. A measurement takes about 12 minutes.",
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
            ui.horizontal(|ui| {
                if ui.add_enabled(free, btn).clicked() {
                    start_new = true;
                }
            });
        });

        ui.add_space(if compact { 8.0 } else { CARD_GUTTER });
        ui.label(
            RichText::new("Recent measurements")
                .text_style(heading_style())
                .color(tokens.text),
        );
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Recordings stay on this computer. Nothing ever leaves this computer.",
                )
                .text_style(TextStyle::Small)
                .color(tokens.text_muted),
            )
            .wrap(),
        );
        if let Some(removed) = &self.removed_undo {
            let line = if removed.inside_sessions_dir {
                format!("Removed {}. Kept for 30 days.", removed.entry.title)
            } else {
                "Taken off this list. The file stays where it is.".to_string()
            };
            ui.add_space(SPACE_XS);
            ui.horizontal_wrapped(|ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(line)
                            .text_style(TextStyle::Small)
                            .color(tokens.text_muted),
                    )
                    .wrap(),
                );
                if ui.button("Undo").clicked() {
                    undo = true;
                }
            });
        }
        if let Some(note) = &self.removed_notice {
            ui.add_space(SPACE_XS);
            ui.add(
                egui::Label::new(
                    RichText::new(note)
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                )
                .wrap(),
            );
        }
        ui.add_space(SPACE_SM);
        let visible: Vec<_> = self
            .recent_list
            .iter()
            .filter(|e| e.spots_measured > 0)
            .cloned()
            .collect();
        if visible.is_empty() {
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
        let scale = (ui.text_style_height(&TextStyle::Button) / 16.0).max(1.0);
        for entry in visible {
            let unfinished = work_dir_for(&entry.path).is_dir();
            card_frame(tokens, pad).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let narrow = ui.available_width() < 420.0 * scale.min(1.3);
                let opening = self.opening.as_ref().map(|o| &o.path);
                let this_one = opening == Some(&entry.path);
                let label = if this_one { "Opening…" } else { "Open" };
                let btn_h = PRIMARY_BTN_HEIGHT.max(ui.text_style_height(&TextStyle::Button) + 12.0);
                let open_min_w = (96.0 * scale).min(ui.available_width());
                let rem_min_w = (84.0 * scale).min(ui.available_width());
                let free = !self.is_measuring() && opening.is_none();
                let mut spots = if entry.spots_measured == 1 {
                    "1 spot measured".to_string()
                } else {
                    format!("{} spots measured", entry.spots_measured)
                };
                if let Some(e) = entry.error_db {
                    spots.push_str(&format!(" · {e:.1} dB from your target on average"));
                }
                let subtitle = format!(
                    "{} · {} · {}",
                    recent_date(&entry.last_opened_at),
                    entry.scenario.title(),
                    spots
                );
                let draw_info = |ui: &mut egui::Ui| {
                    ui.add(egui::Label::new(RichText::new(&entry.title).color(tokens.text)).wrap());
                    ui.add(
                        egui::Label::new(
                            RichText::new(&subtitle)
                                .text_style(TextStyle::Small)
                                .color(tokens.text_muted),
                        )
                        .wrap(),
                    );
                    if unfinished {
                        ui.add(
                            egui::Label::new(
                                RichText::new("Unfinished — open to keep going")
                                    .text_style(TextStyle::Small)
                                    .color(tokens.warn),
                            )
                            .wrap(),
                        );
                    }
                };
                if narrow {
                    draw_info(ui);
                    ui.add_space(SPACE_XS);
                    ui.horizontal_wrapped(|ui| {
                        let btn = egui::Button::new(label).min_size(vec2(open_min_w, btn_h));
                        if ui.add_enabled(free, btn).clicked() {
                            open = Some(entry.path.clone());
                        }
                        let rbtn = egui::Button::new("Remove").min_size(vec2(rem_min_w, btn_h));
                        if ui.add_enabled(free, rbtn).clicked() {
                            remove = Some(entry.path.clone());
                        }
                        if this_one {
                            ui.add(egui::Spinner::new().color(tokens.accent_text));
                        }
                    });
                } else {
                    let btn_w = open_min_w + rem_min_w + SPACE_SM + 24.0;
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.set_max_width((ui.available_width() - btn_w - SPACE_SM).max(80.0));
                            draw_info(ui);
                        });
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let btn = egui::Button::new(label).min_size(vec2(open_min_w, btn_h));
                            if ui.add_enabled(free, btn).clicked() {
                                open = Some(entry.path.clone());
                            }
                            let rbtn = egui::Button::new("Remove").min_size(vec2(rem_min_w, btn_h));
                            if ui.add_enabled(free, rbtn).clicked() {
                                remove = Some(entry.path.clone());
                            }
                            if this_one {
                                ui.add(egui::Spinner::new().color(tokens.accent_text));
                            }
                        });
                    });
                }
            });
            ui.add_space(SPACE_SM);
        }

        ui.add_space(SPACE_SM);
        ui.horizontal_wrapped(|ui| {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Flatfield {}", env!("CARGO_PKG_VERSION")))
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                )
                .wrap(),
            );
            if ui.button("Save support file").clicked() {
                save_support = true;
            }
        });

        // Like the rail and bottom bar: discard this pass so the new screen
        // (or the error banner) shows in this same frame, not the next one.
        if save_support {
            self.begin_save_support_file(ui.ctx());
        }
        if start_new {
            self.start_new_measurement();
            ui.ctx().request_discard("home action");
        }
        if let Some(path) = open {
            self.begin_open_session(path);
            ui.ctx().request_discard("home action");
        }
        if let Some(path) = remove {
            self.remove_recent(&path);
            ui.ctx().request_discard("home action");
        }
        if undo {
            self.undo_remove_recent();
            ui.ctx().request_discard("home action");
        }
    }
}
