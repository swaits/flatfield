//! Support file export, bounded state logging, and local crash records.

use crate::app::FlatfieldApp;
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{LazyLock, Mutex, Once};

const MAX_LOG_BYTES: u64 = 128 * 1024;
pub(crate) type SupportSaveFuture = Pin<Box<dyn Future<Output = std::io::Result<()>>>>;

#[derive(Default)]
struct LogState {
    dir: Option<PathBuf>,
    steps: VecDeque<String>,
    errors: VecDeque<String>,
    serials: Vec<String>,
}

static STATE: LazyLock<Mutex<LogState>> = LazyLock::new(|| Mutex::new(LogState::default()));
static HOOK: Once = Once::new();

pub(crate) fn default_state_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".local/state"))
        })
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })?;
    Some(base.join("flatfield"))
}

pub(crate) fn set_log_state_dir(dir: Option<PathBuf>) {
    if let Ok(mut g) = STATE.lock() {
        g.dir = dir;
    }
}

pub(crate) fn note_serial(serial: &str) {
    let s = serial.trim();
    if s.len() >= 4
        && let Ok(mut g) = STATE.lock()
        && !g.serials.iter().any(|x| x == s)
    {
        g.serials.push(s.to_string());
    }
}

pub(crate) fn record_step(step: impl AsRef<str>) {
    push_entry(true, step.as_ref());
}

pub(crate) fn record_error(err: &str) {
    push_entry(false, err);
}

fn push_entry(is_step: bool, raw: &str) {
    let Ok(mut g) = STATE.lock() else { return };
    let clean = sanitize_with(raw, &g.serials);
    let (q, cap, tag) = if is_step {
        (&mut g.steps, 20usize, "STEP")
    } else {
        (&mut g.errors, 10usize, "ERROR")
    };
    if q.len() >= cap {
        q.pop_front();
    }
    q.push_back(clean.clone());
    if let Some(dir) = &g.dir {
        let _ = append_bounded_log(dir, &format!("[{tag}] {clean}\n"));
    }
}

pub(crate) fn append_bounded_log(dir: &Path, line: &str) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let log = dir.join("flatfield.log");
    if log.metadata().is_ok_and(|m| m.len() >= MAX_LOG_BYTES) {
        let _ = fs::rename(&log, dir.join("flatfield.log.old"));
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)?
        .write_all(line.as_bytes())
}

pub(crate) fn sanitize_with(raw: &str, serials: &[String]) -> String {
    let mut out = raw.to_string();
    for s in serials {
        out = out.replace(s, "[removed]");
    }
    for (var, tag) in [
        ("HOME", "~"),
        ("USERPROFILE", "~"),
        ("USER", "[user]"),
        ("USERNAME", "[user]"),
        ("LOGNAME", "[user]"),
    ] {
        if let Ok(v) = std::env::var(var)
            && !v.is_empty()
        {
            out = out.replace(&v, tag);
        }
    }
    for prefix in ["/home/", "/Users/", "C:\\Users\\"] {
        while let Some(pos) = out.find(prefix) {
            let start = pos + prefix.len();
            let end = out[start..]
                .find(['/', '\\', ' ', '\n', ':', '"'])
                .map_or(out.len(), |i| start + i);
            if end == start || &out[start..end] == "[user]" {
                break;
            }
            out.replace_range(start..end, "[user]");
        }
    }
    let (bytes, mut clean, mut i) = (out.as_bytes(), String::with_capacity(out.len()), 0);
    while i < bytes.len() {
        let n = bytes[i + usize::from(bytes[i] == b'#')..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if (bytes[i] == b'#' && n >= 3)
            || (bytes[i].is_ascii_digit()
                && n >= 7
                && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
                && (i + n == bytes.len() || !bytes[i + n].is_ascii_alphanumeric()))
        {
            clean.push_str(if bytes[i] == b'#' {
                "#[removed]"
            } else {
                "[removed]"
            });
            i += n + usize::from(bytes[i] == b'#');
            continue;
        }
        let ch = out[i..].chars().next().unwrap();
        clean.push(ch);
        i += ch.len_utf8();
    }
    clean
}

/// Write a sanitized crash record into `$XDG_STATE_HOME/flatfield/last-crash.txt` on panic.
pub fn install_crash_hook() {
    HOOK.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let dir = STATE
                .lock()
                .ok()
                .and_then(|g| g.dir.clone())
                .or_else(default_state_dir);
            if let Some(dir) = dir {
                let (steps, errors, serials) = STATE
                    .lock()
                    .map(|g| (g.steps.clone(), g.errors.clone(), g.serials.clone()))
                    .unwrap_or_default();
                let mut text = format!(
                    "Flatfield {}\n{info}\nLast steps:\n",
                    env!("CARGO_PKG_VERSION")
                );
                for s in steps {
                    text.push_str(&format!("  - {s}\n"));
                }
                for e in errors {
                    text.push_str(&format!("  - error: {e}\n"));
                }
                let _ = fs::create_dir_all(&dir);
                let _ = fs::write(dir.join("last-crash.txt"), sanitize_with(&text, &serials));
            }
            prev(info);
        }));
    });
}

