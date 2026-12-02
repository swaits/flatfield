//! Review correction screen (SPEC §4 step 6, §7.1–7.3, §7.5, §7.5.1).
//!
//! Shows one graph per speaker with what was measured (each spot as a faint line
//! plus the overall view), the target curve, and the predicted result with the
//! correction. Exposes four plain-language controls ("Bass", "Treble tilt",
//! "Maximum boost", "Correct up to"), shows latency as a fixed fact ("No added
//! delay"), and provides an "Advanced" fold-out for channel mode and the filter
//! list per speaker.
//!
//! The optimizer runs on a background thread so the UI never blocks (`frame_cost.rs`).
//! While a solve is in flight, the previous curves remain visible and the top card
//! shows a spinner with "Working out your correction…". Knob drags are debounced and trigger a solve only after
//! settling.

use crate::plot::{
    NEARFIELD_F1_HZ, auto_y_bounds, db_y_spacer, format_db_tick, format_freq_tick, log_x_spacer,
};
use crate::spots::SpotMeasurement;
use crate::theme::{
    CARD_GUTTER, CARD_PADDING, MIN_HIT_TARGET, RADIUS_CARD, RADIUS_CHIP, SPACE_MD, SPACE_SM,
    SPACE_XS, Tokens, heading_style, readout_style,
};
use egui::{
    Align, Color32, CornerRadius, FontId, Frame, Layout, Margin, RichText, Slider, Stroke,
    TextStyle, vec2,
};
use egui_plot::{AxisHints, HoverPosition, Line, LineStyle, Plot, PlotPoint, PlotPoints, Span};
use flatfield_audio::spot::TOGETHER_LABEL;
use flatfield_cal::Calibration;
use flatfield_dsp::biquad::FilterSpec;
use flatfield_dsp::correction::{ChannelMode, Constraints, Correction};
use flatfield_dsp::optimize::{Ideal, LINK_HZ, Realized, ideal, realize};
use flatfield_dsp::target::{ChannelMeasurements, ChannelRegion, Rules, Target, grid, prepare};
use flatfield_export::Profile;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What every screen says while the correction is being worked out.
pub(crate) const WORKING_TITLE: &str = "Working out your correction…";
/// Height of the row holding a working state, the same when nothing is running.
pub(crate) const WORK_ROW_H: f32 = 36.0;

/// Spinner, what is happening, and one plain line about it.
pub(crate) fn working_label(ui: &mut egui::Ui, tokens: &Tokens, title: &str, detail: &str) {
    ui.add(egui::Spinner::new().size(22.0).color(tokens.accent_text));
    ui.add_space(SPACE_XS);
    ui.label(
        RichText::new(title)
            .text_style(heading_style())
            .color(tokens.accent_text),
    );
    ui.add_space(SPACE_SM);
    ui.add(
        egui::Label::new(
            RichText::new(detail)
                .text_style(TextStyle::Small)
                .color(tokens.text),
        )
        .truncate(),
    );
}

/// Debounce window after a slider drag before launching a background solve.
pub const DEBOUNCE_MS: u64 = 120;

/// Target curve preset exposed in `Decisions` (`decisions.json`, SPEC §5.5, §7.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetPreset {
    #[default]
    Nearfield,
    Flat,
    Room,
    Car,
}

/// How the correction is shared between channels (`decisions.json`, SPEC §7.5.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelModeChoice {
    /// Independent below 500 Hz, shared above (default for stereo).
    #[default]
    Linked,
    /// Independent filters per speaker.
    PerSpeaker,
    /// One shared EQ applied to all speakers.
    SameForBoth,
}

impl ChannelModeChoice {
    pub const ALL: [Self; 3] = [Self::Linked, Self::PerSpeaker, Self::SameForBoth];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Linked => "Linked (default)",
            Self::PerSpeaker => "Per speaker",
            Self::SameForBoth => "Same for both",
        }
    }

    #[must_use]
    pub fn to_dsp(self, channel_count: usize) -> ChannelMode {
        if channel_count <= 1 {
            return ChannelMode::PerChannel;
        }
        match self {
            Self::Linked => ChannelMode::LinkedHf { link_hz: LINK_HZ },
            Self::PerSpeaker => ChannelMode::PerChannel,
            Self::SameForBoth => ChannelMode::Global,
        }
    }
}

