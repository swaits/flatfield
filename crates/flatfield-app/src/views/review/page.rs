//! The Review page: its cards, charts and controls.

use super::*;

impl ReviewState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            decisions: Decisions::default(),
            advanced_open: false,
            solved: None,
            pending: None,
            failed: false,
            generation: 0,
            solves_started: 0,
            last_key: None,
            measurements_dirty: false,
            debounce_until: None,
            solve_delay_ms: 0,
            debounce_ms: DEBOUNCE_MS,
        }
    }

    #[must_use]
    pub fn decisions(&self) -> &Decisions {
        &self.decisions
    }

    pub fn set_decisions(&mut self, mut decisions: Decisions) {
        decisions.scenario = self.decisions.scenario;
        self.decisions = decisions;
        self.debounce_until = None;
    }

    #[must_use]
    /// The curve shown is still being worked out (or a dragged knob has not settled).
    pub fn is_solving(&self) -> bool {
        self.debounce_until.is_some() || self.pending.is_some()
    }

    /// How many background solves have started.
    #[must_use]
    pub fn solves_started(&self) -> usize {
        self.solves_started
    }

    /// The scenario whose curves Review offers.
    #[must_use]
    pub fn scenario(&self) -> ScenarioKind {
        self.decisions.scenario
    }

    /// Set the scenario: offers its curves and, when it changes, selects its default.
    pub fn set_scenario(&mut self, scenario: ScenarioKind) {
        if scenario != self.decisions.scenario {
            self.set_scenario_keep_target(scenario);
            self.decisions.target = TargetPreset::from_curve(default_curve(scenario));
        }
    }

    /// Update the scenario without altering the already-locked measured target curve.
    pub fn set_scenario_keep_target(&mut self, scenario: ScenarioKind) {
        if scenario != self.decisions.scenario {
            self.decisions.scenario = scenario;
            self.debounce_until = None;
        }
    }

    /// Select the target curve up front on What you're tuning (before measuring).
    pub fn set_target_curve(&mut self, curve: HouseCurve) {
        let preset = TargetPreset::from_curve(curve);
        if self.decisions.target != preset {
            self.decisions.target = preset;
            self.debounce_until = None;
        }
    }

    /// Keep the subwoofer setting in sync so Review's exported volume matches Export.
    pub fn set_has_subwoofer(&mut self, has_subwoofer: bool) {
        self.decisions.has_subwoofer = has_subwoofer;
    }

    #[must_use]
    pub fn solved(&self) -> Option<&SolvedReview> {
        self.solved.as_ref()
    }

    /// Set an extra worker delay in milliseconds (used by tests to verify UI responsiveness while solving).
    pub fn set_solve_delay_ms(&mut self, ms: u64) {
        self.solve_delay_ms = ms;
    }

    /// Set how long a dragged knob must rest before a solve starts (tests use a long one).
    pub fn set_debounce_ms(&mut self, ms: u64) {
        self.debounce_ms = ms;
    }

    /// Invalidate cached solve when measurements or calibration change.
    pub fn notify_measurements_changed(&mut self) {
        self.debounce_until = None;
        self.measurements_dirty = true;
    }

    /// Poll the background solve and start one when measurements, calibration, target
    /// curve, or settled knobs changed. Only the single active target curve is solved.
    pub fn poll(
        &mut self,
        ctx: &egui::Context,
        spots: &[Option<SpotMeasurement>],
        spot_weights: &[f64],
        cal: Option<&Calibration>,
    ) {
        self.decisions.swept_from_hz = swept_from_hz(spots);
        self.decisions.room_free_from_hz = room_free_from_hz(spots);
        if let Some(result) = self.pending.as_ref().and_then(|pending| pending.job.poll()) {
            self.pending = None;
            match result {
                Ok(Some(mut solved)) if solved.curve() == self.decisions.target.curve() => {
                    self.generation += 1;
                    solved.generation = self.generation;
                    self.solved = Some(solved);
                }
                Err(()) => {
                    self.solved = None;
                    self.failed = true;
                }
                Ok(_) => {}
            }
        }
        let state_changed = self.measurements_dirty
            || spots.iter().all(Option::is_none)
            || self
                .last_key
                .as_ref()
                .is_none_or(|k| k.decisions != self.decisions);
        if self.pending.is_some() && self.debounce_until.is_none() && !state_changed {
            ctx.request_repaint_after(Duration::from_millis(50));
            // The shown curve is on its way and nothing in Review's inputs changed:
            // rebuilding the inputs every frame would cost allocations for nothing;
            // the frame it lands on re-checks them.
            return;
        }
        self.measurements_dirty = false;

        let channels = build_channel_measurements(spots, spot_weights, cal);
        if channels.is_empty() {
            self.pending = None;
            self.solved = None;
            self.last_key = None;
            return;
        }
        let solver_channels = build_solver_channel_measurements(spots, spot_weights, cal);

        if let Some(until) = self.debounce_until {
            let now = Instant::now();
            if now < until {
                ctx.request_repaint_after(until.saturating_duration_since(now));
                return;
            }
            self.debounce_until = None;
        }

        let key = make_solve_key(&self.decisions, &solver_channels, cal);
        if self.last_key.as_ref() != Some(&key) {
            self.pending = None;
            self.start_solve(ctx, key, channels, solver_channels);
        }
    }

    fn start_solve(
        &mut self,
        ctx: &egui::Context,
        key: SolveKey,
        channels: Vec<ChannelMeasurements>,
        solver_channels: Vec<ChannelMeasurements>,
    ) {
        self.solves_started += 1;
        self.failed = false;
        self.last_key = Some(key);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::clone(&cancel);
        let decisions = self.decisions.clone();
        let delay_ms = self.solve_delay_ms;
        let ctx_clone = ctx.clone();
        let job = Worker::start(ctx, move || {
            lower_thread_priority();
            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            let stop = || cancelled.load(Ordering::Relaxed);
            if stop() {
                return None;
            }
            let solved = compute_solve_with_solver_until(
                &decisions,
                &channels,
                &solver_channels,
                None,
                REPEAT_FLOOR_DB,
                &stop,
            )?;
            // The new numbers' glyphs are drawn here, off the UI thread, so the
            // frame the solve lands on only lays them out.
            for sp in &solved.speaker_plots {
                if let Some(h) = speaker_chart(sp, solved.curve().name()).header {
                    h.prewarm(&ctx_clone);
                }
            }
            Some(solved)
        });
        self.pending = Some(PendingSolve { job, cancel });
    }

    /// Draw the Review screen content (`notes` = `(close_mic_note, mic_note)`).
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        tokens: &Tokens,
        spots: &[Option<SpotMeasurement>],
        compact: bool,
        notes: (Option<&str>, Option<&str>),
    ) -> bool {
        let pad = if compact { 12 } else { CARD_PADDING as i8 };
        if spots.iter().flatten().count() == 0 {
            card_frame(tokens, pad).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_min_height(160.0);
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("Nothing measured yet. Measure a spot first.")
                            .color(tokens.text_muted),
                    );
                });
            });
            return false;
        }
        let solving = self.is_solving();
        let gutter = if compact { 12.0 } else { CARD_GUTTER };

        // Verdict first, large, before the graphs.
        self.draw_verdict_card(ui, tokens, pad, compact, solving, notes);
        ui.add_space(SPACE_SM);

        // Locked target curve banner with a button to change target & re-measure.
        let change_target = self.draw_locked_target_row(ui, tokens, pad, compact);

        // The before/after graphs, one card per speaker, full width.
        if let Some(solved) = &self.solved {
            let curve = solved.curve().name();
            for (idx, sp) in solved.speaker_plots.iter().enumerate() {
                if idx > 0 {
                    ui.add_space(gutter);
                }
                draw_speaker_graph_card(ui, tokens, sp, pad, curve);
            }
        } else {
            card_frame(tokens, pad).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.set_min_height(260.0);
                ui.centered_and_justified(|ui| {
                    ui.label(
                        RichText::new("The graphs appear here when it's ready.")
                            .color(tokens.text_muted),
                    );
                });
            });
        }

        // One text-style disclosure button: everything else lives behind it.
        ui.add_space(SPACE_SM);
        let adv_text = if self.advanced_open {
            "Advanced settings ▼"
        } else {
            "Advanced settings ▶"
        };
        let adv_btn = egui::Button::new(RichText::new(adv_text).color(tokens.accent_text))
            .fill(Color32::TRANSPARENT)
            .stroke(Stroke::NONE)
            .min_size(vec2(0.0, MIN_HIT_TARGET));
        if ui.add(adv_btn).clicked() {
            self.advanced_open = !self.advanced_open;
            ctx.request_repaint();
        }

        // The Advanced section: the controls unchanged, then the channel mode
        // and filter list, then one way back to the starting point.
        if self.advanced_open {
            ui.add_space(SPACE_XS);
            self.draw_controls_card(ui, ctx, tokens, pad);
            ui.add_space(gutter);
            self.draw_advanced_card(ui, ctx, tokens, pad);
            ui.add_space(SPACE_SM);
            let mut defaults = Decisions::for_scenario(self.decisions.scenario);
            // The measured target curve and where the sweep started belong to the
            // measurement, not to Review's Advanced knob overrides.
            defaults.target = self.decisions.target;
            defaults.swept_from_hz = self.decisions.swept_from_hz;
            defaults.room_free_from_hz = self.decisions.room_free_from_hz;
            defaults.has_subwoofer = self.decisions.has_subwoofer;
            let at_defaults = self.decisions == defaults;
            let reset_btn =
                egui::Button::new("Reset to defaults").min_size(vec2(140.0, MIN_HIT_TARGET));
            ui.horizontal(|ui| {
                if ui.add_enabled(!at_defaults, reset_btn).clicked() {
                    self.set_decisions(defaults);
                    ctx.request_repaint();
                }
            });
        }
        change_target
    }

    fn draw_verdict_card(
        &mut self,
        ui: &mut egui::Ui,
        tokens: &Tokens,
        pad: i8,
        compact: bool,
        solving: bool,
        notes: (Option<&str>, Option<&str>),
    ) {
        let wrap = |ui: &mut egui::Ui, s: &str, style: TextStyle, c: Color32| {
            ui.add(egui::Label::new(RichText::new(s).text_style(style).color(c)).wrap());
        };
        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if solving || self.failed {
                let row = vec2(ui.available_width(), WORK_ROW_H);
                ui.allocate_ui_with_layout(row, Layout::left_to_right(Align::Center), |ui| {
                    if solving {
                        let d = if self.solved.is_some() {
                            "The graphs show the last result until it's ready."
                        } else {
                            "This can take a few seconds."
                        };
                        working_label(ui, tokens, WORKING_TITLE, d);
                    } else if crate::worker::retry(ui, "Couldn't work out your correction.") {
                        self.last_key = None;
                    }
                });
            } else if let Some(s) = &self.solved {
                wrap(ui, &s.summary_sentence, heading_style(), tokens.text);
                let (before, after) = s.session_miss();
                let sub = (before.is_finite() && after.is_finite()).then(|| {
                    let v = gain_change_words(s.exported_gain_db, s.exported_gain_restored_db);
                    format!("Was {before:.1} dB before correction · Volume: {v}")
                });
                let st = if compact {
                    TextStyle::Small
                } else {
                    TextStyle::Body
                };
                for (t, style) in [(sub.as_deref(), st), (notes.0, TextStyle::Small)] {
                    if let Some(t) = t {
                        ui.add_space(4.0);
                        wrap(ui, t, style, tokens.text_muted);
                    }
                }
            } else {
                wrap(ui, WORKING_TITLE, heading_style(), tokens.text_muted);
            }
            if let Some(t) = notes.1 {
                ui.add_space(4.0);
                wrap(ui, t, TextStyle::Small, tokens.warn);
            }
        });
    }

    /// Shows the locked, empirically measured target curve and a button to return to
    /// "What you're tuning" to pick a different target curve and re-measure.
    fn draw_locked_target_row(
        &self,
        ui: &mut egui::Ui,
        tokens: &Tokens,
        pad: i8,
        compact: bool,
    ) -> bool {
        let active = self
            .solved
            .as_ref()
            .map(SolvedReview::curve)
            .unwrap_or_else(|| self.decisions.target.curve());
        let title = format!("Target: {} — measured & verified", active.name());
        let desc = format!("{}: {}.", active.name(), active.sounds_like());
        let mut change_clicked = false;
        let narrow = compact || ui.available_width() < 640.0;

        card_frame(tokens, pad.min(14)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let btn = || {
                egui::Button::new("Change target & re-measure").min_size(vec2(0.0, MIN_HIT_TARGET))
            };
            if narrow {
                ui.horizontal_wrapped(|ui| {
                    paint_status_dot(ui, 7.0, tokens.ok);
                    ui.add(
                        egui::Label::new(
                            RichText::new(&title)
                                .text_style(heading_style())
                                .color(tokens.text),
                        )
                        .wrap(),
                    );
                });
                ui.add_space(2.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(&desc)
                            .text_style(TextStyle::Small)
                            .color(tokens.text_muted),
                    )
                    .wrap(),
                );
                ui.add_space(SPACE_XS);
                if ui.add(btn()).clicked() {
                    change_clicked = true;
                }
            } else {
                ui.horizontal(|ui| {
                    paint_status_dot(ui, 7.0, tokens.ok);
                    ui.label(
                        RichText::new(&title)
                            .text_style(heading_style())
                            .color(tokens.text),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.add(btn()).clicked() {
                            change_clicked = true;
                        }
                    });
                });
                ui.add_space(2.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(&desc)
                            .text_style(TextStyle::Small)
                            .color(tokens.text_muted),
                    )
                    .wrap(),
                );
            }
        });
        ui.add_space(SPACE_SM);
        change_clicked
    }

    fn draw_controls_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        tokens: &Tokens,
        pad: i8,
    ) {
        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Sound adjustments")
                    .text_style(heading_style())
                    .color(tokens.text),
            );
            ui.add_space(SPACE_SM);

            let mut changed = false;
            let mut dragging = false;
            // Sliders fill the column (the value readout sits above, not beside them).
            ui.spacing_mut().slider_width = (ui.available_width() - 8.0).max(120.0);

            // 1. Bass (± dB)
            let bass_lbl = ui
                .horizontal(|ui| {
                    let lbl = ui.label(RichText::new("Bass").color(tokens.text));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{:+.1} dB", self.decisions.bass_db))
                                .monospace()
                                .color(tokens.text),
                        );
                    });
                    lbl
                })
                .inner;
            let bass_resp = ui
                .add(
                    Slider::new(&mut self.decisions.bass_db, -6.0..=6.0)
                        .step_by(0.5)
                        .show_value(false),
                )
                .labelled_by(bass_lbl.id);
            changed |= bass_resp.changed();
            dragging |= bass_resp.dragged();
            ui.label(
                RichText::new("Adds to or trims lows below 120 Hz, on top of the selected sound.")
                    .text_style(TextStyle::Small)
                    .color(tokens.text_muted),
            );

            ui.add_space(SPACE_SM);

            // 2. Treble tilt (dB per octave)
            let tilt_lbl = ui
                .horizontal(|ui| {
                    let lbl = ui.label(RichText::new("Treble tilt").color(tokens.text));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!(
                                "{:+.1} dB/oct",
                                self.decisions.treble_tilt_db_per_oct
                            ))
                            .monospace()
                            .color(tokens.text),
                        );
                    });
                    lbl
                })
                .inner;
            let tilt_resp = ui
                .add(
                    Slider::new(&mut self.decisions.treble_tilt_db_per_oct, -2.0..=1.0)
                        .step_by(0.1)
                        .show_value(false),
                )
                .labelled_by(tilt_lbl.id);
            changed |= tilt_resp.changed();
            dragging |= tilt_resp.dragged();
            ui.label(
                RichText::new(
                    "Gentle slope above 1 kHz, on top of the selected sound (negative is warmer).",
                )
                .text_style(TextStyle::Small)
                .color(tokens.text_muted),
            );

            ui.add_space(SPACE_SM);

            // 3. Maximum boost (dB, default 6)
            let boost_lbl = ui
                .horizontal(|ui| {
                    let lbl = ui.label(RichText::new("Maximum boost").color(tokens.text));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{:.1} dB", self.decisions.max_boost_db))
                                .monospace()
                                .color(tokens.text),
                        );
                    });
                    lbl
                })
                .inner;
            let boost_resp = ui
                .add(
                    Slider::new(&mut self.decisions.max_boost_db, 0.0..=12.0)
                        .step_by(0.5)
                        .show_value(false),
                )
                .labelled_by(boost_lbl.id);
            changed |= boost_resp.changed();
            dragging |= boost_resp.dragged();
            ui.label(
                RichText::new("Limits how hard quiet frequencies are pushed.")
                    .text_style(TextStyle::Small)
                    .color(tokens.text_muted),
            );

            ui.add_space(SPACE_SM);

            // 4. Correct up to (Hz)
            let up_lbl = ui
                .horizontal(|ui| {
                    let lbl = ui.label(RichText::new("Correct up to").color(tokens.text));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{:.0} Hz", self.decisions.correct_up_to_hz))
                                .monospace()
                                .color(tokens.text),
                        );
                    });
                    lbl
                })
                .inner;
            let up_resp = ui
                .add(
                    Slider::new(&mut self.decisions.correct_up_to_hz, 500.0..=20_000.0)
                        .logarithmic(true)
                        .step_by(100.0)
                        .show_value(false),
                )
                .labelled_by(up_lbl.id);
            changed |= up_resp.changed();
            dragging |= up_resp.dragged();
            ui.label(
                RichText::new("Nothing above this is corrected.")
                    .text_style(TextStyle::Small)
                    .color(tokens.text_muted),
            );

            ui.add_space(SPACE_MD);

            // Latency fact (fixed at "No added delay" for now, shown as a fact, not a knob).
            Frame::new()
                .fill(tokens.surface_input)
                .stroke(Stroke::new(1.0, tokens.border))
                .corner_radius(CornerRadius::same(RADIUS_CHIP))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Latency")
                                .text_style(TextStyle::Small)
                                .color(tokens.text_muted),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.label(
                                RichText::new("No added delay")
                                    .text_style(TextStyle::Small)
                                    .color(tokens.text),
                            );
                        });
                    });
                });

            if changed {
                if dragging {
                    self.debounce_until =
                        Some(Instant::now() + Duration::from_millis(self.debounce_ms));
                } else {
                    self.debounce_until = None;
                }
                ctx.request_repaint();
            } else if !dragging && self.debounce_until.is_some() {
                // Drag just released: settle immediately so tests and users don't wait extra.
                self.debounce_until = None;
                ctx.request_repaint();
            }
        });
    }

    fn draw_advanced_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        tokens: &Tokens,
        pad: i8,
    ) {
        // The landed solve is only shown as current when it matches the
        // chosen mode: right after a mode change, showing the other mode's
        // per-channel values reads as broken (owner report 2026-12-02).
        let list_current = self
            .solved
            .as_ref()
            .is_some_and(|s| s.decisions.channel_mode == self.decisions.channel_mode);

        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Correction details")
                    .text_style(heading_style())
                    .color(tokens.text),
            );
            ui.add_space(SPACE_SM);

            ui.label(
                RichText::new("How should the correction be shared between your speakers?")
                    .color(tokens.text),
            );
            ui.add_space(SPACE_SM);
            for mode in ChannelModeChoice::ALL {
                let selected = self.decisions.channel_mode == mode;
                if ui.selectable_label(selected, mode.label()).clicked()
                    && self.decisions.channel_mode != mode
                {
                    self.decisions.channel_mode = mode;
                    self.debounce_until = None;
                    ctx.request_repaint();
                }
                ui.label(
                    RichText::new(mode.explanation())
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                );
                ui.add_space(SPACE_XS);
            }

            ui.add_space(SPACE_XS);
            if !list_current {
                ui.label(
                    RichText::new("Working out the correction for this choice…")
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                );
                return;
            }
            let Some(solved) = &self.solved else {
                return;
            };
            let corr = &solved.primary.correction;
            ui.label(
                RichText::new(format!("Preamp: {:+.1} dB", corr.preamp_db))
                    .monospace()
                    .color(tokens.text_muted),
            );
            ui.add_space(SPACE_XS);

            let draw_channel =
                |col: &mut egui::Ui,
                 ci: usize,
                 ch: &flatfield_dsp::correction::ChannelCorrection| {
                    col.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "{} speaker ({} filters, trim {:+.1} dB)",
                                ch.name,
                                corr.filters_for(ci).len(),
                                ch.gain_db
                            ))
                            .strong()
                            .color(tokens.text),
                        )
                        .wrap(),
                    );
                    col.add_space(4.0);
                    for (fi, spec) in corr.filters_for(ci).iter().enumerate() {
                        col.add(
                            egui::Label::new(
                                RichText::new(format_filter_line(fi + 1, *spec))
                                    .text_style(TextStyle::Small)
                                    .monospace()
                                    .color(tokens.text_muted),
                            )
                            .wrap(),
                        );
                    }
                };
            if ui.available_width() < 520.0 || corr.channels.len() <= 1 {
                for (ci, ch) in corr.channels.iter().enumerate() {
                    if ci > 0 {
                        ui.add_space(SPACE_SM);
                    }
                    draw_channel(ui, ci, ch);
                }
            } else {
                ui.columns(corr.channels.len().max(1), |cols| {
                    for (ci, ch) in corr.channels.iter().enumerate() {
                        draw_channel(&mut cols[ci], ci, ch);
                    }
                });
            }
        });
    }
}

