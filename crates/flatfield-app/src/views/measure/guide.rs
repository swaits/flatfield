//! The one instruction and the one time Level and Measure show at every moment.

use crate::measure_loop::Work;
use crate::spots::Ear;
use crate::theme::{Tokens, heading_style};
use flatfield_audio::{MeasureRequest, SweepPreset};
use flatfield_session::ScenarioKind;

use crate::app::*;
use crate::views::measure::run::speaker_word;

/// Seconds of working out after each pass, on a slow computer.
pub const WORK_S: f64 = 4.0;

/// What the page asks the person to do now, and for how long.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Guide {
    /// One instruction, the largest words on the page.
    pub step: String,
    /// One time: a countdown, or about how long is left; empty where no time applies.
    pub time: String,
}

/// "Sound starts in 3 s".
fn starts_in(s: f64) -> String {
    format!("Sound starts in {} s", s.ceil().max(1.0))
}

/// Round the remaining time up to five seconds.
#[must_use]
pub fn about(s: f64, what: &str) -> String {
    if s < 60.0 {
        return format!("About {} s {what}", (s / 5.0).ceil() * 5.0);
    }
    let m = (s / 60.0).round().max(1.0);
    format!("About {m} minute{} {what}", if m > 1.0 { "s" } else { "" })
}

/// An error's words split in two: what happened (its first sentence, for the banner)
/// and what to do next (the rest, the page's instruction). One sentence is all to do.
#[must_use]
pub fn split_error(msg: &str) -> (String, String) {
    match msg.split_once(". ") {
        Some((happened, todo)) => (format!("{happened}."), todo.trim().to_string()),
        None => (String::new(), msg.trim().to_string()),
    }
}

/// Before the first pass ends the length is a guess: said in half minutes.
#[must_use]
pub fn about_roughly(s: f64, what: &str) -> String {
    let m = ((s / 30.0).round() / 2.0).max(1.0);
    format!("About {m} minute{} {what}", if m > 1.0 { "s" } else { "" })
}

const LATE: &str = "A little longer: this speaker needs more passes";

pub(crate) fn close_action(label: &str, narrow: bool) -> String {
    let who = speaker_word(label).to_lowercase();
    if narrow {
        format!("{} speaker up close", speaker_word(label))
    } else {
        format!("Measure {who} speaker up close")
    }
}

// Nearest-rank 90th percentile by spot in three recorded laptop sessions.
// Use the loop limit beyond the measured spots.
fn expected_passes(spot: usize) -> usize {
    match spot {
        0 => 5,
        1 => 7,
        _ => flatfield_dsp::push::MAX_ROUNDS,
    }
}

fn passes_in_all(view: &crate::measure_loop::LoopView, spot: usize) -> usize {
    let min = flatfield_dsp::stopping::MIN_ROUNDS;
    if view.rounds >= min && view.pushing == 0 && view.steady.iter().all(|s| *s) {
        view.rounds
    } else {
        expected_passes(spot).max(min).max(view.rounds + 1)
    }
}

impl FlatfieldApp {
    // With Back and Measure again beside it, the full close-mic label needs
    // a 400-point window at the standard text size.
    pub(crate) fn compact_close_action(&self, ui: &egui::Ui) -> bool {
        ui.ctx().input(|i| i.viewport_rect().width()) < 400.0 * self.text_scale
    }

    /// Where spot `i` is, by the name the picture uses: "your left ear", "seat 2".
    #[must_use]
    pub fn spot_place(&self, i: usize) -> String {
        if self.kind == ScenarioKind::Stereo {
            return if self.seats > 1 {
                format!("seat {}", i + 1)
            } else {
                "your listening seat".to_string()
            };
        }
        match self.spot_table.get(i) {
            Some(s) if s.ear == Ear::Centre => "the middle of your head".to_string(),
            Some(s) => s.describe().trim_start_matches("mic at ").to_string(),
            None => crate::spots::spot_label(self.spot_table, &self.spot_labels, i)
                .trim_start_matches("Mic at ")
                .trim_start_matches("mic at ")
                .to_string(),
        }
    }

    /// Seconds one sweep of a spot takes on the chosen devices.
    fn sweep_s(&self) -> f64 {
        let mut r = MeasureRequest::new("", "");
        r.preset = if self.kind == ScenarioKind::Stereo {
            SweepPreset::Room
        } else {
            SweepPreset::Laptop
        };
        crate::measure_loop::sweep_seconds(&r)
    }