/// Serde-serializable user decisions on the Review screen (`decisions.json`, SPEC §5.5).
///
/// `bass_db` and `treble_tilt_db_per_oct` are the absolute values the optimizer
/// uses; `target` records which preset they started from.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Decisions {
    /// Target curve preset (Laptop default: `Nearfield`).
    pub target: TargetPreset,
    /// Bass level shelf below 120 Hz, dB (`-6.0..=+6.0`).
    pub bass_db: f64,
    /// Treble tilt above 1 kHz, dB per octave (`-2.0..=+1.0`, Nearfield default `-0.5`).
    pub treble_tilt_db_per_oct: f64,
    /// Maximum boost of the combined correction, dB (default `6.0`).
    pub max_boost_db: f64,
    /// Full correction upper limit, Hz (default `10_000.0`).
    pub correct_up_to_hz: f64,
    /// Channel mode selection (`Linked` by default for stereo).
    pub channel_mode: ChannelModeChoice,
}

impl Default for Decisions {
    fn default() -> Self {
        let t = Target::nearfield();
        let r = Rules::nearfield();
        Self {
            target: TargetPreset::Nearfield,
            bass_db: t.bass_db,
            treble_tilt_db_per_oct: t.tilt_db_per_octave,
            max_boost_db: r.boost_cap_db,
            correct_up_to_hz: r.upper_limit_hz.unwrap_or(10_000.0),
            channel_mode: ChannelModeChoice::Linked,
        }
    }
}

impl Decisions {
    #[must_use]
    pub fn to_target(&self) -> Target {
        Target {
            bass_db: self.bass_db,
            tilt_db_per_octave: self.treble_tilt_db_per_oct,
        }
    }

    #[must_use]
    pub fn to_rules(&self) -> Rules {
        Rules {
            boost_cap_db: self.max_boost_db,
            low_limit_hz: NEARFIELD_F1_HZ,
            upper_limit_hz: Some(self.correct_up_to_hz),
            ..Rules::nearfield()
        }
    }
}

/// Precomputed plot curves for one speaker on Review.
#[derive(Clone, Debug)]
pub struct SpeakerReviewPlot {
    /// Plain channel name ("Left", "Right", or "Speaker").
    pub name: String,
    /// Each measured spot's level-normalized curve (`f >= 50 Hz`).
    pub spot_curves: Vec<Vec<PlotPoint>>,
    /// Spatial power average across all measured spots (`f >= 50 Hz`).
    pub overall_measured: Vec<PlotPoint>,
    /// Target curve (`f >= 50 Hz`).
    pub target_curve: Vec<PlotPoint>,
    /// Predicted response after applying the correction to the overall measured curve (`f >= 50 Hz`).
    pub predicted_curve: Vec<PlotPoint>,
    /// Natural LF -6 dB roll-off cutoff, Hz.
    pub lf_cutoff_hz: f64,
    /// Upper frequency limit of full correction, Hz.
    pub upper_limit_hz: f64,
    /// Auto-ranged y-axis minimum, dB.
    pub y_min: f64,
    /// Auto-ranged y-axis maximum, dB.
    pub y_max: f64,
    /// RMS error vs target before correction, dB.
    pub error_before_db: f64,
    /// RMS error vs target after correction, dB.
    pub error_after_db: f64,
}

/// Complete solved correction bundle produced on the background worker thread.
#[derive(Clone, Debug)]
pub struct SolvedReview {
    pub decisions: Decisions,
    pub spot_count: usize,
    pub freqs: Vec<f64>,
    pub regions: Vec<ChannelRegion>,
    pub ideal: Ideal,
    /// The channel mode this solve used.
    pub mode: ChannelMode,
    /// Which solve this is (increases with every solve); Export uses it to know
    /// when its per-app numbers are out of date.
    pub generation: u64,
    /// Id of the export profile `primary` was realized for.
    pub primary_profile_id: String,
    /// Realized correction shown on Review (the PipeWire profile's limits).
    pub primary: Realized,
    /// Plot data per speaker channel.
    pub speaker_plots: Vec<SpeakerReviewPlot>,
    /// Region-wide RMS error before correction across all channels and spots, dB.
    pub before_error_db: f64,
    /// Region-wide RMS error after correction across all channels and spots, dB.
    pub after_error_db: f64,
    /// Summary sentence shown at the top of Review.
    pub summary_sentence: String,
}

struct PendingSolve {
    generation: u64,
    slot: Arc<Mutex<Option<SolvedReview>>>,
}

