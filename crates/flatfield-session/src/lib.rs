//! Flatfield session: the session model and the `.flatfield` file format (SPEC section 5.5).

/// Crate name, used as a trivial smoke value.
pub const NAME: &str = "flatfield-session";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_set() {
        assert_eq!(NAME, "flatfield-session");
    }
}
