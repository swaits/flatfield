//! Flatfield GUI library: theme, icons, response plotting, and `FlatfieldApp`.

pub mod app;
pub mod export_step;
pub mod icons;
pub mod measure_loop;
pub mod plot;
pub mod review;
pub mod spot_diagram;
mod spots;
pub mod theme;

pub use app::{DEFAULT_COUNTDOWN_S, FlatfieldApp, NOT_BUILT, Scenario, Screen, level_request};
pub use export_step::{ExportState, SavedProfileResult, SavedProfileSuccess};
pub use flatfield_cal::CalStore;
pub use flatfield_session::RecentSessions;
pub use review::{ChannelModeChoice, Decisions, ReviewState, SolvedReview, TargetPreset};
pub use spots::{Dot, SpotMeasurement, SpotStatus, max_difference_db};
pub use theme::ThemeMode;

use flatfield_audio::{Backend, FakeBackend};
use flatfield_dsp::sim::SimSystem;
use std::sync::Arc;

/// Construct a [`FakeBackend`] modelling a realistic laptop speaker + room + mic
/// chain for hardware-free testing and `--fake-audio` runs (`flatfield_dsp::sim`).
#[must_use]
pub fn synthetic_laptop_backend() -> Arc<dyn Backend> {
    Arc::new(FakeBackend::with_closure(|played| {
        let mut sys = SimSystem::laptop(48_000.0);
        sys.drift_ppm = 25.0;
        sys.run(played, 48_000)
    }))
}