/// State of the Review screen.
pub struct ReviewState {
    decisions: Decisions,
    advanced_open: bool,
    solved: Option<SolvedReview>,
    pending: Option<PendingSolve>,
    generation: u64,
    /// Fingerprint of the measured spots + calibration + decisions last queued or solved.
    last_key: Option<SolveKey>,
    /// When a knob was last dragged; once settled (or released), a solve starts.
    debounce_until: Option<Instant>,
    /// Artificial delay for testing responsiveness while a solve is running.
    solve_delay_ms: u64,
    /// How long a dragged knob must rest before a solve starts.
    debounce_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct SolveKey {
    decisions: Decisions,
    spot_count: usize,
    cal_present: bool,
    cal_first_db: i64,
    first_spot_hash: u64,
}

impl Default for ReviewState {
    fn default() -> Self {
        Self::new()
    }
}

impl ReviewState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            decisions: Decisions::default(),
            advanced_open: false,
            solved: None,
            pending: None,
            generation: 0,
            last_key: None,
            debounce_until: None,
            solve_delay_ms: 0,
            debounce_ms: DEBOUNCE_MS,
        }
    }

    #[must_use]
    pub fn decisions(&self) -> &Decisions {
        &self.decisions
    }

    pub fn set_decisions(&mut self, decisions: Decisions) {
        self.decisions = decisions;
        self.debounce_until = None;
    }

    #[must_use]
    pub fn is_solving(&self) -> bool {
        self.pending.is_some() || self.debounce_until.is_some()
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
    }

    /// Poll any running background solve and launch a new one if measurements or settled knobs changed.
    pub fn poll(
        &mut self,
        ctx: &egui::Context,
        spots: &[Option<SpotMeasurement>],
        cal: Option<&Calibration>,
    ) {
        if let Some(p) = &self.pending {
            let finished = p.slot.lock().ok().and_then(|mut g| g.take());
            if let Some(mut res) = finished {
                res.generation = p.generation;
                self.solved = Some(res);
                self.pending = None;
            } else {
                // Still solving: nothing else to do this frame. Rebuilding the
                // channel measurements and solve key here would cost allocations
                // on every frame for no benefit — the frame the result lands on
                // re-checks and queues a follow-up solve if the knobs moved.
                ctx.request_repaint_after(Duration::from_millis(16));
                return;
            }
        }

        let channels = build_channel_measurements(spots, cal);
        if channels.is_empty() {
            self.solved = None;
            self.pending = None;
            self.last_key = None;
            return;
        }

        if let Some(until) = self.debounce_until {
            let now = Instant::now();
            if now < until {
                ctx.request_repaint_after(until.saturating_duration_since(now));
                return;
            }
            self.debounce_until = None;
        }

        let key = make_solve_key(&self.decisions, &channels, cal);
        if self.last_key.as_ref() != Some(&key) && self.pending.is_none() {
            self.start_solve(ctx, key, channels);
        }
    }

    fn start_solve(
        &mut self,
        ctx: &egui::Context,
        key: SolveKey,
        channels: Vec<ChannelMeasurements>,
    ) {
        self.generation += 1;
        let generation = self.generation;
        self.last_key = Some(key);
        let decisions = self.decisions.clone();
        let delay_ms = self.solve_delay_ms;
        let slot = Arc::new(Mutex::new(None));
        let slot_tx = Arc::clone(&slot);
        let ctx_clone = ctx.clone();

        std::thread::spawn(move || {
            lower_thread_priority();
            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
            let solved = compute_solve(&decisions, &channels);
            if let Ok(mut g) = slot_tx.lock() {
                *g = Some(solved);
            }
            ctx_clone.request_repaint();
        });

        self.pending = Some(PendingSolve { generation, slot });
    }

    /// Draw the Review screen content.
    pub fn draw(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        tokens: &Tokens,
        spots: &[Option<SpotMeasurement>],
        cal: Option<&Calibration>,
        compact: bool,
    ) {
        let pad = if compact { 12 } else { CARD_PADDING as i8 };
        let measured_count = spots.iter().flatten().count();
        if measured_count == 0 {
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
            return;
        }

        // The background solve is polled once per frame in
        // `FlatfieldApp::poll_background`, before drawing; not again here.
        let solving = self.is_solving();

        // Top summary card + Advanced toggle button. While a solve runs the card turns
        // into the working state; its top row keeps the same height either way.
        let mut summary = card_frame(tokens, pad);
        if solving {
            summary = summary
                .fill(tokens.accent_tint)
                .stroke(Stroke::new(1.0, tokens.accent));
        }
        summary.show(ui, |ui| {
            ui.set_width(ui.available_width());
            let row = vec2(ui.available_width(), WORK_ROW_H);
            ui.allocate_ui_with_layout(row, Layout::right_to_left(Align::Center), |ui| {
                let adv_label = if self.advanced_open {
                    "Hide Advanced"
                } else {
                    "Advanced"
                };
                let adv_btn = egui::Button::new(adv_label).min_size(vec2(96.0, MIN_HIT_TARGET));
                if ui.add(adv_btn).clicked() {
                    self.advanced_open = !self.advanced_open;
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    if solving {
                        let detail = if self.solved.is_some() {
                            "The graphs show the last result until it's ready."
                        } else {
                            "This can take a few seconds."
                        };
                        working_label(ui, tokens, WORKING_TITLE, detail);
                    } else {
                        let headline = match &self.solved {
                            Some(s) => s.summary_sentence.clone(),
                            None => format!("Your {}", spot_noun(measured_count)),
                        };
                        ui.add(
                            egui::Label::new(
                                RichText::new(headline)
                                    .text_style(heading_style())
                                    .color(tokens.text),
                            )
                            .truncate(),
                        );
                    }
                });
            });

            if let Some(solved) = &self.solved {
                ui.add_space(SPACE_XS);
                draw_summary_strip(ui, tokens, solved, cal.is_some());
            }
        });

        ui.add_space(if compact { 8.0 } else { CARD_GUTTER });

        // Main two-column area: left column (2/3 width) has one graph per speaker;
        // right column (1/3 width) has the four controls + fixed latency fact.
        let total_w = ui.available_width();
        let gutter = if compact { 12.0 } else { CARD_GUTTER };
        let controls_w = (total_w * 0.32).clamp(260.0, 360.0);
        let plots_w = (total_w - controls_w - gutter).max(320.0);

        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gutter;

            // Left column: one graph card per speaker.
            ui.allocate_ui_with_layout(
                vec2(plots_w, ui.available_height()),
                Layout::top_down(Align::LEFT),
                |ui| {
                    ui.set_width(plots_w);
                    if let Some(solved) = &self.solved {
                        let plot_h = if compact { 185.0 } else { 220.0 };
                        for (idx, sp) in solved.speaker_plots.iter().enumerate() {
                            if idx > 0 {
                                ui.add_space(gutter);
                            }
                            draw_speaker_graph_card(ui, tokens, sp, pad, plot_h);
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
                },
            );

            // Right column: four plain-word controls + Latency fact.
            ui.allocate_ui_with_layout(
                vec2(controls_w, ui.available_height()),
                Layout::top_down(Align::LEFT),
                |ui| {
                    ui.set_width(controls_w);
                    self.draw_controls_card(ui, ctx, tokens, pad);
                },
            );
        });

        // Advanced fold-out: channel mode and filter list per speaker.
        if self.advanced_open {
            ui.add_space(gutter);
            self.draw_advanced_card(ui, ctx, tokens, pad);
        }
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
                RichText::new("Low frequencies below 120 Hz.")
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
                RichText::new("Gentle slope above 1 kHz (negative is warmer).")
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
                RichText::new("Full correction below this; only broad balance above.")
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
        card_frame(tokens, pad).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Advanced")
                    .text_style(heading_style())
                    .color(tokens.text),
            );
            ui.add_space(SPACE_SM);

            ui.horizontal(|ui| {
                ui.label(RichText::new("Channel mode:").color(tokens.text));
                for mode in ChannelModeChoice::ALL {
                    let selected = self.decisions.channel_mode == mode;
                    if ui.selectable_label(selected, mode.label()).clicked()
                        && self.decisions.channel_mode != mode
                    {
                        self.decisions.channel_mode = mode;
                        self.debounce_until = None;
                        ctx.request_repaint();
                    }
                }
            });

            if let Some(solved) = &self.solved {
                ui.add_space(SPACE_SM);
                let corr = &solved.primary.correction;
                ui.label(
                    RichText::new(format!("Preamp: {:+.1} dB", corr.preamp_db))
                        .monospace()
                        .color(tokens.text_muted),
                );
                ui.add_space(SPACE_XS);

                ui.columns(corr.channels.len().max(1), |cols| {
                    for (ci, ch) in corr.channels.iter().enumerate() {
                        let col = &mut cols[ci];
                        col.label(
                            RichText::new(format!(
                                "{} speaker ({} filters, trim {:+.1} dB)",
                                ch.name,
                                corr.filters_for(ci).len(),
                                ch.gain_db
                            ))
                            .strong()
                            .color(tokens.text),
                        );
                        col.add_space(4.0);
                        for (fi, spec) in corr.filters_for(ci).iter().enumerate() {
                            col.label(
                                RichText::new(format_filter_line(fi + 1, *spec))
                                    .text_style(TextStyle::Small)
                                    .monospace()
                                    .color(tokens.text_muted),
                            );
                        }
                    }
                });
            }
        });
    }
}