    /// Seconds one pass takes: a sweep of each speaker and of all together, then working out.
    fn pass_s(&self) -> f64 {
        self.spot_labels().len() as f64 * self.sweep_s() + WORK_S
    }

    /// Seconds for this spot, including the first spot’s stepped volume check.
    #[must_use]
    pub fn spot_estimate_s(&self) -> f64 {
        let probe = self.spots.iter().all(Option::is_none) && self.safe_ceiling.is_none();
        expected_passes(self.current_spot) as f64 * self.pass_s()
            + if probe {
                let steps =
                    (flatfield_dsp::push::CEILING_DB / crate::safe_level::PROBE_STEP_DB).ceil();
                self.spot_channels().len() as f64 * (1.0 + steps) * self.sweep_s()
            } else {
                0.0
            }
    }

    /// Seconds left of the spot or close-mic sweep being measured: what the sweeps still
    /// to play take, never more than shown before (it never counts up). `None` when
    /// nothing is being measured.
    #[must_use]
    pub fn measure_left_s(&self) -> Option<f64> {
        let run = self.spot_run.as_ref()?;
        let st = self.spot_status.as_ref();
        let playing = st.map_or(0.0, |s| s.spot_left_s + s.countdown_s.unwrap_or(0.0));
        let mut shown = run.eta.lock().ok()?;
        let now = if run.close.is_some() {
            playing
        } else {
            // Until the first pass ends, the estimate made at the start stands (a rough one,
            // said in half minutes); from then on what the passes found sets it.
            let view = self.loop_view_of(run.spot).unwrap_or_default();
            if view.rounds == 0 {
                if shown.is_infinite() {
                    *shown = self.spot_estimate_s();
                }
                return Some(*shown);
            }
            let this = match view.work {
                Work::Sweeping if st.is_some_and(|s| s.events > 0) => playing + WORK_S,
                _ => WORK_S + self.pass_s(),
            };
            let after = passes_in_all(&view, run.spot).saturating_sub(view.rounds + 1) as f64
                * self.pass_s();
            this + after
        };
        *shown = shown.min(now);
        Some(*shown)
    }

    /// The Measure page's instruction and time.
    #[must_use]
    pub fn measure_guide(&self, narrow: bool) -> Guide {
        let cur = self.current_spot;
        let place = self.spot_place(cur);
        let counting = self.spot_status.as_ref().and_then(|s| s.countdown_s);
        let left = self.measure_left_s();
        let view = self
            .spot_run
            .as_ref()
            .filter(|r| r.close.is_none())
            .and_then(|r| self.loop_view_of(r.spot));
        // Finishing the expected pass is not evidence of another sweep.
        let extra_pass = view.as_ref().is_some_and(|v| {
            let pass = match v.work {
                Work::Idle => return false,
                Work::Sweeping => v.rounds + 1,
                Work::Combining { rounds } => rounds,
                Work::Solving { .. } => v.rounds,
            };
            pass > expected_passes(cur)
        });
        let time_now = || match (counting, left) {
            (Some(c), _) => starts_in(c),
            (None, Some(l)) if view.as_ref().is_some_and(|v| v.rounds == 0) => {
                about_roughly(l, "left")
            }
            (None, Some(_)) if extra_pass => LATE.to_string(),
            (None, Some(l)) => about(l.max(1.0), "left"),
            (None, None) => String::new(),
        };
        if !self.is_measuring()
            && let Some(msg) = &self.error_message
        {
            return Guide {
                step: split_error(msg).1,
                time: String::new(),
            };
        }
        if let Some((step, _)) = self.before_sweep() {
            return Guide {
                step,
                time: String::new(),
            };
        }
        if let Some(label) = self.close_mic_label() {
            let who = speaker_word(&label).to_lowercase();
            return if self.is_measuring() {
                Guide {
                    step: format!("Hold still: mic 2 cm from the {who} speaker"),
                    time: time_now(),
                }
            } else {
                Guide {
                    step: format!(
                        "Hold the mic 2 cm from the {who} speaker, then press {}",
                        close_action(&label, narrow)
                    ),
                    time: "Takes about 15 s".to_string(),
                }
            };
        }
        if self.is_measuring() {
            return Guide {
                step: format!("Hold still and keep quiet: mic at {place}"),
                time: time_now(),
            };
        }
        if self.needs_sub_answer() {
            return Guide {
                step: "Answer the subwoofer question below first".to_string(),
                time: String::new(),
            };
        }
        let estimate = self.spot_estimate_s();
        let stopped = self
            .spot_status
            .as_ref()
            .is_some_and(|s| s.headline == "Stopped");
        if self.spots[cur].is_none() {
            return Guide {
                step: format!(
                    "{}Put the mic at {place}, then press Measure spot {}",
                    if stopped { "Stopped. " } else { "" },
                    cur + 1
                ),
                time: about_roughly(estimate, "at this spot"),
            };
        }
        // Stopping a repeat keeps the spot's earlier result: say so.
        let state = if stopped {
            format!("Stopped. Spot {} kept.", cur + 1)
        } else {
            format!("Spot {} done.", cur + 1)
        };
        match self.next_unmeasured() {
            Some(i) => {
                let left: usize = self
                    .spots
                    .iter()
                    .enumerate()
                    .filter(|(_, s)| s.is_none())
                    .map(|(i, _)| expected_passes(i))
                    .sum();
                Guide {
                    step: format!(
                        "{state} Next: move the mic to {} (spot {}), then press Next spot",
                        self.spot_place(i),
                        i + 1
                    ),
                    time: about_roughly(left as f64 * self.pass_s(), "to go"),
                }
            }
            None => Guide {
                step: match self.spots.len() {
                    _ if stopped => format!("{state} Press Next: Review"),
                    1 => "Spot measured. Press Next: Review".to_string(),
                    n => format!("All {n} spots done. Press Next: Review"),
                },
                time: String::new(),
            },
        }
    }
}

