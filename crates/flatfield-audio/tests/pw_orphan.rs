//! No helper process may outlive Flatfield, however Flatfield ends. After a
//! SIGKILL nothing is dropped: on 2026-12-03 the heartbeat `pw-cli` was left
//! behind and spun at 92 % CPU for 2 h 46 min.
//!
//! Each test starts this test binary again as a stand-in for the app, lets
//! it start helpers the way the app does, SIGKILLs it and requires every
//! helper to be gone. Nothing is played or changed.

#![cfg(target_os = "linux")]

use flatfield_audio::pipewire::{Change, GraphMonitor, XrunWatch, live_pinger, run_with_timeout};
use std::io::{BufRead as _, BufReader};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Set in the stand-in's environment.
const STAND_IN: &str = "FLATFIELD_ORPHAN_STAND_IN";
/// The stand-in's line once its helpers are started.
const STARTED: &str = "HELPERS STARTED";
/// Longer than the test needs; the stand-in ends by itself after this.
const LINGER: Duration = Duration::from_secs(30);
/// How long a helper may take to die after the stand-in. The kernel signals it
/// at once, but it only ends once it is scheduled: under `just check` it runs on
/// idle CPU time (SCHED_IDLE), where on a loaded machine that took over 2 s. A
/// helper that is never signalled outlives this window (its `sleep` is 60 s).
const GONE_WITHIN: Duration = Duration::from_secs(10);
/// How long a required helper may take to be running before the kill (same load).
const STARTED_WITHIN: Duration = Duration::from_secs(10);
/// How often to look again.
const POLL: Duration = Duration::from_millis(50);

/// One process as `/proc/<pid>/stat` shows it.
#[derive(Debug)]
struct Proc {
    pid: u32,
    name: String,
    state: char,
    parent: u32,
    /// Start time: tells this process from a later one with the same id.
    start: u64,
}

fn proc(pid: u32) -> Option<Proc> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (head, tail) = s.rsplit_once(')')?;
    let f: Vec<&str> = tail.split_whitespace().collect();
    Some(Proc {
        pid,
        name: head.split_once('(')?.1.to_string(),
        state: f.first()?.chars().next()?,
        parent: f.get(1)?.parse().ok()?,
        start: f.get(19)?.parse().ok()?,
    })
}

/// The live (not zombie) children of `parent`.
fn children(parent: u32) -> Vec<Proc> {
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .filter_map(proc)
        .filter(|p| p.parent == parent && p.state != 'Z')
        .collect()
}

/// `p` has not ended (a zombie has).
fn running(p: &Proc) -> bool {
    proc(p.pid).is_some_and(|now| now.start == p.start && now.state != 'Z')
}

