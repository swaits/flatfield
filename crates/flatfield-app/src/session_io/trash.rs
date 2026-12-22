//! Move removed sessions inside `sessions_dir` to `.flatfield-removed` for 30 days, with Undo.

use flatfield_session::{
    RecentEntry, Session, SessionError, SessionLock, lock_path_for, others_files, remove_work_dir,
    work_dir_for,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(test)]
thread_local!(static STOP: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) });

/// Tests stop the process here, as a crash would, after a set number of steps.
fn stop_here() {
    #[cfg(test)]
    STOP.with(|s| {
        let n = s.get();
        s.set(n.saturating_sub(1));
        assert!(n != 0, "stopped");
    });
}

/// Each moved item: where it was, and where it is in the trash.
pub(crate) type Moved = Vec<(PathBuf, PathBuf)>;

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

/// Whether `path` (an archive, or a work folder) reads as the session `entry` lists.
fn is_session(path: &Path, entry: &RecentEntry) -> bool {
    let manifest = if path.is_dir() {
        Session::peek_manifest(path)
    } else {
        Session::peek_archive(path)
    };
    manifest.is_ok_and(|m| {
        m.scenario == entry.scenario && entry.created_at.as_ref().is_none_or(|c| *c == m.created_at)
    })
}

/// Move `entry`'s archive, then its work folder (the newest copy, so the last
/// to leave), each into a box of its own. Refused while another writer holds
/// either; a file that is not this session stays where it is, said in the note.
pub(crate) fn move_to_trash(
    entry: &RecentEntry,
    dir: &Path,
) -> Result<(Moved, Option<String>), String> {
    let path = entry.path.as_path();
    let busy = |e| match e {
        SessionError::Locked(_) => format!(
            "{} is open in another copy of Flatfield. Close it there, then remove it.",
            entry.title
        ),
        e => super::save_error(&e),
    };
    let _packed = SessionLock::acquire(lock_path_for(path)).map_err(busy)?;
    let work = work_dir_for(path);
    let mut sources = Vec::new();
    let mut left = Vec::new();
    for src in [path.to_path_buf(), work.clone()] {
        if src.symlink_metadata().is_err() {
            continue;
        }
        if is_session(&src, entry) {
            sources.push(src);
        } else {
            left.push(src.file_name().unwrap_or_default().display().to_string());
        }
    }
    let _work = (sources.last() == Some(&work))
        .then(|| SessionLock::acquire(work.join(".lock")))
        .transpose()
        .map_err(busy)?;
    let mut notes = Vec::new();
    if !left.is_empty() {
        notes.push(format!(
            "{} stayed where it is: it is not this measurement.",
            left.join(" and ")
        ));
    }
    // The folder moves whole, so Undo brings back exactly what was there; nothing
    // Flatfield did not make in it is ever deleted.
    let others = others_files(&work);
    if sources.last() == Some(&work) && !others.is_empty() {
        notes.push(format!(
            "Its folder also held {}, now kept in {}. Undo brings it back.",
            others.join(" and "),
            trash_dir(dir).display()
        ));
    }
    let note = (!notes.is_empty()).then(|| notes.join(" "));
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut moved = Vec::new();
    for src in sources {
        let box_dir =
            trash_dir(dir).join(format!("{secs}-{}", SEQ.fetch_add(1, Ordering::Relaxed)));
        if let Err(e) = (|| {
            stop_here();
            fs::create_dir_all(&box_dir)?;
            let dst = box_dir.join(src.file_name().unwrap_or_else(|| std::ffi::OsStr::new("s")));
            stop_here();
            fs::rename(&src, &dst)?;
            moved.push((src, dst));
            Ok(())
        })() {
            let _ = fs::remove_dir(&box_dir);
            rollback_moved(&moved);
            return Err(super::save_error(&SessionError::Io(e)));
        }
    }
    Ok((moved, note))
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

    // The work folder (the newest copy) comes back first.
    let mut done = Vec::new();
    for (orig, trashed) in moved.iter().rev() {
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
            stop_here();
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

/// The one item of a box, when it reads as a Flatfield session.
fn single_session_item(box_dir: &Path) -> Option<(PathBuf, Session)> {
    let mut items = fs::read_dir(box_dir).ok()?;
    let item = items.next()?.ok()?;
    if items.next().is_some() {
        return None;
    }
    let ft = item.file_type().ok()?;
    let name = item.file_name().to_str()?.to_owned();
    let path = item.path();
    let manifest = if ft.is_file() && name.ends_with(".flatfield") {
        Session::peek_archive(&path)
    } else if ft.is_dir() && name.ends_with(".flatfield.work") {
        Session::peek_manifest(&path)
    } else {
        return None;
    };
    Some((path, Session::new(manifest.ok()?)))
}

/// Finish an Undo a crash cut short: a removed work folder whose archive is
/// back goes back beside it, since it is the newer copy. Returns a note.
pub(crate) fn finish_interrupted_restore(dir: &Path) -> Option<String> {
    let mut note = None;
    for e in fs::read_dir(trash_dir(dir)).ok()?.flatten() {
        let Some((work, session)) = single_session_item(&e.path()) else {
            continue;
        };
        let home = dir.join(work.file_name()?);
        let archive = PathBuf::from(home.to_string_lossy().strip_suffix(".work")?);
        if work.is_dir()
            && home.symlink_metadata().is_err()
            && Session::peek_archive(&archive)
                .is_ok_and(|m| m.created_at == session.manifest.created_at)
            && fs::rename(&work, &home).is_ok()
        {
            let _ = fs::remove_dir(e.path());
            let title = archive
                .file_stem()
                .unwrap_or_default()
                .display()
                .to_string();
            note = Some(format!(
                "Flatfield stopped while bringing back {title}. Its newest copy is back."
            ));
        }
    }
    note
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
        if old.is_some_and(|age| age > ttl)
            && let Some((item, _)) = single_session_item(&p)
        {
            if item.is_dir() {
                remove_work_dir(&item);
            } else {
                let _ = fs::remove_file(&item);
            }
            let _ = fs::remove_dir(&p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flatfield_session::{
        AutosaveSession, ChannelLayout, Manifest, RecentSessions, ScenarioKind,
    };
    use std::panic::{AssertUnwindSafe, catch_unwind};

    /// A packed `Desk.flatfield` saying "old", its work folder saying "new", and
    /// a file of the person's beside them.
    fn desk(tag: &str) -> (PathBuf, RecentEntry) {
        let dir =
            std::env::temp_dir().join(format!("flatfield-trash-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let main = dir.join("Desk.flatfield");
        let mut s = Session::new(Manifest::new(ScenarioKind::Laptop, ChannelLayout::stereo()));
        s.manifest.notes = "old".into();
        s.save(&main).unwrap();
        let (mut a, _) = AutosaveSession::resume(&main).unwrap();
        a.update_manifest(|m| m.notes = "new".into()).unwrap();
        drop(a);
        fs::write(dir.join("Desk.flatfield.notes"), b"mine").unwrap();
        let recents = RecentSessions::at(dir.join("recent.json"));
        let entry = recents.record(&main, &s).unwrap().remove(0);
        (dir, entry)
    }

    fn newest_reachable(dir: &Path, main: &Path) -> bool {
        if Session::peek_manifest(main).is_ok_and(|m| m.notes == "new") {
            return true;
        }
        // Removed whole: the newest copy waits in the trash, the archive is gone too.
        let trashed = fs::read_dir(trash_dir(dir)).into_iter().flatten().flatten();
        main.symlink_metadata().is_err()
            && trashed.into_iter().any(|b| {
                single_session_item(&b.path())
                    .is_some_and(|(p, s)| p.is_dir() && s.manifest.notes == "new")
            })
    }

    /// A stop at each step of Remove, and of Undo after a whole Remove, then a
    /// restart: the newest copy is visible (or removed whole) and nothing else changed.
    #[test]
    fn a_stop_at_each_move_of_remove_and_undo_loses_nothing() {
        let mut cases = 0;
        for remove_stop in 0..5 {
            for undo_stop in 0..4 {
                let (dir, entry) = desk("stop");
                let run = |n, f: &mut dyn FnMut()| {
                    STOP.with(|s| s.set(n));
                    let r = catch_unwind(AssertUnwindSafe(f));
                    STOP.with(|s| s.set(usize::MAX));
                    r.is_ok()
                };
                let mut moved = None;
                if run(remove_stop, &mut || {
                    moved = Some(move_to_trash(&entry, &dir).unwrap().0)
                }) {
                    let moved = moved.unwrap();
                    run(undo_stop, &mut || drop(restore_from_trash(&entry, &moved)));
                }
                let _ = finish_interrupted_restore(&dir);
                assert!(
                    newest_reachable(&dir, &entry.path),
                    "remove stop {remove_stop}, undo stop {undo_stop}"
                );
                assert_eq!(fs::read(dir.join("Desk.flatfield.notes")).unwrap(), b"mine");
                fs::remove_dir_all(&dir).unwrap();
                cases += 1;
            }
        }
        eprintln!("{cases} stopped Remove/Undo runs");
    }

    /// The second of two moves fails: the first goes back, so Undo can be pressed again.
    #[test]
    fn a_failed_restore_puts_everything_back_in_the_trash() {
        let (dir, entry) = desk("restore");
        let main = entry.path.clone();
        let (moved, _) = move_to_trash(&entry, &dir).unwrap();
        assert_eq!(moved.len(), 2);
        // The work folder comes back first: block the archive's way back.
        let hidden = dir.join("elsewhere");
        fs::rename(&moved[0].1, &hidden).unwrap();
        assert!(restore_from_trash(&entry, &moved).is_err());
        assert!(!work_dir_for(&main).exists(), "nothing half-restored");
        assert!(moved[1].1.is_dir());
        fs::rename(&hidden, &moved[0].1).unwrap();
        restore_from_trash(&entry, &moved).unwrap();
        assert_eq!(Session::peek_manifest(&main).unwrap().notes, "new");
        assert_eq!(Session::peek_archive(&main).unwrap().notes, "old");
        fs::remove_dir_all(&dir).unwrap();
    }
}
