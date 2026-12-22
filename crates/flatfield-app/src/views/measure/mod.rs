//! The Level and Measure pages, the words on them, and the spot diagram.

use crate::icons::paint_warn_glyph;
use crate::measure_loop::{LoopView, Work};
use crate::review::SolvedReview;
use crate::sub::{self};
use crate::theme::{CARD_GUTTER, CARD_PADDING, SPACE_MD, SPACE_SM, SPACE_XS, Tokens};
use egui::{Align, Layout, Rect, RichText, Sense, TextStyle, Vec2, vec2};
use flatfield_session::ScenarioKind;

use crate::app::steps::*;
use crate::app::*;
use crate::session_io::*;
use crate::views::chrome::*;
use crate::views::measure::run::*;

pub mod guide;
pub mod level;
pub mod measure_loop;
pub mod run;
pub mod spot_diagram;

impl FlatfieldApp {
    /// Where the Measure screen's charts were drawn last frame (tests).
    #[must_use]
    pub fn measure_charts_rect(&self) -> Option<Rect> {
        self.charts_rect
    }

    /// What the page under the header covered last frame, margins included: wider
    /// than the window when something on it does not fit (tests).
    #[must_use]
    pub fn page_content_rect(&self) -> Option<Rect> {
        self.page_rect
    }

    /// The loop view of spot `i`, if it was measured in this run of the app.
    #[must_use]
    pub fn loop_view_of(&self, i: usize) -> Option<LoopView> {
        self.loop_views.get(i)?.lock().ok().map(|v| v.clone())
    }

    /// "Spot 2 of 3": the same words in the rail and on the Measure screen.
    #[must_use]
    pub fn spot_wording(&self) -> String {
        format!("Spot {} of {}", self.current_spot + 1, self.spots.len())
    }

