//! Recent sessions list for the Home screen (`$XDG_DATA_HOME/flatfield/recent.json`).

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::archive::work_dir_for;
use crate::model::{CaptureKind, ScenarioKind, Session, SessionError, now_utc_iso8601};

/// Maximum number of recent sessions retained in `recent.json`.
pub const MAX_RECENT_SESSIONS: usize = 50;

/// One item in the Home screen's recent sessions list.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecentEntry {
    /// Absolute path to the `.flatfield` file.
    pub path: PathBuf,
    /// Display title (defaults to file stem or scenario title).
    pub title: String,
    pub scenario: ScenarioKind,
    /// Number of spots with at least one recorded sweep capture.
    pub spots_measured: usize,
    /// ISO-8601 UTC timestamp when the session was last saved or opened.
    pub last_opened_at: String,
    /// Off the house curve when last measured, dB ([`crate::model::Manifest::error_db`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_db: Option<f64>,
}

/// Persistent store for the Home screen's recent sessions (`recent.json`).
#[derive(Clone, Debug)]
pub struct RecentSessions {
    file_path: PathBuf,
}

impl RecentSessions {
    /// Store backed by an explicit `recent.json` path (used in tests and custom roots).
    #[must_use]
    pub fn at(file_path: impl Into<PathBuf>) -> Self {
        Self {
            file_path: file_path.into(),
        }
    }

    /// Default XDG data location: `$XDG_DATA_HOME/flatfield/recent.json`, falling back to
    /// `$HOME/.local/share/flatfield/recent.json` (or `%LOCALAPPDATA%\flatfield\recent.json`).
    #[must_use]
    pub fn default_location() -> Option<Self> {
        let base = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".local").join("share"))
            })
            .or_else(|| {
                std::env::var_os("LOCALAPPDATA")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            })?;
        Some(Self::at(base.join("flatfield").join("recent.json")))
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.file_path
    }

    /// Read recent sessions, most recent first, dropping any files no longer present on disk.
    pub fn list(&self) -> Result<Vec<RecentEntry>, SessionError> {
        let raw = match fs::read(&self.file_path) {
            Ok(bytes) => serde_json::from_slice::<Vec<RecentEntry>>(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(SessionError::Io(e)),
        };

        let orig_len = raw.len();
        let mut seen = BTreeSet::new();
        let mut kept = Vec::with_capacity(raw.len());
        for entry in raw {
            if !session_exists(&entry.path) {
                continue;
            }
            let key = normalize_path(&entry.path);
            if seen.insert(key) {
                kept.push(entry);
            }
        }

        if kept.len() != orig_len {
            // Persist the pruned list best-effort so deleted paths do not linger on disk.
            let _ = self.write_entries(&kept);
        }

        Ok(kept)
    }

    /// Add or move `session_path` to the front of `recent.json` (most recent first),
    /// pruning any missing files, and return the updated list.
    pub fn record(
        &self,
        session_path: impl AsRef<Path>,
        session: &Session,
    ) -> Result<Vec<RecentEntry>, SessionError> {
        let target = normalize_path(session_path.as_ref());
        let mut entries = self.list().unwrap_or_default();
        entries.retain(|e| normalize_path(&e.path) != target);

        let spots_measured = session
            .manifest
            .captures
            .iter()
            .filter(|c| c.kind != CaptureKind::NoiseFloor)
            .filter_map(|c| c.spot_index)
            .collect::<BTreeSet<_>>()
            .len();

        let title = session_title(&target, session.manifest.scenario);
        entries.insert(
            0,
            RecentEntry {
                path: target,
                title,
                scenario: session.manifest.scenario,
                spots_measured,
                last_opened_at: now_utc_iso8601(),
                error_db: session.manifest.error_db,
            },
        );
        entries.truncate(MAX_RECENT_SESSIONS);
        self.write_entries(&entries)?;
        Ok(entries)
    }

    /// Remove `session_path` from `recent.json`.
    pub fn remove(&self, session_path: impl AsRef<Path>) -> Result<(), SessionError> {
        let raw_target = session_path.as_ref();
        let norm_target = normalize_path(raw_target);
        let mut entries = match fs::read(&self.file_path) {
            Ok(bytes) => serde_json::from_slice::<Vec<RecentEntry>>(&bytes)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(SessionError::Io(e)),
        };
        entries.retain(|e| e.path != raw_target && normalize_path(&e.path) != norm_target);
        self.write_entries(&entries)
    }

    fn write_entries(&self, entries: &[RecentEntry]) -> Result<(), SessionError> {
        if let Some(parent) = self.file_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut os = self.file_path.as_os_str().to_os_string();
        os.push(".tmp");
        let tmp = PathBuf::from(os);
        let mut bytes = serde_json::to_vec_pretty(entries)?;
        bytes.push(b'\n');
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &self.file_path)?;
        Ok(())
    }
}

fn session_exists(path: &Path) -> bool {
    path.is_file() || work_dir_for(path).is_dir()
}

fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if path.is_relative()
        && let Ok(cwd) = std::env::current_dir()
    {
        return cwd.join(path);
    }
    path.to_path_buf()
}

fn session_title(path: &Path, scenario: ScenarioKind) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| scenario.title().to_string(), str::to_owned)
}
