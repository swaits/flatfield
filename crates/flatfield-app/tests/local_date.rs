//! The default export name and session filename carry the clock on the person's wall,
//! not UTC. Its own test binary, so setting `TZ` can't race with other tests.

use flatfield_app::app::session_filename_at;
use flatfield_app::export_step::{local_date_ymd, local_timestamp_hm};
use flatfield_session::ScenarioKind;

#[cfg(unix)]
#[test]
fn export_date_is_the_local_date_not_utc() {
    // A POSIX zone 14 hours ahead of UTC (needs no time zone database).
    // SAFETY: this is the only test in this binary, so no other thread reads the
    // environment while it changes.
    unsafe { std::env::set_var("TZ", "XXX-14") };
    // 2026-12-02 23:30 UTC is already 3 December there.
    assert_eq!(local_date_ymd(1_796_254_200), "2026-12-03");
    assert_eq!(local_timestamp_hm(1_796_254_200), "2026-12-03 13-30");
    assert_eq!(
        session_filename_at(1_796_254_200, ScenarioKind::Laptop),
        "2026-12-03 13-30 Laptop.flatfield"
    );
    // 2026-12-02 05:00 UTC is still 2 December.
    assert_eq!(local_date_ymd(1_796_187_600), "2026-12-02");
    assert_eq!(local_timestamp_hm(1_796_187_600), "2026-12-02 19-00");

    // A POSIX zone 7 hours behind UTC (like MST/MDT at 14:41 local = 21:41 UTC).
    // SAFETY: single-test binary; `tzset()` refreshes glibc's cached timezone after `TZ` changes.
    unsafe {
        unsafe extern "C" {
            fn tzset();
        }
        std::env::set_var("TZ", "MST7");
        tzset();
    };
    // 2026-12-08 21:41:05 UTC is 2026-12-08 14:41 in UTC-7.
    assert_eq!(local_timestamp_hm(1_796_766_065), "2026-12-08 14-41");
    assert_eq!(
        session_filename_at(1_796_766_065, ScenarioKind::Laptop),
        "2026-12-08 14-41 Laptop.flatfield"
    );
}
