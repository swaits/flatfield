//! The default export name carries the date on the person's clock, not the UTC date.
//! Its own test binary, so setting `TZ` can't race with other tests.

use flatfield_app::export_step::local_date_ymd;

#[cfg(unix)]
#[test]
fn export_date_is_the_local_date_not_utc() {
    // A POSIX zone 14 hours ahead of UTC (needs no time zone database).
    // SAFETY: this is the only test in this binary, so no other thread reads the
    // environment while it changes.
    unsafe { std::env::set_var("TZ", "XXX-14") };
    // 2026-12-02 23:30 UTC is already 3 December there.
    assert_eq!(local_date_ymd(1_796_254_200), "2026-12-03");
    // 2026-12-02 05:00 UTC is still 2 December.
    assert_eq!(local_date_ymd(1_796_187_600), "2026-12-02");
}