fn draw_summary_strip(ui: &mut egui::Ui, tokens: &Tokens, solved: &SolvedReview, calibrated: bool) {
    ui.horizontal_wrapped(|ui| {
        let corr = &solved.primary.correction;
        let max_filters = (0..corr.channels.len())
            .map(|c| corr.filters_for(c).len())
            .max()
            .unwrap_or(0);

        summary_chip(ui, tokens, "Filters", &format!("{max_filters} per speaker"));
        summary_chip(
            ui,
            tokens,
            "Volume lowered by",
            &format!("{:.1} dB (prevents clipping)", -corr.preamp_db),
        );
        // Latency ("No added delay") is shown once, in the controls card.
        ui.label(
            RichText::new(if calibrated {
                "Mic calibration applied"
            } else {
                "No mic calibration"
            })
            .text_style(TextStyle::Small)
            .color(tokens.text_muted),
        );
    });
}

fn summary_chip(ui: &mut egui::Ui, tokens: &Tokens, label: &str, value: &str) {
    Frame::new()
        .fill(tokens.surface_input)
        .stroke(Stroke::new(1.0, tokens.border))
        .corner_radius(CornerRadius::same(RADIUS_CHIP))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(label)
                        .text_style(TextStyle::Small)
                        .color(tokens.text_muted),
                );
                ui.label(
                    RichText::new(value)
                        .text_style(readout_style())
                        .size(13.0)
                        .color(tokens.text),
                );
            });
        });
}

