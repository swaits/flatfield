//! The default export name and session filename carry the clock on the person's wall,
//! not UTC. Start a fresh process for each zone so the C runtime sees TZ at startup.

use flatfield_app::app::session_filename_at;
use flatfield_app::export_step::{local_date_ymd, local_timestamp_hm};
use flatfield_session::ScenarioKind;

#[test]
fn export_date_is_the_local_date_not_utc() {
    match std::env::var("FLATFIELD_TEST_ZONE").as_deref() {
        Ok("XXX-14") => east(),
        Ok("MST7") => west(),
        _ => {
            for zone in ["XXX-14", "MST7"] {
                let status = std::process::Command::new(std::env::current_exe().unwrap())
                    .env("TZ", zone)
                    .env("FLATFIELD_TEST_ZONE", zone)
                    .status()
                    .unwrap();
                assert!(status.success(), "{zone}");
            }
        }
    }
}

fn east() {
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
}

fn west() {
    // 2026-12-08 21:41:05 UTC is 2026-12-08 14:41 in UTC-7.
    assert_eq!(local_timestamp_hm(1_796_766_065), "2026-12-08 14-41");
    assert_eq!(
        session_filename_at(1_796_766_065, ScenarioKind::Laptop),
        "2026-12-08 14-41 Laptop.flatfield"
    );
}
