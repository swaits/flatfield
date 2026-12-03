//! Real-device check of the SIGKILL the owner hit (2026-12-03): started
//! from a shell whose `RLIMIT_RTPRIO` is 0, PipeWire's client library asks
//! rtkit to make its data thread realtime and first drops the process's
//! `RLIMIT_RTTIME` to 0/0, so the kernel SIGKILLs the process the first time
//! a scheduler tick lands on that thread. Silent: plays digital zeros.
//!
//! Run through `systemd-run --user --pipe --wait -p LimitCORE=0
//! -p LimitRTTIME=infinity <test-binary> --ignored --test-threads=1`.

use flatfield_audio::{Backend, CpalBackend, PlayRecordRequest};
use std::process::Command;

const CHILD: &str = "FLATFIELD_RTKIT_CHILD";

/// The soft and hard `RLIMIT_RTTIME` of this process, as `/proc` prints them.
fn rttime() -> (String, String) {
    let limits = std::fs::read_to_string("/proc/self/limits").unwrap();
    let line = limits
        .lines()
        .find(|l| l.starts_with("Max realtime timeout"))
        .unwrap();
    let f: Vec<&str> = line.split_whitespace().collect();
    (f[3].to_string(), f[4].to_string())
}

/// Two seconds of silent play-and-record through our own backend.
fn silent_round() {
    let be = CpalBackend::new();
    let devs = be.devices().unwrap();
    let mic = devs
        .iter()
        .find(|d| d.is_input && d.name.contains("UMIK-2"))
        .or_else(|| devs.iter().find(|d| d.is_input))
        .expect("a hardware source listed")
        .name
        .clone();
    let spk = devs
        .iter()
        .find(|d| d.is_output)
        .expect("a hardware sink listed")
        .name
        .clone();
    let mut req = PlayRecordRequest::new(vec![0.0; 96_000], 48_000);
    req.tail_samples = 24_000;
    be.play_record(&spk, &mic, req).unwrap();
}

#[test]
#[ignore = "needs PipeWire and rtkit"]
fn silent_streams_survive_rtkit_realtime() {
    if std::env::var_os(CHILD).is_some() {
        for _ in 0..3 {
            silent_round();
        }
        let (soft, hard) = rttime();
        println!("child RLIMIT_RTTIME soft={soft} hard={hard}");
        assert!(
            soft != "0" && hard != "0",
            "RLIMIT_RTTIME was dropped to {soft}/{hard}: any realtime thread is SIGKILLed"
        );
        println!("child ok");
        return;
    }
    let (soft, hard) = rttime();
    assert!(
        soft != "0" && hard != "0",
        "this shell's RLIMIT_RTTIME is {soft}/{hard}; run via systemd-run -p LimitRTTIME=infinity"
    );
    // The owner's terminal: no realtime rights of its own, so PipeWire goes
    // through rtkit.
    let out = Command::new("prlimit")
        .args(["--rtprio=0:0", "--"])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "silent_streams_survive_rtkit_realtime",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .output()
        .expect("prlimit runs");
    let text = String::from_utf8_lossy(&out.stdout);
    println!("{text}{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "child ended with {}", out.status);
    assert!(text.contains("child ok"), "child did not finish");
}