fn draw_speaker_graph_card(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    sp: &SpeakerReviewPlot,
    pad: i8,
    height: f32,
) {
    card_frame(tokens, pad).show(ui, |ui| {
        ui.set_width(ui.available_width());
        let heading = if sp.name == "Speaker" {
            "Speaker".to_string()
        } else {
            format!("{} speaker", sp.name)
        };
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(&heading)
                    .text_style(heading_style())
                    .color(tokens.text),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(format!(
                        "±{:.1} dB from target (was ±{:.1} dB)",
                        sp.error_after_db, sp.error_before_db
                    ))
                    .text_style(TextStyle::Small)
                    .monospace()
                    .color(tokens.text_muted),
                );
            });
        });
        ui.add_space(4.0);

        // Legend row
        ui.horizontal(|ui| {
            legend_swatch(ui, tokens.data_measured, false, "Measured");
            ui.add_space(SPACE_SM);
            legend_swatch(ui, tokens.data_target, true, "Target");
            ui.add_space(SPACE_SM);
            legend_swatch(ui, tokens.data_predicted, false, "With correction");
        });
        ui.add_space(4.0);

        draw_speaker_plot(ui, tokens, sp, height);
    });
}

fn legend_swatch(ui: &mut egui::Ui, color: Color32, dashed: bool, label: &str) {
    let (sw, _) = ui.allocate_exact_size(vec2(18.0, 10.0), egui::Sense::hover());
    let p = ui.painter();
    if dashed {
        let mid_y = sw.center().y;
        p.line_segment(
            [
                egui::pos2(sw.left(), mid_y),
                egui::pos2(sw.left() + 7.0, mid_y),
            ],
            Stroke::new(1.8, color),
        );
        p.line_segment(
            [
                egui::pos2(sw.right() - 7.0, mid_y),
                egui::pos2(sw.right(), mid_y),
            ],
            Stroke::new(1.8, color),
        );
    } else {
        p.line_segment(
            [sw.left_center(), sw.right_center()],
            Stroke::new(2.0, color),
        );
    }
    ui.label(
        RichText::new(label)
            .text_style(TextStyle::Small)
            .color(ui.visuals().text_color()),
    );
}

