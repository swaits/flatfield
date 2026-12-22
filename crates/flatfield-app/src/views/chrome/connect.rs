//! The Connect page: which speakers and microphone.

use crate::icons::paint_status_dot;
use crate::theme::{
    CARD_GUTTER, CARD_PADDING, MIN_HIT_TARGET, SPACE_SM, SPACE_XS, Tokens, heading_style,
};
use egui::{ComboBox, RichText, TextStyle, vec2};
use flatfield_audio::DeviceInfo;
use flatfield_cal::StoredCal;

use crate::views::chrome::*;

impl FlatfieldApp {
    pub(crate) fn draw_connect_screen(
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
            ui.add(
                egui::Label::new(
                    RichText::new("Speakers and microphone")
                        .text_style(heading_style())
                        .color(tokens.text),
                )
                .wrap(),
            );
            ui.add_space(if compact { 4.0 } else { SPACE_SM });

            let avail = ui.available_width();
            let stacked = avail < 440.0;
            let combo_w = if stacked {
                avail
            } else {
                ((avail - SPACE_SM) * 0.5).clamp(160.0, 360.0)
            };
            let draw_output = |ui: &mut egui::Ui, app: &mut Self, output_changed: &mut bool| {
                ui.vertical(|ui| {
                    ui.set_max_width(combo_w);
                    let out_lbl = ui
                        .horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("Speakers")
                                    .text_style(TextStyle::Small)
                                    .color(tokens.text_muted),
                            )
                        })
                        .inner;
                    let out_label = app.connected.output_name().map_or_else(
                        || {
                            if outputs.is_empty() {
                                "No speakers found".to_string()
                            } else {
                                "Pick speakers…".to_string()
                            }
                        },
                        |n| app.label_of(n, false),
                    );
                    let resp = ComboBox::from_id_salt("output_device_combo")
                        .width(combo_w)
                        .truncate()
                        .selected_text(out_label.clone())
                        .show_ui(ui, |ui| {
                            for dev in &outputs {
                                let selected =
                                    app.connected.output_name() == Some(dev.name.as_str());
                                if ui
                                    .selectable_label(selected, dev.plain_name(false))
                                    .on_hover_text(format!("Details: {}", dev.name))
                                    .clicked()
                                {
                                    *output_changed = app.connected.select_output(dev);
                                }
                            }
                        })
                        .response
                        .labelled_by(out_lbl.id);
                    if app.connected.output_name().is_some() {
                        resp.on_hover_text(out_label);
                    }
                });
            };
            let draw_input = |ui: &mut egui::Ui, app: &mut Self, input_changed: &mut bool| {
                ui.vertical(|ui| {
                    ui.set_max_width(combo_w);
                    let in_lbl = ui
                        .horizontal_wrapped(|ui| {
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
                        })
                        .inner;
                    let in_label = app.connected.input_name().map_or_else(
                        || {
                            if inputs.is_empty() {
                                "No microphone found".to_string()
                            } else {
                                "Pick a microphone…".to_string()
                            }
                        },
                        |n| app.label_of(n, true),
                    );
                    let resp = ComboBox::from_id_salt("input_device_combo")
                        .width(combo_w)
                        .truncate()
                        .selected_text(in_label.clone())
                        .show_ui(ui, |ui| {
                            for dev in &inputs {
                                let selected =
                                    app.connected.input_name() == Some(dev.name.as_str());
                                if ui
                                    .selectable_label(selected, dev.plain_name(true))
                                    .on_hover_text(format!("Details: {}", dev.name))
                                    .clicked()
                                {
                                    *input_changed = app.connected.select_input(dev);
                                }
                            }
                        })
                        .response
                        .labelled_by(in_lbl.id);
                    if app.connected.input_name().is_some() {
                        resp.on_hover_text(in_label);
                    }
                });
            };
            if stacked {
                draw_output(ui, self, &mut output_changed);
                ui.add_space(SPACE_SM);
                draw_input(ui, self, &mut input_changed);
            } else {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = SPACE_SM;
                    draw_output(ui, self, &mut output_changed);
                    draw_input(ui, self, &mut input_changed);
                });
            }

            let hint = self.device_hint();
            if self.error_message.as_deref() != Some(&hint) {
                ui.add_space(SPACE_XS);
                ui.add(
                    egui::Label::new(
                        RichText::new(hint)
                            .text_style(TextStyle::Small)
                            .color(tokens.text_muted),
                    )
                    .wrap(),
                );
            }
            if let Some(note) = &self.effects_note {
                ui.add(
                    egui::Label::new(
                        RichText::new(note.as_str())
                            .text_style(TextStyle::Small)
                            .color(tokens.text_muted),
                    )
                    .wrap(),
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
            ui.add(
                egui::Label::new(
                    RichText::new("Mic calibration")
                        .text_style(heading_style())
                        .color(tokens.text),
                )
                .wrap(),
            );
            ui.add_space(SPACE_XS);
            let line = self.calibration_line();
            ui.horizontal_wrapped(|ui| {
                ui.set_min_height(MIN_HIT_TARGET);
                if let Some(line) = &line {
                    paint_status_dot(ui, 7.0, tokens.ok);
                    ui.add(egui::Label::new(RichText::new(line).color(tokens.text)).wrap());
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
                }
            });
            if line.is_none() {
                ui.label(
                    RichText::new("Or drop your miniDSP .txt file here")
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                );
            }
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
            ui.add(
                egui::Label::new(
                    RichText::new(detail)
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                )
                .wrap(),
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
}
