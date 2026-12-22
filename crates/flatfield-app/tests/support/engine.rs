//! Local runs may lack an engine. CI and the release gate must actually run it.

use std::io::Write as _;

pub fn skip(reason: impl std::fmt::Display) {
    if std::env::var("FLATFIELD_REQUIRE_ENGINES").as_deref() == Ok("1") {
        panic!("Required engine missing for {reason}");
    }
    // Write directly so libtest doesn't hide this diagnostic on a successful run.
    let _ = writeln!(std::io::stderr(), "SKIP {reason}");
}