fn draw_speaker_plot(ui: &mut egui::Ui, tokens: &Tokens, sp: &SpeakerReviewPlot, height: f32) {
    let x_lo = 20.0_f64.log10();
    let x_hi = 20_000.0_f64.log10();

    let x_axis = AxisHints::new_x()
        .label(
            RichText::new("Frequency (Hz)")
                .size(12.0)
                .color(tokens.text_muted),
        )
        .formatter(format_freq_tick)
        .tick_label_color(tokens.text_muted)
        .tick_label_font(FontId::proportional(12.0))
        .label_spacing(8.0..=16.0);
    let y_axis = AxisHints::new_y()
        .label(RichText::new("dB").size(12.0).color(tokens.text_muted))
        .formatter(format_db_tick)
        .tick_label_color(tokens.text_muted)
        .tick_label_font(FontId::proportional(12.0))
        .label_spacing(8.0..=14.0);

    let faint_spot_color = Color32::from_rgba_unmultiplied(
        tokens.data_measured.r(),
        tokens.data_measured.g(),
        tokens.data_measured.b(),
        90,
    );

    ui.scope(|ui| {
        let visuals = ui.visuals_mut();
        visuals.extreme_bg_color = tokens.surface_card;
        let grid_alpha = if tokens.dark_mode { 200 } else { 255 };
        visuals.override_text_color = Some(Color32::from_rgba_unmultiplied(
            tokens.border.r(),
            tokens.border.g(),
            tokens.border.b(),
            grid_alpha,
        ));
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, tokens.border);

        Plot::new(format!("review_plot_{}", sp.name))
            .height(height)
            .show_background(false)
            .show_grid(true)
            .x_grid_spacer(log_x_spacer)
            .y_grid_spacer(db_y_spacer)
            .custom_x_axes(vec![x_axis])
            .custom_y_axes(vec![y_axis])
            .allow_scroll(false)
            .allow_drag(false)
            .allow_zoom(false)
            .allow_boxed_zoom(false)
            .allow_double_click_reset(false)
            .label_formatter(|pos| {
                let value = match pos {
                    HoverPosition::NearDataPoint { position, .. }
                    | HoverPosition::Elsewhere { position } => position,
                };
                let freq = 10.0_f64.powf(value.x);
                if freq >= 1_000.0 {
                    Some(format!("{:.2} kHz\n{:+.1} dB", freq / 1_000.0, value.y))
                } else {
                    Some(format!("{:.0} Hz\n{:+.1} dB", freq, value.y))
                }
            })
            .show(ui, |plot_ui| {
                plot_ui.set_plot_bounds_x(x_lo..=x_hi);
                plot_ui.set_plot_bounds_y(sp.y_min..=sp.y_max);

                let excluded_lo = sp.lf_cutoff_hz.max(NEARFIELD_F1_HZ);
                if excluded_lo > 20.0 {
                    plot_ui.span(
                        Span::new("", x_lo..=excluded_lo.log10())
                            .fill(tokens.data_excluded)
                            .border_width(0.0),
                    );
                }
                if sp.upper_limit_hz < 20_000.0 {
                    plot_ui.span(
                        Span::new("", sp.upper_limit_hz.log10()..=x_hi)
                            .fill(tokens.data_excluded)
                            .border_width(0.0),
                    );
                }

                // 1a. Individual spots as faint lines (when more than 1 spot is measured).
                if sp.spot_curves.len() > 1 {
                    for (idx, pts) in sp.spot_curves.iter().enumerate() {
                        plot_ui.line(
                            Line::new(format!("Spot {}", idx + 1), PlotPoints::Borrowed(pts))
                                .color(faint_spot_color)
                                .width(1.0),
                        );
                    }
                }

                // 1b. Overall measured curve (2 px muted).
                plot_ui.line(
                    Line::new("Measured", PlotPoints::Borrowed(&sp.overall_measured))
                        .color(tokens.data_measured)
                        .width(2.0),
                );

                // 2. Target curve (dashed).
                plot_ui.line(
                    Line::new("Target", PlotPoints::Borrowed(&sp.target_curve))
                        .color(tokens.data_target)
                        .style(LineStyle::dashed_loose())
                        .width(1.5),
                );

                // 3. Predicted curve with correction (2 px amber accent).
                plot_ui.line(
                    Line::new("With correction", PlotPoints::Borrowed(&sp.predicted_curve))
                        .color(tokens.data_predicted)
                        .width(2.0),
                );
            });
    });
}