/// The longest Measure instruction: its slot holds this many lines at any width, so
/// nothing below moves as the words change.
pub const LONGEST_MEASURE: &str = "Stopped. Spot 2 kept. Next: move the mic to the middle of your head (spot 3), then press Next spot";

/// The longest time either page shows (see [`LONGEST_MEASURE`]).
const LONGEST_TIME: &str = "Test sound stops by itself in 1 min 59 s";

/// The longest Level instruction (see [`LONGEST_MEASURE`]).
pub const LONGEST_LEVEL: &str =
    "Too loud, so the test sound stopped. Turn your volume well down, then press Start again.";

/// The instruction in the page's largest words, then its time, each in a slot whose
/// height depends on the width alone.
pub(crate) fn draw_guide(ui: &mut egui::Ui, tokens: &Tokens, g: &Guide, longest: &str) {
    let w = ui.available_width();
    let style = egui::TextStyle::Heading;
    let font = style.resolve(ui.style());
    let lay = |text: &str, rows: usize| {
        let mut job = egui::text::LayoutJob::simple(text.to_string(), font.clone(), tokens.text, w);
        job.wrap.max_rows = rows;
        ui.painter().layout_job(job)
    };
    // The longest wording's lines, or more for a longer one (an error's next step):
    // never cut short.
    let rows = lay(longest, usize::MAX)
        .rows
        .len()
        .max(lay(&g.step, usize::MAX).rows.len())
        .max(1);
    let galley = lay(&g.step, rows);
    let h = rows as f32 * ui.text_style_height(&style);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::hover());
    ui.painter().galley(rect.min, galley, tokens.text);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, g.step.clone()));
    let time = heading_style();
    let font = time.resolve(ui.style());
    let lay = |text: &str| {
        let job =
            egui::text::LayoutJob::simple(text.to_string(), font.clone(), tokens.accent_text, w);
        ui.painter().layout_job(job)
    };
    let rows = lay(LONGEST_TIME).rows.len().max(lay(LATE).rows.len());
    let galley = lay(&g.time);
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(w, rows as f32 * ui.text_style_height(&time)),
        egui::Sense::hover(),
    );
    ui.painter().galley(rect.min, galley, tokens.accent_text);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, g.time.clone()));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn estimate_covers_recorded_spots() {
        let mut h = egui_kittest::Harness::builder()
            .build_eframe(|cc| FlatfieldApp::new(cc, crate::synthetic_laptop_backend(), true));
        let a = h.state_mut();
        let sweep = a.sweep_s();
        let pass = a.pass_s();
        assert_eq!(a.spot_estimate_s(), 5.0 * pass + 10.0 * sweep);
        for (spot, counts) in [[4, 5, 5], [6, 5, 7], [2, 6, 8]].into_iter().enumerate() {
            assert_eq!(Some(expected_passes(spot)), counts.into_iter().max());
            a.current_spot = spot;
            let time = about_roughly(a.spot_estimate_s(), "at this spot");
            println!("{counts:?}: {time}");
            assert_eq!(
                time,
                [
                    "About 4 minutes at this spot",
                    "About 3.5 minutes at this spot",
                    "About 4 minutes at this spot"
                ][spot]
            );
            a.safe_ceiling = Some(vec![]);
        }
    }
}