    pub(crate) fn draw_measure_screen(
        &mut self,
        ui: &mut egui::Ui,
        tokens: &Tokens,
        compact: bool,
    ) {
        let window = ui.ctx().input(|i| i.viewport_rect().size());
        // Short windows (720 p) tighten the cards so the charts keep their room.
        let short = window.y < 900.0;
        let pad = if compact || short {
            12
        } else {
            CARD_PADDING as i8
        };
        let gutter = if compact || short { 8.0 } else { CARD_GUTTER };
        let cur = self.current_spot;
        let mut go: Option<usize> = None;
        let mut asked: Option<SubClick> = None;

        if let Some(notice) = &self.recovery_notice {
            ui.add(egui::Label::new(RichText::new(notice).color(tokens.text)).wrap());
            ui.add_space(SPACE_SM);
        }

        // Where the mic goes: the picture beside the words, or above them when narrow
        // (so the charts below keep room on a phone-width window).
        let narrow = window.x < 700.0;
        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let width = if narrow {
                130.0
            } else if window.y < 900.0 {
                170.0
            } else {
                240.0
            };
            if narrow {
                ui.vertical_centered(|ui| {
                    if let Some(i) = self.draw_spot_diagram(ui, tokens, width) {
                        go = Some(i);
                    }
                });
                ui.add_space(SPACE_XS);
                asked = self.spot_card_words(ui, tokens, cur);
            } else {
                ui.horizontal(|ui| {
                    if let Some(i) = self.draw_spot_diagram(ui, tokens, width) {
                        go = Some(i);
                    }
                    ui.add_space(SPACE_MD);
                    asked = ui
                        .vertical(|ui| self.spot_card_words(ui, tokens, cur))
                        .inner;
                });
            }
        });
        if let Some(i) = go {
            self.go_spot(i);
        }
        match asked {
            Some(SubClick::Answer(yes)) => {
                self.set_sub_answer(yes);
                ui.ctx().request_discard("subwoofer answered");
            }
            Some(SubClick::Remeasure(i)) => {
                let ctx = ui.ctx().clone();
                self.run_action(Action::RemeasureSpot(i), &ctx);
            }
            None => {}
        }
        ui.add_space(gutter);

        // Live status: the real work, the progress, one note. Each has its own slot
        // whose height depends on the width alone, so nothing below moves.
        let view = self
            .loop_views
            .get(cur)
            .and_then(|v| v.lock().ok().map(|g| g.clone()))
            .unwrap_or_default();
        let measuring = self.is_measuring();
        let status = self.spot_status.as_ref();
        // The note wraps (never cut short) in a fixed number of lines: more when narrow.
        let note_lines: usize = if narrow { 3 } else { 2 };
        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = if narrow { SPACE_XS } else { 6.0 };
            let small_h = ui.text_style_height(&TextStyle::Small);
            let w = ui.available_width();
            let (frac, progress_text, peak) =
                crate::measure_loop::sweep_progress_row(status, measuring);
            let lines = vec![crate::measure_loop::now_line(&view, status, measuring)];
            // The mic meter sits at the right of the headline; on a narrow window it
            // moves beside the progress bar, so the words get the whole width.
            let lead = 18.0 + SPACE_SM;
            let meter_w = if narrow { 140.0 } else { 170.0 };
            let words_w = w - lead - if narrow { 0.0 } else { meter_w + SPACE_SM };
            let rows = crate::measure_loop::status_rows(
                ui,
                &TextStyle::Body,
                crate::measure_loop::LONGEST_HEADLINE,
                words_w,
            );
            let body_h = ui.text_style_height(&TextStyle::Body);
            let (head, _) =
                ui.allocate_exact_size(vec2(w, (rows as f32 * body_h).max(20.0)), Sense::hover());
            let busy = measuring && !matches!(view.work, Work::Idle);
            if busy {
                let spin = Rect::from_min_size(head.min + vec2(0.0, 3.0), Vec2::splat(14.0));
                ui.new_child(egui::UiBuilder::new().max_rect(spin))
                    .add(egui::Spinner::new().size(14.0).color(tokens.accent));
            }
            crate::measure_loop::status_text(
                ui,
                Rect::from_min_size(head.min + vec2(lead, 0.0), vec2(words_w, head.height())),
                &lines,
                &TextStyle::Body,
                tokens.text,
                rows,
            );
            if !narrow {
                let at = Rect::from_min_size(
                    egui::pos2(head.right() - meter_w, head.center().y - 10.0),
                    vec2(meter_w, 20.0),
                );
                crate::measure_loop::mic_meter(
                    &mut ui.new_child(egui::UiBuilder::new().max_rect(at)),
                    tokens,
                    peak,
                    meter_w,
                );
            }
            // Sweep progress: a thin bar.
            let bar_h = if narrow { 20.0 } else { 8.0 };
            let (row, _) = ui.allocate_exact_size(vec2(w, bar_h), Sense::hover());
            let bar_w = if narrow { w - meter_w - SPACE_SM } else { w };
            let bar = Rect::from_center_size(
                egui::pos2(row.left() + bar_w / 2.0, row.center().y),
                vec2(bar_w, 6.0),
            );
            ui.new_child(egui::UiBuilder::new().max_rect(bar)).add(
                egui::ProgressBar::new(frac as f32)
                    .desired_width(bar_w)
                    .desired_height(6.0)
                    .fill(tokens.accent),
            );
            if narrow {
                let at = Rect::from_min_size(
                    egui::pos2(row.right() - meter_w, row.top()),
                    vec2(meter_w, 20.0),
                );
                crate::measure_loop::mic_meter(
                    &mut ui.new_child(egui::UiBuilder::new().max_rect(at)),
                    tokens,
                    peak,
                    meter_w,
                );
            }
            // How far the sweep is and how long is left, then how close the spot is.
            let rows = crate::measure_loop::status_rows(
                ui,
                &TextStyle::Small,
                crate::measure_loop::LONGEST_PROGRESS,
                w,
            );
            let (slot, _) = ui.allocate_exact_size(vec2(w, rows as f32 * small_h), Sense::hover());
            crate::measure_loop::status_text(
                ui,
                slot,
                &crate::measure_loop::progress_wordings(&view, &progress_text),
                &TextStyle::Small,
                tokens.text_muted,
                rows,
            );
            let louder = self
                .spot_run
                .as_ref()
                .is_some_and(|r| r.louder.lock().is_ok_and(|l| l.is_some()));
            let note = if louder {
                LOUDER_NOTE.to_string()
            } else {
                view.notes.last().cloned().unwrap_or_default()
            };
            let w = ui.available_width();
            let mut job = egui::text::LayoutJob::simple(
                note.clone(),
                TextStyle::Small.resolve(ui.style()),
                tokens.text_muted,
                w,
            );
            job.wrap.max_rows = note_lines;
            let galley = ui.painter().layout_job(job);
            let (rect, note_resp) =
                ui.allocate_exact_size(vec2(w, note_lines as f32 * small_h), Sense::hover());
            ui.painter().galley(rect.min, galley, tokens.text_muted);
            note_resp
                .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, note.clone()));
            if view.notes.len() > 1 {
                note_resp.on_hover_text(view.notes.join("\n"));
            }
        });
        ui.add_space(gutter);

        // Review's own card per speaker, from the solve Review shows; while this spot
        // measures, the loop's live solve (until it has one, Review's). Stacked full
        // width in Review's frame (the page scrolls), so both screens look the same.
        let labels = self.spot_labels();
        let solve = self.measure_chart_solve(&view);
        let card_pad = if compact { 12 } else { CARD_PADDING as i8 };
        self.charts_rect = Some(crate::chart::speaker_cards(
            ui, tokens, solve, &labels, card_pad, gutter,
        ));
    }

    /// The solve Measure + tune's charts show: the loop's live one while a spot
    /// measures (or Review's until it has one); otherwise Review's own, except while
    /// Review is still solving the spot just measured, when the loop's last solve of
    /// those same spots stands in.
    pub(crate) fn measure_chart_solve<'a>(
        &'a self,
        view: &'a LoopView,
    ) -> Option<&'a SolvedReview> {
        let live = view.solve.as_deref();
        let review = self.review.solved();
        if self.is_measuring() || self.review.is_solving() || review.is_none() {
            live.or(review)
        } else {
            review
        }
    }

    /// The speaker whose close-mic bass step the card and drawing show, if any.
    ///
    /// They tell the owner where to hold the mic, so they never send it to a speaker
    /// while a spot is being recorded, nor while "Try again" would record a spot (owner
    /// 2026-12-07: a spot re-run under this card was recorded at the left speaker and
    /// replaced the spot's takes).
    pub(crate) fn close_mic_label(&self) -> Option<String> {
        match &self.spot_run {
            Some(run) => run.close.clone(),
            None if self.error_message.is_some() && self.retry == Some(Retry::Measure) => None,
            None => self.close_mic_next(),
        }
    }

    /// The spot card's words: which spot, how to hold the mic, what happens, and
    /// with a subwoofer the reminder or what the check found.
    pub(crate) fn spot_card_words(
        &self,
        ui: &mut egui::Ui,
        tokens: &Tokens,
        cur: usize,
    ) -> Option<SubClick> {
        let narrow = ui.ctx().input(|i| i.viewport_rect().width()) < 700.0;
        let close = self.close_mic_label();
        let context = match &close {
            Some(label) => format!("Bass up close · {} speaker", speaker_word(label)),
            None => format!("{} · {}", self.spot_wording(), self.spot_place(cur)),
        };
        ui.label(
            RichText::new(context)
                .text_style(TextStyle::Small)
                .color(tokens.text_muted),
        );
        guide::draw_guide(
            ui,
            tokens,
            &self.measure_guide(self.compact_close_action(ui)),
            guide::LONGEST_MEASURE,
        );
        // How to hold the mic: help, never a second instruction.
        let how = match (&close, self.kind) {
            (Some(_), _) => {
                "Point it at the grille, a finger's width away. If the speaker is underneath, \
                 hold it at the front edge on that side. The room hides this laptop's bass at \
                 your ears."
            }
            (None, ScenarioKind::Laptop) => {
                "Mic at ear height, pointing at the middle between the two speakers. A mic \
                 stand or a stack of books keeps it still."
            }
            (None, _) => {
                "Mic at ear height, pointing between the speakers. A mic stand or a stack of \
                 books keeps it still."
            }
        };
        ui.add(
            egui::Label::new(
                RichText::new(how)
                    .text_style(TextStyle::Small)
                    .color(tokens.text_muted),
            )
            .wrap(),
        );
        if close.is_some() {
            return None;
        }
        let sub = self.has_subwoofer() || self.needs_sub_answer();
        let done = if narrow {
            "You, from above. Tap a dot to switch."
        } else {
            "The picture is you seen from above. Click a dot to pick another spot."
        };
        let small = |ui: &mut egui::Ui, text: &str| {
            ui.label(
                RichText::new(text)
                    .text_style(TextStyle::Small)
                    .color(tokens.text_muted),
            );
        };
        if !sub {
            small(ui, done);
            return None;
        }
        // Fixed slots, so nothing below moves as the check's finding comes and goes.
        let mut clicked = None;
        let found = self.missing_sub().filter(|_| !self.is_measuring());
        let rows = if narrow { 4 } else { 3 };
        let w = ui.available_width();
        let h = rows as f32 * ui.text_style_height(&TextStyle::Small);
        if self.needs_sub_answer() {
            ui.allocate_ui_with_layout(vec2(w, h), Layout::top_down(Align::LEFT), |ui| {
                ui.set_min_size(vec2(w, h));
                clicked = sub::question(ui, tokens, self.stored_sub_answer()).map(SubClick::Answer);
            });
        } else {
            let (slot, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
            let (text, color) = match &found {
                Some(m) => (m.words(), tokens.accent_text),
                None => (sub::REMINDER.to_string(), tokens.text),
            };
            // Its own id: the status card below paints a small status text too.
            ui.push_id("subwoofer-words", |ui| {
                crate::measure_loop::status_text(ui, slot, &[text], &TextStyle::Small, color, rows);
            });
        }
        ui.allocate_ui_with_layout(vec2(w, 28.0), Layout::left_to_right(Align::Center), |ui| {
            ui.set_min_size(vec2(w, 28.0));
            match &found {
                Some(m) => {
                    let label = format!("Measure spot {} again", m.spot() + 1);
                    let ready = !self.is_playing()
                        && self.connected.ready_to_measure().is_ok()
                        && self.stereo_output_problem().is_none();
                    if ui.add_enabled(ready, egui::Button::new(label)).clicked() {
                        clicked = Some(SubClick::Remeasure(m.spot()));
                    }
                }
                None if self.needs_sub_answer() => small(ui, "Answer this, then measure."),
                None => small(ui, done),
            }
        });
        clicked
    }

    /// What the subwoofer check found, above Review and Export, with the way back to
    /// that spot. It never blocks going on.
    pub(crate) fn draw_missing_sub(&mut self, ui: &mut egui::Ui, tokens: &Tokens) {
        let Some(found) = self.missing_sub() else {
            return;
        };
        let mut go = false;
        card_frame(tokens, 12).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                paint_warn_glyph(ui, 16.0, tokens.warn);
                ui.add(egui::Label::new(RichText::new(found.words()).color(tokens.text)).wrap());
            });
            go = ui
                .button(format!("Go to spot {}", found.spot() + 1))
                .clicked();
        });
        ui.add_space(SPACE_SM);
        if go {
            let ctx = ui.ctx().clone();
            self.run_action(Action::ShowSpot(found.spot()), &ctx);
        }
    }

    /// The top-down drawing; returns a clicked spot.
    pub(crate) fn draw_spot_diagram(
        &self,
        ui: &mut egui::Ui,
        tokens: &Tokens,
        width: f32,
    ) -> Option<usize> {
        // The close-mic bass step: the laptop, the mic at the speaker being measured.
        if let Some(label) = self.close_mic_label() {
            let left = speaker_word(&label).eq_ignore_ascii_case("left");
            spot_diagram::draw_close_mic(ui, tokens, width, left);
            return None;
        }
        let done: Vec<bool> = self.spots.iter().map(Option::is_some).collect();
        if self.kind == ScenarioKind::Stereo {
            return spot_diagram::stereo(
                ui,
                tokens,
                width,
                self.seats,
                &spot_diagram::Marks {
                    current: self.current_spot,
                    done: &done,
                    clickable: !self.is_measuring(),
                },
            );
        }
        let n = self.spots.len().min(self.spot_table.len());
        spot_diagram::draw(
            ui,
            tokens,
            width,
            &self.spot_table[..n],
            &spot_diagram::Marks {
                current: self.current_spot,
                done: &done,
                clickable: !self.is_measuring(),
            },
        )
    }
}

/// Size of the header's "Stop sound" button.
/// A click on the subwoofer part of the spot card.
pub(crate) enum SubClick {
    Answer(bool),
    Remeasure(usize),
}
