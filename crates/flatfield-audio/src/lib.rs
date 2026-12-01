//! Flatfield audio: cpal device enumeration, synchronized play/record, level ramp,
//! timing reference and drift estimation.

/// Crate name, used as a trivial smoke value.
pub const NAME: &str = "flatfield-audio";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_set() {
        assert_eq!(NAME, "flatfield-audio");
    }
}