pub(crate) fn draw_speaker_graph_card(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    sp: &SpeakerReviewPlot,
    pad: i8,
    curve: &str,
) {
    card_frame(tokens, pad).show(ui, |ui| {
        ui.set_width(ui.available_width());
        crate::chart::speaker_card(ui, tokens, sp, curve, None);
    });
}

/// "Left speaker"; a lone speaker is just "Speaker".
#[must_use]
pub fn speaker_title(name: &str) -> String {
    if name == "Speaker" {
        "Speaker".to_string()
    } else {
        format!("{name} speaker")
    }
}

/// Review's chart for one speaker (`docs/charts.md` §12): its id is `review:<name>`.
pub(crate) fn speaker_chart<'a>(sp: &'a SpeakerReviewPlot, curve: &'a str) -> FrequencyChart<'a> {
    // Where the lines start: nothing below the measurements' sweep is drawn.
    let from = sp
        .target_curve
        .first()
        .map_or(NEARFIELD_F1_HZ, |p| 10f64.powf(p.x));
    let (low, high) = sp
        .scored_range
        .unwrap_or((sp.lf_cutoff_hz.max(from), sp.upper_limit_hz));
    let (lo, hi) = (low.log10(), high.log10());
    let inside = || {
        sp.correction
            .iter()
            .filter(move |p| p.x >= lo - 1e-9 && p.x <= hi + 1e-9)
    };
    let cut = inside()
        .min_by(|a, b| a.y.total_cmp(&b.y))
        .map_or((0.0, 1_000.0), |p| (p.y, 10f64.powf(p.x)));
    let lift = inside()
        .max_by(|a, b| a.y.total_cmp(&b.y))
        .map(|p| (p.y, 10f64.powf(p.x)));
    FrequencyChart {
        id: sp.chart_id.as_str(),
        f_lo: from,
        plays: sp.scored_range,
        proven: &sp.proven,
        // Shaded only when the person turned the range down under where it plays.
        broad_above: (sp.upper_limit_hz < sp.high_edge_hz * 0.99).then_some(sp.upper_limit_hz),
        spread: (!sp.spread_min.is_empty()).then_some((&sp.spread_min, &sp.spread_max)),
        quiet: &sp.quiet,
        lines: vec![
            (Line::Before, &sp.overall_measured),
            (Line::Target, &sp.target_curve),
            (Line::After, &sp.predicted_curve),
        ],
        correction: Some(&sp.correction),
        header: Some(Header {
            title: sp.title.as_str(),
            curve,
            before_db: sp.miss_before_db,
            after_db: sp.miss_after_db,
            range: (low, high),
            cut,
            lift,
            plays: (low, high),
        }),
        ..FrequencyChart::default()
    }
}

pub(crate) fn format_filter_line(index: usize, spec: FilterSpec) -> String {
    let (kind, (f0, q), gain) = match spec {
        FilterSpec::Peaking { f0, q, gain_db } => ("Bell", (f0, q), gain_db),
        FilterSpec::LowShelf { f0, q, gain_db } => ("Low shelf", (f0, q), gain_db),
        FilterSpec::HighShelf { f0, q, gain_db } => ("High shelf", (f0, q), gain_db),
        other => ("Filter", other.f0_q(), other.gain_db()),
    };
    format!(
        "#{index:02}  {kind:<10} {:>6.0} Hz  {:>+5.1} dB  Q {:.2}",
        f0, gain, q
    )
}
