//! Detecting the microphone orientation from a calibration file name.
//!
//! miniDSP ships two calibration files per serial, one measured at 0° (pointing at
//! the source) and one at 90° (pointing at the ceiling). They differ at high
//! frequencies, so the app has to know which one the user picked. The file name is
//! the only hint available before parsing, and it is not always conclusive.

/// Microphone orientation a calibration file was measured at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orientation {
    /// On-axis: capsule pointing at the source.
    ZeroDeg,
    /// Vertical: capsule pointing at the ceiling.
    NinetyDeg,
    /// The name gave no usable hint; ask the user.
    Unknown,
}

impl Orientation {
    /// The orientation in degrees, or `None` when it is [`Unknown`](Self::Unknown).
    #[must_use]
    pub fn degrees(self) -> Option<u16> {
        match self {
            Self::ZeroDeg => Some(0),
            Self::NinetyDeg => Some(90),
            Self::Unknown => None,
        }
    }
}

/// Guesses the orientation from a calibration file name or path.
///
/// A name with the whole number `90` (as in `7103946_90deg.txt`) is 90°, one with the
/// whole number `0` (as in `cal-0deg.txt`) is 0°, anything else is
/// [`Orientation::Unknown`]. Digits inside a longer number, such as a serial, never
/// count. Only the last path component is inspected, so a `90` in a directory name
/// cannot decide it.
#[must_use]
pub fn orientation_hint(filename: &str) -> Orientation {
    let name = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    let has_number = |n: &str| name.split(|c: char| !c.is_ascii_digit()).any(|d| d == n);
    if has_number("90") {
        Orientation::NinetyDeg
    } else if has_number("0") {
        Orientation::ZeroDeg
    } else {
        Orientation::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ninety_degree_files_are_detected() {
        assert_eq!(orientation_hint("UMIK-1-90deg.txt"), Orientation::NinetyDeg);
        assert_eq!(
            orientation_hint("cal_90_7103946.txt"),
            Orientation::NinetyDeg
        );
        assert_eq!(
            orientation_hint("7000900_90deg.txt"),
            Orientation::NinetyDeg
        );
        assert_eq!(Orientation::NinetyDeg.degrees(), Some(90));
    }

    #[test]
    fn zero_degree_files_are_detected() {
        assert_eq!(orientation_hint("UMIK-1-0deg.txt"), Orientation::ZeroDeg);
        assert_eq!(orientation_hint("cal-0-deg.txt"), Orientation::ZeroDeg);
        assert_eq!(Orientation::ZeroDeg.degrees(), Some(0));
    }

    #[test]
    fn digits_inside_a_serial_never_decide_it() {
        assert_eq!(orientation_hint("7000900.txt"), Orientation::Unknown);
        assert_eq!(orientation_hint("7000900_0deg.txt"), Orientation::ZeroDeg);
    }

    #[test]
    fn unclear_names_are_unknown() {
        assert_eq!(orientation_hint("UMIK-1.txt"), Orientation::Unknown);
        assert_eq!(orientation_hint("umik-1-cal.txt"), Orientation::Unknown);
        assert_eq!(orientation_hint(""), Orientation::Unknown);
        assert_eq!(Orientation::Unknown.degrees(), None);
    }

    #[test]
    fn only_the_file_name_is_considered() {
        assert_eq!(
            orientation_hint("/home/me/90/cal.txt"),
            Orientation::Unknown
        );
        assert_eq!(
            orientation_hint("C:\\cals\\90\\UMIK-1-0deg.txt"),
            Orientation::ZeroDeg
        );
        assert_eq!(
            orientation_hint("/home/me/cals/UMIK-1-90deg.txt"),
            Orientation::NinetyDeg
        );
    }
}
