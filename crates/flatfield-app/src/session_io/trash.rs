//! Move removed sessions inside `sessions_dir` to `.flatfield-removed` for 30 days, with Undo.

use flatfield_session::{RecentEntry, lock_path_for, work_dir_for};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) struct RemovedRecent {
    pub(crate) entry: RecentEntry,
    pub(crate) moved: Vec<(PathBuf, PathBuf)>,
    pub(crate) inside_sessions_dir: bool,
}

pub(crate) struct RestoreOutcome {
    pub(crate) entry: RecentEntry,
    pub(crate) renamed: bool,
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
    let p = canon_or_parent(path);
    p.starts_with(canon_or_parent(dir)) && !p.starts_with(canon_or_parent(&trash_dir(dir)))
}

fn trash_dir(dir: &Path) -> PathBuf {
    dir.join(".flatfield-removed")
}

fn rollback_moved(moved: &[(PathBuf, PathBuf)]) {
    for (orig, trashed) in moved.iter().rev() {
        let _ = fs::rename(trashed, orig);
        if let Some(par) = trashed.parent() {
            let _ = fs::remove_dir(par);
        }
    }
}

pub(crate) fn move_to_trash(path: &Path, dir: &Path) -> std::io::Result<Vec<(PathBuf, PathBuf)>> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut moved = Vec::new();
    for src in [path.to_path_buf(), work_dir_for(path)] {
        if src.symlink_metadata().is_err() {
            continue;
        }
        let box_dir =
            trash_dir(dir).join(format!("{secs}-{}", SEQ.fetch_add(1, Ordering::Relaxed)));
        if let Err(e) = (|| {
            fs::create_dir_all(&box_dir)?;
            let dst = box_dir.join(src.file_name().unwrap_or_else(|| std::ffi::OsStr::new("s")));
            fs::rename(&src, &dst)?;
            moved.push((src, dst));
            Ok(())
        })() {
            let _ = fs::remove_dir(&box_dir);
            rollback_moved(&moved);
            return Err(e);
        }
    }
    Ok(moved)
}

fn is_work_path(p: &Path) -> bool {
    p.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".flatfield.work"))
}

fn destination_free(main: &Path) -> bool {
    main.symlink_metadata().is_err()
        && work_dir_for(main).symlink_metadata().is_err()
        && lock_path_for(main).symlink_metadata().is_err()
}

fn restored_candidate(orig_main: &Path, index: usize) -> PathBuf {
    let parent = orig_main.parent().unwrap_or_else(|| Path::new("."));
    let stem = orig_main
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Measurement");
    let suffix = if index == 1 {
        " (restored)".to_string()
    } else {
        format!(" (restored {index})")
    };
    parent.join(format!("{stem}{suffix}.flatfield"))
}

pub(crate) fn restore_from_trash(
    entry: &RecentEntry,
    moved: &[(PathBuf, PathBuf)],
) -> std::io::Result<RestoreOutcome> {
    if moved.is_empty() {
        return Ok(RestoreOutcome {
            entry: entry.clone(),
            renamed: false,
        });
    }
    let conflict = moved
        .iter()
        .any(|(orig, _)| orig.symlink_metadata().is_ok());
    let target_main = if !conflict && destination_free(&entry.path) {
        entry.path.clone()
    } else {
        (1usize..)
            .map(|i| restored_candidate(&entry.path, i))
            .find(|cand| destination_free(cand))
            .unwrap()
    };
    let renamed = target_main != entry.path;

    let mut done = Vec::new();
    for (orig, trashed) in moved {
        let dst = if is_work_path(orig) {
            work_dir_for(&target_main)
        } else {
            target_main.clone()
        };
        if let Some(par) = dst.parent() {
            fs::create_dir_all(par)?;
        }
        let placed = if dst.symlink_metadata().is_ok() {
            Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
        } else {
            fs::rename(trashed, &dst)
        };
        if let Err(e) = placed {
            for (trashed, dst) in done.iter().rev() {
                let _ = fs::rename(dst, trashed);
            }
            return Err(e);
        }
        done.push((trashed, dst));
    }
    // Only now: a failed move above puts everything back into these folders.
    for (trashed, _) in done {
        if let Some(par) = trashed.parent() {
            let _ = fs::remove_dir(par);
        }
    }

    let mut out_entry = entry.clone();
    out_entry.path = target_main.clone();
    if renamed
        && let Some(stem) = target_main.file_stem().and_then(|s| s.to_str())
        && !stem.is_empty()
    {
        out_entry.title = stem.to_string();
    }
    Ok(RestoreOutcome {
        entry: out_entry,
        renamed,
    })
}

