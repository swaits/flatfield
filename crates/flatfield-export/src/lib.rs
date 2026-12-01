//! Flatfield export: constraint profiles and serializers for every export target
//! (SPEC section 8).

/// Crate name, used as a trivial smoke value.
pub const NAME: &str = "flatfield-export";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_is_set() {
        assert_eq!(NAME, "flatfield-export");
    }
}
