//! Flatfield calibration: microphone calibration files.
//!
//! Parses miniDSP UMIK-1/UMIK-2 calibration files and generic two/three-column
//! files, and evaluates the resulting correction curves. A calibration file is
//! user-supplied data, never downloaded; the parsed [`Calibration`] keeps the exact
//! original text so measurement sessions can embed a byte-identical copy
//! (see `SPEC.md` §5.3, §5.5, §11.5).

mod calibration;
mod orientation;
pub mod store;

pub use calibration::{CalError, CalPoint, Calibration, MicModel};
pub use orientation::{Orientation, orientation_hint};
pub use store::{CalStore, StoredCal};