fn is_box_name(name: &str) -> bool {
    let Some((a, b)) = name.split_once('-') else {
        return false;
    };
    !a.is_empty()
        && !b.is_empty()
        && a.bytes().all(|c| c.is_ascii_digit())
        && b.bytes().all(|c| c.is_ascii_digit())
}

fn holds_single_session_item(box_dir: &Path) -> bool {
    let Ok(rd) = fs::read_dir(box_dir) else {
        return false;
    };
    let mut only = None;
    for item in rd {
        let Ok(item) = item else { return false };
        if only.is_some() {
            return false;
        }
        only = Some(item);
    }
    let Some(item) = only else { return false };
    let Ok(ft) = item.file_type() else {
        return false;
    };
    let name = item.file_name();
    let Some(name) = name.to_str() else {
        return false;
    };
    (ft.is_file() && !ft.is_symlink() && name.ends_with(".flatfield"))
        || (ft.is_dir() && !ft.is_symlink() && name.ends_with(".flatfield.work"))
}

pub(crate) fn prune_expired_trash(dir: &Path) {
    let tdir = trash_dir(dir);
    let Ok(tmeta) = fs::symlink_metadata(&tdir) else {
        return;
    };
    if !tmeta.file_type().is_dir() || tmeta.file_type().is_symlink() {
        return;
    }
    let Ok(rd) = fs::read_dir(&tdir) else {
        return;
    };
    let ttl = Duration::from_secs(30 * 86_400);
    for e in rd.flatten() {
        let p = e.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if !meta.file_type().is_dir() || meta.file_type().is_symlink() {
            continue;
        }
        let Some(name) = e.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !is_box_name(&name) {
            continue;
        }
        let old = meta.modified().ok().and_then(|t| t.elapsed().ok());
        if old.is_some_and(|age| age > ttl) && holds_single_session_item(&p) {
            let _ = fs::remove_dir_all(&p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The second of two moves fails: the first goes back, so Undo can be pressed again.
    #[test]
    fn a_failed_restore_puts_everything_back_in_the_trash() {
        let dir = std::env::temp_dir().join(format!("flatfield-restore-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let main = dir.join("Desk.flatfield");
        fs::write(&main, b"kept").unwrap();
        fs::create_dir(work_dir_for(&main)).unwrap();
        let moved = move_to_trash(&main, &dir).unwrap();
        assert_eq!(moved.len(), 2);
        let hidden = dir.join("elsewhere");
        fs::rename(&moved[1].1, &hidden).unwrap();
        let entry = RecentEntry {
            path: main.clone(),
            title: "Desk".into(),
            scenario: flatfield_session::ScenarioKind::Laptop,
            spots_measured: 1,
            last_opened_at: String::new(),
            error_db: None,
        };
        assert!(restore_from_trash(&entry, &moved).is_err());
        assert!(!main.exists(), "nothing half-restored");
        assert_eq!(fs::read(&moved[0].1).unwrap(), b"kept");
        fs::rename(&hidden, &moved[1].1).unwrap();
        restore_from_trash(&entry, &moved).unwrap();
        assert_eq!(fs::read(&main).unwrap(), b"kept");
        assert!(work_dir_for(&main).is_dir());
        fs::remove_dir_all(&dir).unwrap();
    }
}
