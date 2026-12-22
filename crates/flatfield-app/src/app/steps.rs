//! The guided steps: which are open and done, and what the bottom bar's button does.

use crate::app::*;

impl FlatfieldApp {
    /// Measuring is finished with nothing playing, every spot measured and no
    /// close-mic sweep still asked for.
    pub(crate) fn is_measured(&self) -> bool {
        self.has_active_session
            && !self.is_measuring()
            && ((self.opened_from_disk && !self.from_work_dir)
                || (self.spots.iter().all(Option::is_some) && self.close_mic_next().is_none()))
    }

    /// Whether a step in the left rail is unlocked and clickable.
    #[must_use]
    pub fn step_unlocked(&self, s: Screen) -> bool {
        if s == Screen::Home {
            return true;
        }
        if !self.has_active_session {
            return false;
        }
        match s {
            Screen::Home => true,
            Screen::Scenario => true,
            Screen::Connect => self.opened_from_disk || self.scenario_confirmed,
            Screen::Level => {
                self.opened_from_disk
                    || (self.connect_confirmed
                        && self.connected.ready_for_level().is_ok()
                        && self.stereo_output_problem().is_none())
            }
            Screen::Measure => {
                self.opened_from_disk
                    || (self.level_confirmed
                        && self.connected.ready_to_measure().is_ok()
                        && self.stereo_output_problem().is_none())
            }
            Screen::Review => (self.opened_from_disk && !self.from_work_dir) || self.is_measured(),
            Screen::Export => {
                self.export_unlocked
                    || (self.opened_from_disk && !self.from_work_dir)
                    || (self.is_measured() && self.review.solved().is_some())
            }
        }
    }

    /// Whether a step shows its rail checkmark: only once it is finished.
    #[must_use]
    pub fn step_ticked(&self, s: Screen) -> bool {
        if !self.has_active_session {
            return false;
        }
        // Review works from the first spot on, but is never ticked before measuring finishes.
        let measured = self.is_measured();
        // A session opened from disk already went through the measurement
        // steps (SPEC §4); a resumed unfinished one still has to finish
        // Measure before it counts as done.
        if self.opened_from_disk {
            return match s {
                Screen::Home => false,
                Screen::Review => measured && self.review.solved().is_some(),
                Screen::Export => self.export.has_saved(),
                Screen::Measure => measured,
                Screen::Scenario | Screen::Connect | Screen::Level => true,
            };
        }
        match s {
            Screen::Home => false,
            Screen::Scenario => self.scenario_confirmed,
            Screen::Connect => {
                self.connect_confirmed
                    && self.connected.ready_for_level().is_ok()
                    && self.stereo_output_problem().is_none()
                    && (self.connected.calibration().is_some() || !self.selected_input_is_umik())
            }
            Screen::Level => self.level_confirmed && self.connected.has_valid_level(),
            Screen::Measure => measured,
            Screen::Review => measured && self.review.solved().is_some(),
            Screen::Export => self.export.has_saved(),
        }
    }

    /// Measure's next sweep has to wait (a saved session opened again has no checked
    /// volume, maybe no microphone): what to do first, and the page to do it on.
    pub(crate) fn before_sweep(&self) -> Option<(String, Screen)> {
        let wants_sweep = self.spots[self.current_spot].is_none()
            || (self.next_unmeasured().is_none() && self.close_mic_next().is_some());
        if self.is_measuring() || self.error_message.is_some() || !wants_sweep {
            return None;
        }
        match self.connected.ready_to_measure().err()? {
            NotReady::LevelNotChecked => Some((
                "Set the volume before measuring. Press Go to Level".to_string(),
                Screen::Level,
            )),
            other => Some((other.plain_message(), Screen::Connect)),
        }
    }