fn format_filter_line(index: usize, spec: FilterSpec) -> String {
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

fn spot_noun(count: usize) -> String {
    if count == 1 {
        "1 spot".to_string()
    } else {
        format!("{count} spots")
    }
}

/// Build `ChannelMeasurements` from the measured spots for each individual speaker channel
/// (excluding `TOGETHER_LABEL`).
pub fn build_channel_measurements(
    spots: &[Option<SpotMeasurement>],
    cal: Option<&Calibration>,
) -> Vec<ChannelMeasurements> {
    let freqs = grid();
    let mut labels: Vec<String> = Vec::new();
    for m in spots.iter().flatten() {
        for c in &m.curves {
            if c.label != TOGETHER_LABEL && !labels.contains(&c.label) {
                labels.push(c.label.clone());
            }
        }
    }

    labels
        .into_iter()
        .filter_map(|label| {
            let mut positions = Vec::new();
            for m in spots.iter().flatten() {
                if let Some(sc) = m.curves.iter().find(|c| c.label == label)
                    && sc.curve.uncalibrated_db.len() == freqs.len()
                {
                    let calibrated: Vec<f64> = freqs
                        .iter()
                        .zip(&sc.curve.uncalibrated_db)
                        .map(|(&f, &raw)| match cal {
                            Some(c) => c.apply_db(f, raw),
                            None => raw,
                        })
                        .collect();
                    positions.push(calibrated);
                }
            }
            if positions.is_empty() {
                return None;
            }
            let n = positions.len();
            Some(ChannelMeasurements {
                name: label,
                positions,
                weights: vec![1.0; n],
            })
        })
        .collect()
}

fn make_solve_key(
    decisions: &Decisions,
    channels: &[ChannelMeasurements],
    cal: Option<&Calibration>,
) -> SolveKey {
    let spot_count = channels.first().map_or(0, |c| c.positions.len());
    let cal_first_db = cal.map_or(0, |c| (c.correction_db(1_000.0) * 1e6) as i64);
    let first_spot_hash = channels
        .first()
        .and_then(|c| c.positions.first())
        .map_or(0, |p| {
            p.iter().step_by(16).fold(0u64, |acc, &v| {
                acc.wrapping_mul(31).wrapping_add(v.to_bits())
            })
        });
    SolveKey {
        decisions: decisions.clone(),
        spot_count,
        cal_present: cal.is_some(),
        cal_first_db,
        first_spot_hash,
    }
}

/// Run the optimizer for `decisions` and `channels`: the ideal correction, then its
/// realization under the PipeWire profile's limits, which is what Review shows.
/// (Other apps' limits are realized on demand by [`realize_profiles`].)
#[must_use]
pub fn compute_solve(decisions: &Decisions, channels: &[ChannelMeasurements]) -> SolvedReview {
    let freqs = grid();
    let target = decisions.to_target();
    let rules = decisions.to_rules();
    let regions = prepare(&freqs, channels, &target, &rules);
    let id = ideal(&freqs, &regions);

    let mode = decisions.channel_mode.to_dsp(regions.len());
    let profiles =
        flatfield_export::list_profiles().unwrap_or_else(|_| flatfield_export::builtin_profiles());
    let primary_profile = profiles
        .iter()
        .find(|p| p.id == PRIMARY_PROFILE_ID)
        .or(profiles.first())
        .cloned()
        .unwrap_or_else(|| flatfield_export::builtin_profiles().remove(0));
    let primary = realize(
        &freqs,
        &regions,
        &id,
        &primary_profile.constraints,
        effective_mode(&primary_profile.constraints, mode),
    );

    let fs = primary_profile.constraints.sample_rate;

    let zero_corr = vec![0.0; freqs.len()];
    let mut speaker_plots = Vec::with_capacity(regions.len());
    let mut before_sq_sum = 0.0;
    let mut after_sq_sum = 0.0;

    for (ci, reg) in regions.iter().enumerate() {
        let err_before = reg.rms_error_db(&zero_corr);
        let err_after = primary
            .channels
            .get(ci)
            .map_or(err_before, |r| r.error_vs_target_db);
        before_sq_sum += err_before * err_before;
        after_sq_sum += err_after * err_after;

        let sp = build_speaker_plot(
            &freqs,
            &channels[ci],
            reg,
            &primary.correction,
            ci,
            fs,
            decisions.correct_up_to_hz,
            err_before,
            err_after,
        );
        speaker_plots.push(sp);
    }

    let nch = regions.len().max(1) as f64;
    let before_error_db = (before_sq_sum / nch).sqrt();
    let after_error_db = (after_sq_sum / nch).sqrt();
    let spot_count = channels.first().map_or(0, |c| c.positions.len());

    let summary_sentence = format!(
        "Within ±{:.1} dB of the target across your {} (was ±{:.1} dB).",
        after_error_db,
        spot_noun(spot_count),
        before_error_db
    );

    SolvedReview {
        decisions: decisions.clone(),
        spot_count,
        freqs,
        regions,
        ideal: id,
        mode,
        generation: 0,
        primary_profile_id: primary_profile.id.clone(),
        primary,
        speaker_plots,
        before_error_db,
        after_error_db,
        summary_sentence,
    }
}

/// Make the calling thread (and the threads it spawns) yield to the UI thread: the
/// optimizer uses every core for seconds, and the window must stay smooth meanwhile.
pub fn lower_thread_priority() {
    #[cfg(target_os = "linux")]
    // SAFETY: `setpriority` only changes the scheduling niceness of the calling
    // thread (who = 0 with PRIO_PROCESS is the calling thread on Linux); it touches
    // no memory. A failure just leaves the priority unchanged.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
    }
}

/// Id of the export profile Review shows (built into Linux, works with every app).
pub const PRIMARY_PROFILE_ID: &str = "pipewire";

/// The mode an output can actually do: a single shared EQ when it has no per-channel filters.
fn effective_mode(c: &Constraints, mode: ChannelMode) -> ChannelMode {
    if c.per_channel {
        mode
    } else {
        ChannelMode::Global
    }
}

