//! Move removed sessions inside `sessions_dir` to a 30-day folder, with Undo.

use flatfield_session::{RecentEntry, work_dir_for};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) struct RemovedRecent {
    pub(crate) entry: RecentEntry,
    pub(crate) moved: Vec<(PathBuf, PathBuf)>,
}

fn canon_or_parent(p: &Path) -> PathBuf {
    fs::canonicalize(p).unwrap_or_else(|_| match (p.parent(), p.file_name()) {
        (Some(par), Some(n)) => {
            fs::canonicalize(par).map_or_else(|_| p.to_path_buf(), |c| c.join(n))
        }
        _ => p.to_path_buf(),
    })
}

pub(crate) fn is_in_sessions_dir(path: &Path, dir: &Path) -> bool {
    canon_or_parent(path).starts_with(canon_or_parent(dir))
}

fn trash_dir(dir: &Path) -> PathBuf {
    dir.parent().unwrap_or(dir).join("trash")
}

pub(crate) fn move_to_trash(path: &Path, dir: &Path) -> std::io::Result<Vec<(PathBuf, PathBuf)>> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut moved = Vec::new();
    for src in [path.to_path_buf(), work_dir_for(path)] {
        if !src.exists() {
            continue;
        }
        let box_dir =
            trash_dir(dir).join(format!("{secs}-{}", SEQ.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir_all(&box_dir)?;
        let dst = box_dir.join(src.file_name().unwrap_or_else(|| std::ffi::OsStr::new("s")));
        fs::rename(&src, &dst)?;
        moved.push((src, dst));
    }
    Ok(moved)
}

pub(crate) fn restore_from_trash(moved: &[(PathBuf, PathBuf)]) -> std::io::Result<()> {
    for (orig, trashed) in moved {
        if let Some(par) = orig.parent() {
            fs::create_dir_all(par)?;
        }
        fs::rename(trashed, orig)?;
        if let Some(par) = trashed.parent() {
            let _ = fs::remove_dir(par);
        }
    }
    Ok(())
}

pub(crate) fn prune_expired_trash(dir: &Path) {
    let Ok(rd) = fs::read_dir(trash_dir(dir)) else {
        return;
    };
    let ttl = Duration::from_secs(30 * 86_400);
    for e in rd.flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok());
        if old.is_some_and(|age| age > ttl) {
            let p = e.path();
            let _ = if p.is_dir() {
                fs::remove_dir_all(p)
            } else {
                fs::remove_file(p)
            };
        }
    }
}