    /// The bottom bar's primary button: label, enabled, action.
    pub(crate) fn primary(&self, narrow: bool) -> Option<(String, bool, Action)> {
        let next = |s: Screen| format!("Next: {}", s.label());
        match self.screen {
            // Home's one primary action is its own "New measurement" button.
            Screen::Home => None,
            Screen::Scenario => Some((
                next(Screen::Connect),
                // A saved measurement is never made to answer just to look around.
                self.opened_from_disk || !self.needs_sub_answer(),
                Action::Advance(Screen::Connect),
            )),
            Screen::Connect => Some((
                next(Screen::Level),
                self.connected.ready_for_level().is_ok()
                    && self.stereo_output_problem().is_none()
                    && !self.mic_problem().is_some_and(|(refused, _)| refused),
                Action::Advance(Screen::Level),
            )),
            Screen::Level => Some((
                next(Screen::Measure),
                self.can_continue_from_level(),
                Action::LevelNext,
            )),
            Screen::Measure => {
                if self.is_measuring() {
                    return Some(("Measuring…".to_string(), false, Action::MeasureSpot));
                }
                if let Some((_, page)) = self.before_sweep() {
                    return Some((format!("Go to {}", page.label()), true, Action::Go(page)));
                }
                let can_sweep = self.connected.ready_to_measure().is_ok()
                    && self.stereo_output_problem().is_none();
                if self.spots[self.current_spot].is_none() {
                    let ok = can_sweep && !self.needs_sub_answer();
                    return Some((
                        format!("Measure spot {}", self.current_spot + 1),
                        ok,
                        Action::MeasureSpot,
                    ));
                }
                Some(match (self.next_unmeasured(), self.close_mic_next()) {
                    (Some(i), _) => ("Next spot".to_string(), true, Action::GoSpot(i)),
                    (None, Some(label)) => (
                        crate::views::measure::guide::close_action(&label, narrow),
                        can_sweep,
                        Action::CloseMic,
                    ),
                    (None, None) => (next(Screen::Review), true, Action::Go(Screen::Review)),
                })
            }
            Screen::Review => Some((
                next(Screen::Export),
                self.measured_spots() > 0 && self.step_unlocked(Screen::Export),
                Action::Advance(Screen::Export),
            )),
            Screen::Export => self
                .export
                .has_saved()
                .then(|| ("Done".to_string(), true, Action::Go(Screen::Home))),
        }
    }

    pub(crate) fn run_action(&mut self, a: Action, ctx: &egui::Context) {
        match a {
            Action::Go(s) => self.set_screen(s),
            Action::Advance(s) => self.advance_screen(s),
            Action::LevelNext => self.continue_to_measure(),
            Action::MeasureSpot => self.start_spot(ctx),
            Action::GoSpot(i) => self.go_spot(i),
            Action::ShowSpot(i) => {
                self.set_screen(Screen::Measure);
                self.go_spot(i);
            }
            Action::RemeasureSpot(i) => {
                self.go_spot(i);
                self.start_spot(ctx);
            }
            Action::CloseMic => self.start_close_mic(ctx),
        }
        // The bar and rail were drawn before this click: draw the frame again
        // so everything shows the new state in this same frame.
        ctx.request_discard("bottom bar action");
    }

    /// Switch screens. Ignored while a spot is being measured, while opening a session,
    /// or when `screen` is still locked; stops the level test sound if it is playing.
    pub fn set_screen(&mut self, screen: Screen) {
        if self.is_measuring()
            || self.is_opening()
            || screen == self.screen
            || !self.step_unlocked(screen)
        {
            return;
        }
        if self.screen == Screen::Review {
            self.listen.stop();
            self.listen.error = None;
            if self.autosave.is_some() && self.is_measured() {
                self.start_packing();
            } else if self.autosave.is_some() {
                self.sync_decisions_to_autosave();
            } else {
                self.pack_changed_decisions();
            }
        }
        if self.screen == Screen::Export {
            self.export.leave();
        }
        if let Some(active) = &self.active_level {
            active.stop.stop();
        }
        if screen == Screen::Home {
            self.refresh_recents();
        }
        // A page's messages are about that page: they go when the person leaves it (a
        // vanished device's message stays while its cause does).
        if !self.disconnect_error && self.retry != Some(Retry::Devices) {
            self.error_message = None;
            self.retry = None;
        }
        self.level_note = None;
        crate::session_io::support::record_step(format!("Screen -> {}", screen.label()));
        self.screen = screen;
    }

    /// Advance forward via the bottom bar's primary button, confirming the current step
    /// and unlocking the next step in order.
    pub(crate) fn advance_screen(&mut self, next: Screen) {
        if self.is_measuring() || self.is_opening() || !self.has_active_session {
            return;
        }
        match (self.screen, next) {
            (Screen::Scenario, Screen::Connect) => {
                self.scenario_confirmed = true;
            }
            (Screen::Connect, Screen::Level) => {
                self.connect_confirmed = true;
            }
            (Screen::Review, Screen::Export) => {
                self.export_unlocked = true;
            }
            _ => {}
        }
        self.set_screen(next);
    }
}

/// What a bottom-bar button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Go(Screen),
    Advance(Screen),
    LevelNext,
    MeasureSpot,
    GoSpot(usize),
    /// Open Measure at a spot (offered from Review and Export).
    ShowSpot(usize),
    /// Measure a spot (again).
    RemeasureSpot(usize),
    /// The close-mic bass sweep of the next speaker without one.
    CloseMic,
}
