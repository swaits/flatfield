//! Real audio engines shared by the EQ and convolver export tests.

mod engine;

use std::path::{Path, PathBuf};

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
