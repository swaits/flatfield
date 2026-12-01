//! Flatfield cal: mic calibration file parsing.

/// Crate name, used as a trivial smoke value.
pub const NAME: &str = "flatfield-cal";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_set() {
        assert_eq!(NAME, "flatfield-cal");
    }
}