pub(crate) fn read_last_crash(dir: Option<&Path>) -> Option<String> {
    let raw = fs::read_to_string(dir?.join("last-crash.txt")).ok()?;
    let serials = STATE.lock().map(|g| g.serials.clone()).unwrap_or_default();
    Some(sanitize_with(&raw, &serials))
}

impl FlatfieldApp {
    /// Update `$XDG_STATE_HOME/flatfield` state directory (tests override to stay isolated).
    pub fn set_state_dir(&mut self, dir: Option<PathBuf>) {
        self.state_dir = dir.clone();
        set_log_state_dir(dir);
        self.last_crash = read_last_crash(self.state_dir.as_deref());
    }

    /// Plain-text support report (no audio, no serial numbers, no user home/name).
    #[must_use]
    pub fn support_report(&self) -> String {
        let mut serials = STATE.lock().map(|g| g.serials.clone()).unwrap_or_default();
        if let Some(cal) = self.connected.mic_calibration()
            && let Some(s) = cal.cal.serial.as_deref()
        {
            serials.push(s.to_string());
        }
        let mut lines = vec![
            format!("Flatfield {}", env!("CARGO_PKG_VERSION")),
            format!(
                "System: {} ({})",
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
            format!("Screen: {}", self.screen.label()),
            "Devices:".to_string(),
        ];
        for d in &self.devices {
            lines.push(format!(
                "  - {} ({} ch)",
                d.plain_name(d.is_input && !d.is_output),
                d.max_channels
            ));
        }
        if let Ok(g) = STATE.lock() {
            lines.extend(
                ["Last steps:".into()]
                    .into_iter()
                    .chain(g.steps.iter().map(|s| format!("  - {s}"))),
            );
            lines.extend(
                ["Last errors:".into()]
                    .into_iter()
                    .chain(g.errors.iter().map(|e| format!("  - {e}"))),
            );
        }
        if let Some(crash) = &self.last_crash {
            lines.push(format!("Last crash:\n{crash}"));
        }
        sanitize_with(&lines.join("\n"), &serials)
    }

    /// Write the support report to an explicit path.
    pub fn save_support_file_to(&self, path: impl AsRef<Path>) -> std::io::Result<()> {
        fs::write(path, format!("{}\n", self.support_report()))
    }

    pub(crate) fn begin_save_support_file(&mut self, ctx: &egui::Context) {
        if self.pending_support_save.is_some() {
            return;
        }
        let body = format!("{}\n", self.support_report());
        self.pending_support_save = Some(Box::pin(async move {
            if let Some(h) = rfd::AsyncFileDialog::new()
                .set_file_name("flatfield-support.txt")
                .save_file()
                .await
            {
                h.write(body.as_bytes()).await?;
            }
            Ok(())
        }));
        ctx.request_repaint();
    }
}