/// Start `test` of this binary as the stand-in, wait until its helpers run,
/// SIGKILL it and require them gone. `required` must be among them;
/// otherwise the reason is printed and nothing is judged.
fn kill_and_check(test: &str, required: &[&str]) {
    let mut app = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(STAND_IN, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let started = BufReader::new(app.stdout.take().unwrap())
        .lines()
        .map_while(Result::ok)
        .any(|l| l.contains(STARTED));
    // Let the helpers load and connect, as in a running app.
    std::thread::sleep(Duration::from_secs(1));
    // On a loaded machine a required helper may not be running yet: a kill
    // before `setpriv` has run would judge a half-started helper.
    let waiting = Instant::now();
    let mut helpers = children(app.id());
    while !required
        .iter()
        .all(|r| helpers.iter().any(|p| p.name == *r))
        && waiting.elapsed() < STARTED_WITHIN
    {
        std::thread::sleep(POLL);
        helpers = children(app.id());
    }
    // SIGKILL, by handle: nothing in the stand-in gets to clean up.
    app.kill().unwrap();
    app.wait().unwrap();
    let killed = Instant::now();
    while helpers.iter().any(running) && killed.elapsed() < GONE_WITHIN {
        std::thread::sleep(POLL);
    }
    let left: Vec<&Proc> = helpers.iter().filter(|p| running(p)).collect();
    for p in &left {
        // Only processes this test caused to be started, by exact id.
        let _ = Command::new("kill")
            .args(["-s", "KILL", "--", &p.pid.to_string()])
            .status();
    }
    assert!(started, "the stand-in never started its helpers");
    let seen: Vec<&str> = helpers.iter().map(|p| p.name.as_str()).collect();
    println!("helpers running when the stand-in was killed: {seen:?}");
    assert!(
        left.is_empty(),
        "still running {GONE_WITHIN:?} after Flatfield was killed: {left:#?}"
    );
    if let Some(missing) = required.iter().find(|r| !seen.contains(r)) {
        println!("SKIPPED: {missing} did not stay running here (no PipeWire server?)");
    }
}

/// A tool run with a time limit (`pw-dump`, `pw-cli set-param`) dies too if
/// Flatfield is killed while waiting for it. Needs no sound server.
#[test]
fn timed_tool_run_dies_with_flatfield() {
    if std::env::var_os(STAND_IN).is_some() {
        let tool = std::thread::spawn(|| run_with_timeout("sleep", &["60"], LINGER));
        std::thread::sleep(Duration::from_millis(200));
        println!("{STARTED}");
        let _ = tool.join();
        return;
    }
    kill_and_check("timed_tool_run_dies_with_flatfield", &["sleep"]);
}

/// The long-lived helpers of a run: the heartbeat `pw-cli`,
/// `pw-dump --monitor` and `pw-top`.
#[test]
fn pipewire_helpers_die_with_flatfield() {
    if std::env::var_os(STAND_IN).is_some() {
        let mut heartbeat = live_pinger();
        heartbeat().unwrap();
        let _monitor = GraphMonitor::spawn(std::process::id(), &[]);
        let _xruns = XrunWatch::spawn();
        println!("{STARTED}");
        std::thread::sleep(LINGER);
        return;
    }
    if let Err(e) = Command::new("pw-cli").arg("--version").output() {
        println!("SKIPPED: pw-cli is not installed ({e})");
        return;
    }
    kill_and_check("pipewire_helpers_die_with_flatfield", &["pw-cli"]);
}

/// Helpers are killed when the thread that spawned them ends, so check the
/// app's own arrangement: monitor and dropout watch started on the
/// controller thread, heartbeat started and heard on the watcher thread.
#[test]
fn helpers_keep_working_across_the_app_threads() {
    let mut monitor = GraphMonitor::spawn(std::process::id(), &[]);
    let xruns = XrunWatch::spawn();
    let judged = std::thread::scope(|s| {
        let watcher = s.spawn(move || {
            let wait = Duration::from_secs(30);
            // Other clients' echoes may arrive before the first list ends.
            let t = Instant::now();
            loop {
                match monitor.next(Duration::from_millis(100)) {
                    Some(Change::Ready) => break,
                    Some(Change::Ended(why)) => {
                        println!("SKIPPED: no PipeWire graph to monitor here ({why})");
                        return false;
                    }
                    _ => assert!(t.elapsed() < wait, "no first list from pw-dump"),
                }
            }
            let id = monitor.ping().unwrap().expect("a live pinger");
            let heartbeat = proc(id).expect("the heartbeat runs");
            let t = Instant::now();
            loop {
                match monitor.next(Duration::from_millis(100)) {
                    Some(Change::Echo(p)) if p == id => break,
                    Some(Change::Ended(why)) => panic!("monitor ended: {why}"),
                    _ => assert!(t.elapsed() < wait, "no heartbeat echo"),
                }
            }
            // pw-top prints once a second: still alive after two tables.
            std::thread::sleep(Duration::from_millis(2200));
            assert!(running(&heartbeat), "the heartbeat ended early");
            true
        });
        watcher.join().unwrap()
    });
    if judged {
        assert_eq!(xruns.spoiled(), None, "pw-top ended early");
    }
}
