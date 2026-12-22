//! Real audio engines shared by the EQ and convolver export tests.

mod engine;

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

fn which(program: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(program))
        .find(|path| path.is_file())
}

fn installed(test: &str, programs: &[&str]) -> bool {
    let missing: Vec<_> = programs
        .iter()
        .copied()
        .filter(|p| which(p).is_none())
        .collect();
    if missing.is_empty() {
        return true;
    }
    engine::skip(format_args!(
        "{test}: not installed: {}",
        missing.join(", ")
    ));
    false
}

pub fn pipewire(test: &str) -> bool {
    installed(test, &["pipewire", "wireplumber", "pw-cat", "pw-link"])
}

pub fn easyeffects(test: &str) -> bool {
    if !pipewire(test) || !installed(test, &["easyeffects", "dbus-run-session"]) {
        return false;
    }
    if !Path::new("/usr/lib/lv2/lsp-plugins.lv2").exists() {
        engine::skip(format_args!(
            "{test}: LSP plugins (lsp-plugins-lv2) not installed"
        ));
        return false;
    }
    true
}

/// Quit a private EasyEffects through its process handle (`host` is the
/// `dbus-run-session` child that holds it) and wait up to 20 s for it to go, so it saves
/// its settings on the way out. `quit` is its `-q` command in the private environment.
/// `-q` is sent only while `host` still runs: with no instance to talk to, `-q` starts a
/// new one, and that one crashes in EasyEffects 8.3.3 (`GlobalShortcuts`, QDBusObjectPath
/// from a null reply). So calling this again after the instance is gone does nothing.
/// `false` when it was still running after 20 s (the caller's cleanup then kills it).
pub fn stop_easyeffects(host: &mut Child, mut quit: Command) -> bool {
    if host.try_wait().is_ok_and(|s| s.is_none()) {
        let _ = quit.arg("-q").output();
    }
    let t = Instant::now();
    while host.try_wait().is_ok_and(|s| s.is_none()) {
        if t.elapsed() > Duration::from_secs(20) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    true
}

pub fn camilladsp(test: &str) -> Option<PathBuf> {
    let bin = std::env::var_os("CAMILLADSP_BIN")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| which("camilladsp"));
    if bin.is_none() {
        engine::skip(format_args!(
            "{test}: put CamillaDSP v4 in PATH or set CAMILLADSP_BIN"
        ));
    }
    bin
}
