//! Flatfield GUI library: theme, icons, response plotting, and `FlatfieldApp`.

pub mod app;
pub mod chart;
pub mod export_step;
pub mod icons;
pub mod listen;
pub mod plot;
pub mod safe_level;
mod session_io;
mod spots;
pub mod sub;
pub mod sweep_guard;
pub mod theme;
pub mod views;
mod worker;

pub use views::measure::{measure_loop, spot_diagram};
pub use views::review;

pub use app::{DEFAULT_COUNTDOWN_S, FlatfieldApp, Scenario, Screen};
pub use export_step::{ExportState, SavedProfileResult, SavedProfileSuccess};
pub use flatfield_cal::CalStore;
pub use flatfield_session::RecentSessions;
pub use review::{ChannelModeChoice, Decisions, ReviewState, SolvedReview, TargetPreset};
pub use session_io::install_crash_hook;
pub use spots::{
    CLOSE_MIC_MAX_HZ, Dot, SpeakerCurve, SpotMeasurement, SpotStatus, close_mic_agrees,
    join_close_mic, max_difference_db,
};
pub use theme::ThemeMode;
pub use views::measure::level::level_request;
pub use views::measure::run::{LOUDER_NOTE, NOT_HEARD};

use flatfield_audio::{Backend, FakeBackend};
use flatfield_dsp::sim::{Rng, SimSystem};
use std::sync::Arc;

/// The synthetic laptop's level at the mic, linear (−20 dB).
pub const SYNTH_GAIN: f64 = 0.1;

/// Construct a [`FakeBackend`] modelling a realistic laptop speaker + room + mic
/// chain for hardware-free testing and `--fake-audio` runs (`flatfield_dsp::sim`).
///
/// The room's noise is steady, at a fixed level about 60 dB under the plain sweep: it
/// does not follow the level a sweep plays at (the sim's own noise would), as in a
/// real room, where a sweep played through a quieter correction meets the same noise.
#[must_use]
pub fn synthetic_laptop_backend() -> Arc<dyn Backend> {
    let n = std::sync::atomic::AtomicU64::new(0);
    Arc::new(FakeBackend::with_closure(move |played| {
        let mut sys = SimSystem::laptop(48_000.0);
        sys.drift_ppm = 25.0;
        sys.snr_db = None;
        let mut y = sys.run(played, 48_000);
        let mut rng = Rng::new(1 + n.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        for v in &mut y {
            // At a real listening level: about 70 dB at the ear, as its Level reads,
            // so its sweeps pass the ear check (unscaled they read over 90 dB).
            *v = (*v + 3e-5 * rng.gaussian()) * SYNTH_GAIN;
        }
        y
    }))
}