/// Realize the solved ideal under each profile's own limits (SPEC §7.5 steps 2–4). Profiles
/// with identical limits share one realization, and the profile Review already shows
/// reuses it. Heavy (seconds): run it off the UI thread.
#[must_use]
pub fn realize_profiles(solved: &SolvedReview, profiles: &[Profile]) -> BTreeMap<String, Realized> {
    let mut cache: Vec<(Constraints, ChannelMode, Realized)> = Vec::new();
    let mut out = BTreeMap::new();
    for prof in profiles {
        let mode = effective_mode(&prof.constraints, solved.mode);
        let found = if prof.id == solved.primary_profile_id {
            Some(solved.primary.clone())
        } else {
            cache
                .iter()
                .find(|(c, m, _)| c == &prof.constraints && *m == mode)
                .map(|(_, _, r)| r.clone())
        };
        let realized = found.unwrap_or_else(|| {
            let r = realize(
                &solved.freqs,
                &solved.regions,
                &solved.ideal,
                &prof.constraints,
                mode,
            );
            cache.push((prof.constraints.clone(), mode, r.clone()));
            r
        });
        out.insert(prof.id.clone(), realized);
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn build_speaker_plot(
    freqs: &[f64],
    ch: &ChannelMeasurements,
    reg: &ChannelRegion,
    corr: &Correction,
    ci: usize,
    fs: f64,
    upper_limit_hz: f64,
    error_before_db: f64,
    error_after_db: f64,
) -> SpeakerReviewPlot {
    let n = freqs.len();
    // Each position's level-normalized response: `target_db + deviation_db[p]`,
    // except above `upper_limit_hz` where `prepare` octave-smoothed `deviation_db`;
    // reconstruct directly from `ch.positions` normalized to `reg.anchor_db` so the
    // displayed measured curve shows the true variable-smoothed measurement everywhere.
    let mids: Vec<f64> = ch
        .positions
        .iter()
        .map(|p| {
            let (mut s, mut cnt) = (0.0, 0usize);
            for (&f, &v) in freqs.iter().zip(p) {
                if (500.0..=2_000.0).contains(&f) {
                    s += v;
                    cnt += 1;
                }
            }
            if cnt > 0 { s / cnt as f64 } else { 0.0 }
        })
        .collect();

    let norm_positions: Vec<Vec<f64>> = ch
        .positions
        .iter()
        .zip(&mids)
        .map(|(p, &m)| p.iter().map(|&d| d - m + reg.anchor_db).collect())
        .collect();

    // Spatial power average across positions.
    let avg_db: Vec<f64> = (0..n)
        .map(|i| {
            let pwr: f64 = norm_positions
                .iter()
                .zip(&reg.position_weights)
                .map(|(p, &w)| w * 10f64.powf(p[i] / 10.0))
                .sum();
            10.0 * pwr.max(1e-24).log10()
        })
        .collect();

    // Correction curve without preamp/trim offset so predicted aligns with target_db.
    let offset = corr.preamp_db + corr.channels[ci].gain_db;
    let corr_db: Vec<f64> = corr
        .response_db(ci, fs, freqs)
        .into_iter()
        .map(|v| v - offset)
        .collect();

    // Above upper_limit_hz, if broad_above_limit is active, the optimizer fit against
    // octave-smoothed data; for display, `avg_db + corr_db` is the true predicted
    // spatially averaged response.
    let pred_db: Vec<f64> = avg_db.iter().zip(&corr_db).map(|(m, c)| m + c).collect();

    let mut lo = f64::INFINITY;
    let mut hi = f64::NEG_INFINITY;

    let to_pts = |curve: &[f64], lo: &mut f64, hi: &mut f64| -> Vec<PlotPoint> {
        freqs
            .iter()
            .zip(curve)
            .filter(|&(&f, _)| f >= NEARFIELD_F1_HZ)
            .map(|(&f, &db)| {
                *lo = lo.min(db);
                *hi = hi.max(db);
                PlotPoint::new(f.log10(), db)
            })
            .collect()
    };

    // The faint per-spot lines count toward the y-range too, so none is clipped.
    let spot_curves: Vec<Vec<PlotPoint>> = norm_positions
        .iter()
        .map(|p| to_pts(p, &mut lo, &mut hi))
        .collect();

    let overall_measured = to_pts(&avg_db, &mut lo, &mut hi);
    let target_curve = to_pts(&reg.target_db, &mut lo, &mut hi);
    let predicted_curve = to_pts(&pred_db, &mut lo, &mut hi);

    let (y_min, y_max) = auto_y_bounds(lo, hi);

    SpeakerReviewPlot {
        name: ch.name.clone(),
        spot_curves,
        overall_measured,
        target_curve,
        predicted_curve,
        lf_cutoff_hz: reg.lf_cutoff_hz,
        upper_limit_hz,
        y_min,
        y_max,
        error_before_db,
        error_after_db,
    }
}

/// Highest positive filter response gain (excluding preamp and level trim) across all channels, dB.
#[must_use]
pub fn max_filter_boost_db(corr: &Correction, fs: f64) -> f64 {
    let freqs = grid();
    let mut peak = f64::NEG_INFINITY;
    for ch in 0..corr.channels.len() {
        let offset = corr.preamp_db + corr.channels[ch].gain_db;
        for v in corr.response_db(ch, fs, &freqs) {
            peak = peak.max(v - offset);
        }
    }
    peak
}

fn card_frame(tokens: &Tokens, pad: i8) -> Frame {
    Frame::new()
        .fill(tokens.surface_card)
        .stroke(Stroke::new(1.0, tokens.border))
        .corner_radius(CornerRadius::same(RADIUS_CARD))
        .inner_margin(Margin::same(pad))
}
