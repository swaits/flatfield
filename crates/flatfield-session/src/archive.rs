//! Saving, opening, crash-safe autosave, and Share-for-support export for `.flatfield` files.

use std::collections::BTreeSet;
#[cfg(not(test))]
use std::fs;
use std::fs::File;
#[cfg(test)]
#[path = "faults.rs"]
mod fs;
#[cfg(not(test))]
fn open_rw_create(path: &Path) -> std::io::Result<File> {
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
}
#[cfg(not(test))]
fn to_std_file(f: File) -> File {
    f
}
#[cfg(test)]
use fs::open_rw_create;
#[cfg(test)]
fn to_std_file(f: fs::File) -> File {
    f.into_std()
}
use std::io::{BufWriter, Cursor, Read, Write};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::flac_io::{decode_cap, encode_flac_24bit, write_flac_file_sync};
use crate::model::{
    CURRENT_SCHEMA_VERSION, CalibrationCopy, CalibrationFile, CalibrationManifest, CaptureEntry,
    CaptureKind, Manifest, OpenedSession, Session, SessionCapture, SessionError,
    SupportExportOptions, SupportSummary, capture_filename, now_utc_iso8601, slug,
};

const CAL_0DEG_FILE: &str = "cal-0deg.txt";
const CAL_90DEG_FILE: &str = "cal-90deg.txt";

/// Minimal probe deserialized before the full [`Manifest`], so a newer schema version
/// always produces a clear version-refusal error even if later fields changed shape.
#[derive(Deserialize)]
struct ManifestVersionProbe {
    schema_version: u32,
    #[serde(default)]
    app_version: Option<String>,
}

/// Unpacked working directory path next to a `.flatfield` target path (`<file>.work`).
#[must_use]
pub fn work_dir_for(session_path: &Path) -> PathBuf {
    let mut os = session_path.as_os_str().to_os_string();
    os.push(".work");
    PathBuf::from(os)
}

fn is_lock_unsupported(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::Unsupported
        || (cfg!(target_os = "linux") && e.raw_os_error() == Some(37))
}

/// Lock file path next to a packed `.flatfield` file (`<file>.lock`).
#[must_use]
pub fn lock_path_for(session_path: &Path) -> PathBuf {
    let mut os = session_path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

/// Advisory writer lock for a packed `.flatfield` session file.
/// The OS releases the lock immediately if the process crashes or is killed.
#[derive(Debug)]
pub struct SessionLock {
    path: PathBuf,
    file: Option<std::fs::File>,
}

impl SessionLock {
    /// Whether an OS advisory lock is actively held (false when filesystem lacks lock support).
    #[must_use]
    pub fn is_locked(&self) -> bool {
        self.file.is_some()
    }

    /// Try to acquire an exclusive writer lock at `path` without blocking.
    pub fn acquire(path: impl AsRef<Path>) -> Result<Self, SessionError> {
        let path = path.as_ref().to_path_buf();
        for _ in 0..16 {
            let file = open_rw_create(&path)?;
            match file.try_lock() {
                Ok(()) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        let fd_meta = file.metadata()?;
                        if let Ok(path_meta) = std::fs::metadata(&path)
                            && fd_meta.ino() == path_meta.ino()
                            && fd_meta.dev() == path_meta.dev()
                        {
                            return Ok(Self {
                                path,
                                file: Some(to_std_file(file)),
                            });
                        }
                        continue;
                    }
                    #[cfg(not(unix))]
                    return Ok(Self {
                        path,
                        file: Some(to_std_file(file)),
                    });
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    return Err(SessionError::Locked(
                        "Another copy of Flatfield has this measurement open — opened to look at \
                         only."
                            .into(),
                    ));
                }
                Err(std::fs::TryLockError::Error(e)) if is_lock_unsupported(&e) => {
                    drop(file);
                    if std::fs::metadata(&path).is_ok_and(|m| m.len() == 0) {
                        let _ = fs::remove_file(&path);
                    }
                    return Ok(Self { path, file: None });
                }
                Err(e) => return Err(std::io::Error::other(e.to_string()).into()),
            }
        }
        Err(SessionError::Locked(
            "Another copy of Flatfield has this measurement open — opened to look at only.".into(),
        ))
    }
}

/// A lock file is ours to remove only while it is the empty file we locked:
/// Flatfield never writes into one, so a file with anything in it is someone else's.
impl Drop for SessionLock {
    fn drop(&mut self) {
        let Some(file) = self.file.take() else {
            return;
        };
        let at_path = std::fs::metadata(&self.path);
        #[cfg(unix)]
        let same = {
            use std::os::unix::fs::MetadataExt;
            matches!((file.metadata(), &at_path), (Ok(a), Ok(b)) if a.ino() == b.ino() && a.dev() == b.dev())
        };
        #[cfg(not(unix))]
        let same = true;
        // Unix removes a locked file; elsewhere the lock must go first.
        #[cfg(not(unix))]
        drop(file);
        if same && at_path.is_ok_and(|m| m.len() == 0) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// A temporary name of this write's own (`<file>.<process>-<n>.tmp`), so two
/// saves at once never share one.
fn tmp_path_for(path: &Path) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".{}-{n}.tmp", std::process::id()));
    PathBuf::from(os)
}

/// Remove temporary files of `path` that ended writes left behind (a crash or
/// power loss). A write still going holds a lock on its file and is left alone.
#[cfg_attr(not(unix), allow(unused_variables))]
fn clear_leftovers(path: &Path) {
    #[cfg(unix)]
    clear_unlocked(path);
}

#[cfg(unix)]
fn clear_unlocked(path: &Path) {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return;
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let Ok(items) = fs::read_dir(dir) else {
        return;
    };
    for item in items.flatten() {
        let ours = item.file_name().to_str().and_then(tmp_base) == name.to_str();
        // Hold the lock while removing, so no writer can take the file over.
        if ours
            && let Ok(file) = fs::File::open(item.path())
            && file.try_lock().is_ok()
        {
            let _ = fs::remove_file(item.path());
        }
    }
}

/// `<base>.<process>-<n>.tmp` (a name [`tmp_path_for`] makes) or `<base>.tmp`
/// (what earlier versions made) to `base`.
fn tmp_base(name: &str) -> Option<&str> {
    let rest = name.strip_suffix(".tmp")?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    match rest.rsplit_once('.') {
        Some((base, id))
            if id
                .split_once('-')
                .is_some_and(|(a, b)| digits(a) && digits(b)) =>
        {
            Some(base)
        }
        _ => Some(rest),
    }
}

/// Whether `name` in a work folder's `sub` folder is a name this writer makes
/// (or a temporary one of it). Anything else there was put by someone else.
fn made_here(sub: &str, name: &str) -> bool {
    let name = tmp_base(name).unwrap_or(name);
    let number = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    match sub {
        // `spot03-left-take2.flac`, `noise-floor-take1.flac`, and `g1-` before either
        // when that name was taken.
        "captures" => name
            .strip_suffix(".flac")
            .and_then(|s| s.rsplit_once("-take"))
            .is_some_and(|(what, take)| {
                let what = match what.split_once('-') {
                    Some((g, rest)) if g.strip_prefix('g').is_some_and(number) => rest,
                    _ => what,
                };
                let spot = what.split_once('-').is_some_and(|(spot, role)| {
                    spot.strip_prefix("spot").is_some_and(number) && role == slug(role)
                });
                number(take) && (spot || what == "noise-floor")
            }),
        // `cal-0deg.txt`, `cal-90deg-2.txt`.
        "calibration" => name
            .strip_prefix("cal-")
            .and_then(|s| s.strip_suffix(".txt"))
            .is_some_and(|s| {
                let rest = s.strip_prefix("0deg").or_else(|| s.strip_prefix("90deg"));
                rest.is_some_and(|n| n.is_empty() || n.strip_prefix('-').is_some_and(number))
            }),
        _ => matches!(
            name,
            "manifest.json" | "decisions.json" | "decisions-next.json"
        ),
    }
}

/// The files in a work folder that Flatfield did not make, by name.
#[must_use]
pub fn others_files(work: &Path) -> Vec<String> {
    let mut names = Vec::new();
    for sub in ["", "captures", "calibration"] {
        for item in fs::read_dir(work.join(sub)).into_iter().flatten().flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            let own = made_here(sub, &name)
                || sub.is_empty() && matches!(&*name, ".lock" | "captures" | "calibration");
            if !own {
                names.push(name);
            }
        }
    }
    names
}

/// Remove the files of a work folder that this writer made and `keep` does not
/// want, then each of its two inner folders that is left empty.
fn sweep(work: &Path, keep: impl Fn(&str, &str) -> bool) {
    for sub in ["captures", "calibration", ""] {
        let dir = work.join(sub);
        for item in fs::read_dir(&dir).into_iter().flatten().flatten() {
            if let Some(name) = item.file_name().to_str()
                && made_here(sub, name)
                && !keep(sub, name)
                && item.file_type().is_ok_and(|t| t.is_file())
            {
                let _ = fs::remove_file(item.path());
            }
        }
        if !sub.is_empty() && !keep(sub, "") {
            let _ = fs::remove_dir(dir);
        }
    }
}

/// Delete a work folder's files Flatfield made and its empty lock file, then
/// the folder itself if nothing else is in it.
pub fn remove_work_dir(work: &Path) {
    sweep(work, |_, _| false);
    if std::fs::metadata(work.join(".lock")).is_ok_and(|m| m.len() == 0) {
        let _ = fs::remove_file(work.join(".lock"));
    }
    let _ = fs::remove_dir(work);
}

fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    fs::File::open(dir.join("."))?.sync_all()?;
    Ok(())
}

pub(crate) fn atomic(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<fs::File>) -> Result<(), SessionError>,
) -> Result<(), SessionError> {
    atomic_with(path, write, |tmp| Ok(fs::rename(tmp, path)?))
}

/// Write a temporary file of `path`, then let `place` give it its name.
fn atomic_with<T>(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<fs::File>) -> Result<(), SessionError>,
    place: impl FnOnce(&Path) -> Result<T, SessionError>,
) -> Result<T, SessionError> {
    clear_leftovers(path);
    // The lock tells others this write is going on. A cleaner that locked the
    // file first has removed it or is about to: take another name.
    let (tmp, file) = loop {
        let tmp = tmp_path_for(path);
        let file = fs::File::create_new(&tmp)?;
        if !matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)) && tmp.exists() {
            break (tmp, file);
        }
    };
    let mut file = BufWriter::new(file);
    let result = (|| {
        write(&mut file)?;
        file.flush()?;
        file.get_ref().sync_all()?;
        // Unix renames an open file: hold the lock until it has its new name.
        #[cfg(not(unix))]
        drop(file);
        let placed = place(&tmp)?;
        sync_dir(path.parent().unwrap())?;
        Ok(placed)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

pub(crate) fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<(), SessionError> {
    atomic(path, |f| Ok(f.write_all(bytes)?))
}

fn to_pretty_json_bytes<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, SessionError> {
    let mut out = serde_json::to_vec_pretty(value)?;
    out.push(b'\n');
    Ok(out)
}

fn validate_flat_filename(name: &str, kind: &str) -> Result<(), SessionError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(SessionError::Corrupt(format!(
            "Unsafe or invalid {kind} file name in session: {name:?}"
        )));
    }
    Ok(())
}

fn parse_manifest_bytes(bytes: &[u8]) -> Result<(Manifest, BTreeSet<String>), SessionError> {
    let probe: ManifestVersionProbe = serde_json::from_slice(bytes)?;
    if probe.schema_version == 0 {
        return Err(SessionError::InvalidSchemaVersion { found: 0 });
    }
    if probe.schema_version > CURRENT_SCHEMA_VERSION {
        return Err(SessionError::UnsupportedSchemaVersion {
            found: probe.schema_version,
            supported: CURRENT_SCHEMA_VERSION,
            app_version: probe.app_version,
        });
    }
    // Drop unsupported recording kinds before interpreting their metadata or reading their
    // audio. In an autosave, their files are accounted for so recovery does not report them
    // as interrupted recordings.
    let mut raw: serde_json::Value = serde_json::from_slice(bytes)?;
    let mut ignored = BTreeSet::new();
    for list in ["captures", "unfinished"] {
        if let Some(entries) = raw.get_mut(list).and_then(serde_json::Value::as_array_mut) {
            entries.retain(|entry| {
                let kind = &entry["kind"];
                let unknown = kind.is_string()
                    && serde_json::from_value::<CaptureKind>(kind.clone()).is_err();
                if unknown && let Some(file) = entry["file"].as_str() {
                    ignored.insert(file.to_owned());
                }
                !unknown
            });
        }
    }
    let manifest: Manifest = serde_json::from_value(raw)?;
    // Setup allows 999 seats. Legacy plans may be absent or use sparse one-based IDs.
    let invalid = || SessionError::Corrupt("Invalid listening positions or sweep settings.".into());
    if manifest
        .captures
        .len()
        .saturating_add(manifest.unfinished.len())
        > 16_384
        || manifest.level_history.len() > 1_024
        || manifest.channel_layout.channels.len() > 64
        || !manifest.error_db.is_none_or(f64::is_finite)
    {
        return Err(invalid());
    }
    for lvl in manifest.level.iter().chain(&manifest.level_history) {
        if !lvl.digital_dbfs.is_finite()
            || !lvl.target_spl.is_finite()
            || !lvl.measured_spl.is_none_or(f64::is_finite)
            || lvl.band_centers_hz.len() > 1_024
            || lvl.noise_floor_spl.len() > 1_024
        {
            return Err(invalid());
        }
    }
    let spots: BTreeSet<_> = manifest.spots.iter().map(|s| s.index).collect();
    if spots.len() != manifest.spots.len() || spots.iter().any(|s| !(1..=999).contains(s)) {
        return Err(invalid());
    }
    for entry in manifest.captures.iter().chain(&manifest.unfinished) {
        validate_flat_filename(&entry.file, "recording")?;
        if entry.channels_played.len() > 64
            || entry
                .model_adjust_db
                .as_ref()
                .is_some_and(|v| v.len() > 1_024 || v.iter().any(|x| !x.is_finite()))
            || entry
                .played_through
                .as_ref()
                .is_some_and(|p| p.filters.len() > 512 || !p.gain_db.is_finite())
        {
            return Err(invalid());
        }
        if entry
            .spot_index
            .is_some_and(|s| !(1..=999).contains(&s) || (!spots.is_empty() && !spots.contains(&s)))
        {
            return Err(invalid());
        }
        if let Some(stim) = entry.stimulus {
            let s = stim.sweep;
            if !(16..=4_194_304).contains(&s.len_samples)
                || s.fade_in_samples.saturating_add(s.fade_out_samples) > s.len_samples
                || !(2..=384_000).contains(&stim.timing_ref.len_samples)
                || !(0.0..=60.0).contains(&stim.tail_s)
                || !(1.0..=384_000.0).contains(&s.sample_rate_hz)
                || !(s.f1_hz > 0.0
                    && s.f1_hz < s.f2_hz
                    && s.f2_hz <= s.sample_rate_hz / 2.0
                    && s.amplitude > 0.0)
            {
                return Err(invalid());
            }
        }
    }
    Ok((manifest, ignored))
}

fn decisions(bytes: Option<Vec<u8>>, version: u32) -> Result<serde_json::Value, SessionError> {
    if version == 1 && bytes.is_none() {
        return Ok(serde_json::json!({}));
    }
    bytes
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(serde_json::Value::is_object)
        .ok_or_else(|| SessionError::Corrupt("The saved settings are missing or damaged.".into()))
}

fn build_calibration_copy(
    meta: Option<&CalibrationManifest>,
    zero_raw: Option<String>,
    ninety_raw: Option<String>,
) -> Option<CalibrationCopy> {
    let meta = meta?;
    if zero_raw.is_none() && ninety_raw.is_none() {
        return None;
    }
    Some(CalibrationCopy {
        mic_model: meta.mic_model.clone(),
        serial: meta.serial.clone(),
        active_orientation: meta.active_orientation,
        zero_deg: zero_raw.map(|raw_text| CalibrationFile {
            original_name: meta
                .zero_deg_original_name
                .clone()
                .unwrap_or_else(|| CAL_0DEG_FILE.to_string()),
            raw_text,
        }),
        ninety_deg: ninety_raw.map(|raw_text| CalibrationFile {
            original_name: meta
                .ninety_deg_original_name
                .clone()
                .unwrap_or_else(|| CAL_90DEG_FILE.to_string()),
            raw_text,
        }),
    })
}

impl Session {
    /// Synchronize derived manifest summary lists (`captures`, `calibration`) from `self`.
    fn synced_manifest(&self) -> Manifest {
        let mut m = self.manifest.clone();
        // Whatever this build writes is in its own schema.
        m.schema_version = m.schema_version.max(CURRENT_SCHEMA_VERSION);
        m.alternate_settings = false;
        m.unfinished.clear();
        m.captures = self.captures.iter().map(|c| c.entry.clone()).collect();
        m.calibration = self.calibration.as_ref().map(CalibrationCopy::to_manifest);
        m
    }

    /// Save this session atomically as a `.flatfield` zip archive at `path`.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), SessionError> {
        let path = path.as_ref();
        self.save_with(path, |tmp| Ok(fs::rename(tmp, path)?))
    }

    /// Save as [`Self::save`], but never over a file that is not this session
    /// (one with another `created_at`): then take the next free `<name> (n).flatfield`.
    /// Returns where it was saved.
    fn publish(&self, path: &Path) -> Result<PathBuf, SessionError> {
        let ours = |p: &Path| {
            Session::peek_archive(p).is_ok_and(|m| m.created_at == self.manifest.created_at)
        };
        let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned());
        let stem = stem.unwrap_or_default();
        self.save_with(path, |tmp| {
            for n in 1.. {
                let cand = if n == 1 {
                    path.to_path_buf()
                } else {
                    path.with_file_name(format!("{stem} ({n}).flatfield"))
                };
                if n == 1 && ours(&cand) {
                    fs::rename(tmp, &cand)?;
                    return Ok(cand);
                }
                // A work folder of that name would be opened in its place.
                if n > 1 && work_dir_for(&cand).symlink_metadata().is_ok() {
                    continue;
                }
                // A link never replaces: whatever took the name meanwhile stays.
                match fs::hard_link(tmp, &cand) {
                    Ok(()) => {
                        let _ = fs::remove_file(tmp);
                        return Ok(cand);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                    // A file system without links (FAT): check, then rename.
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
                        ) && cand.symlink_metadata().is_err() =>
                    {
                        fs::rename(tmp, &cand)?;
                        return Ok(cand);
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            unreachable!()
        })
    }

    fn save_with<T>(
        &self,
        path: &Path,
        place: impl FnOnce(&Path) -> Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        // Duplicate names would silently shadow each other inside the zip.
        let mut seen = BTreeSet::new();
        for cap in &self.captures {
            if !seen.insert(cap.entry.file.clone()) {
                return Err(SessionError::Corrupt(format!(
                    "Two recordings use the same file name ({}); give each take its own number.",
                    cap.entry.file
                )));
            }
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        match atomic_with(path, |f| self.pack(ZipWriter::new_stream(f)), place) {
            Err(SessionError::Zip(zip::result::ZipError::Io(e))) => Err(e.into()),
            result => result,
        }
    }

    fn pack<W: Write + std::io::Seek>(&self, mut zip: ZipWriter<W>) -> Result<(), SessionError> {
        let deflated = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .unix_permissions(0o644);
        let stored = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored)
            .unix_permissions(0o644);

        let manifest = self.synced_manifest();
        zip.start_file("manifest.json", deflated)?;
        zip.write_all(&to_pretty_json_bytes(&manifest)?)?;

        zip.start_file("decisions.json", deflated)?;
        zip.write_all(&to_pretty_json_bytes(&self.decisions)?)?;

        zip.add_directory("captures/", stored)?;
        for cap in &self.captures {
            validate_flat_filename(&cap.entry.file, "capture")?;
            let mut flac_buf = Cursor::new(Vec::new());
            encode_flac_24bit(&mut flac_buf, cap.entry.input_sample_rate_hz, &cap.samples)?;
            zip.start_file(format!("captures/{}", cap.entry.file), stored)?;
            zip.write_all(flac_buf.get_ref())?;
        }

        zip.add_directory("calibration/", deflated)?;
        if let Some(cal) = &self.calibration {
            if let Some(z) = &cal.zero_deg {
                zip.start_file(format!("calibration/{CAL_0DEG_FILE}"), deflated)?;
                zip.write_all(z.raw_text.as_bytes())?;
            }
            if let Some(n) = &cal.ninety_deg {
                zip.start_file(format!("calibration/{CAL_90DEG_FILE}"), deflated)?;
                zip.write_all(n.raw_text.as_bytes())?;
            }
        }

        zip.finish()?;
        Ok(())
    }

    /// Open a `.flatfield` session (or automatically recover its `.flatfield.work` autosave
    /// directory if a previous measurement stopped unexpectedly before finishing).
    pub fn open(path: impl AsRef<Path>) -> Result<OpenedSession, SessionError> {
        let path = path.as_ref();
        if path.is_dir() {
            return open_work_dir(path);
        }
        let work = work_dir_for(path);
        if work.join("manifest.json").try_exists()? {
            return open_work_dir(&work);
        }
        open_zip_file(path)
    }

    /// Read only `manifest.json` from a `.flatfield` archive or `.flatfield.work` dir.
    pub fn peek_manifest(path: impl AsRef<Path>) -> Result<Manifest, SessionError> {
        let path = path.as_ref();
        let mut left = 4 << 20;
        let bytes = if path.is_dir() || work_dir_for(path).join("manifest.json").try_exists()? {
            let dir = if path.is_dir() {
                path.to_path_buf()
            } else {
                work_dir_for(path)
            };
            let f = File::open(dir.join("manifest.json"))?;
            let size = f.metadata()?.len();
            bounded(f, size, &mut left, false)?
        } else {
            return Self::peek_archive(path);
        };
        parse_manifest_bytes(&bytes).map(|(m, _)| m)
    }

    /// Read only `manifest.json` from the `.flatfield` archive itself, never its work folder.
    pub fn peek_archive(path: impl AsRef<Path>) -> Result<Manifest, SessionError> {
        let mut archive = ZipArchive::new(File::open(path)?)?;
        let entry = archive.by_name("manifest.json")?;
        let size = entry.size();
        let bytes = bounded(entry, size, &mut (4 << 20), false)?;
        parse_manifest_bytes(&bytes).map(|(m, _)| m)
    }

    /// Describe what [`Session::export_for_support`] will include and strip.
    #[must_use]
    pub fn describe_support_export(&self, opts: &SupportExportOptions) -> SupportSummary {
        let noise_removed = self
            .captures
            .iter()
            .filter(|c| c.entry.kind == CaptureKind::NoiseFloor)
            .count();
        let sweeps_kept = self.captures.len().saturating_sub(noise_removed);
        let calibration_included = self.calibration.is_some();

        let mut lines = vec![
            format!("Includes {sweeps_kept} sweep recordings and stimulus settings."),
            format!(
                "Omits {noise_removed} room noise-floor {} for privacy.",
                if noise_removed == 1 {
                    "recording"
                } else {
                    "recordings"
                }
            ),
        ];
        if opts.include_device_names {
            lines.push("Includes audio device names and computer model ID.".to_string());
        } else {
            lines.push(
                "Omits audio device names and computer model ID (sample rates are kept)."
                    .to_string(),
            );
        }
        if calibration_included {
            lines.push("Includes microphone calibration file.".to_string());
        }

        SupportSummary {
            sweep_captures_kept: sweeps_kept,
            noise_floor_captures_removed: noise_removed,
            device_names_included: opts.include_device_names,
            calibration_included,
            lines,
        }
    }

    /// Write a privacy-scrubbed copy for bug reports / support without any noise-floor audio.
    pub fn export_for_support(
        &self,
        dest: impl AsRef<Path>,
        opts: &SupportExportOptions,
    ) -> Result<SupportSummary, SessionError> {
        let summary = self.describe_support_export(opts);
        let mut copy = self.clone();

        copy.captures
            .retain(|c| c.entry.kind != CaptureKind::NoiseFloor);
        copy.manifest.captures = copy.captures.iter().map(|c| c.entry.clone()).collect();

        if !opts.include_device_names {
            if let Some(out) = &mut copy.manifest.devices.output {
                out.plain_name = None;
                out.technical_id = None;
            }
            if let Some(inp) = &mut copy.manifest.devices.input {
                inp.plain_name = None;
                inp.technical_id = None;
            }
            copy.manifest.devices.host_model_id = None;
        }

        if !opts.include_notes {
            copy.manifest.notes.clear();
        }

        copy.save(dest)?;
        Ok(summary)
    }
}

// In addition to 512 MiB of decoded mono samples, allow 16 MiB of metadata
// in total. Check both the advertised and the actual decompressed sizes.
fn bounded(r: impl Read, len: u64, left: &mut u64, audio: bool) -> Result<Vec<u8>, SessionError> {
    let max_mib = if audio { 80 } else { 4 };
    let oversized = SessionError::Corrupt("This measurement is too large to open.".into());
    if len > max_mib << 20 || (!audio && len > *left) {
        return Err(oversized);
    }
    let mut bytes = Vec::new();
    r.take(len + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != len {
        return Err(oversized);
    }
    if !audio {
        *left -= len;
    }
    Ok(bytes)
}

fn open_zip_file(path: &Path) -> Result<OpenedSession, SessionError> {
    let file = File::open(path)?;
    let mut archive = ZipArchive::new(file)?;
    let (mut left, mut samples_left) = (16 << 20, 128 << 20);
    let mut read_zip_bytes =
        |archive: &mut ZipArchive<File>, name: &str| match archive.by_name(name) {
            Ok(entry) => {
                let size = entry.size();
                bounded(entry, size, &mut left, name.ends_with(".flac")).map(Some)
            }
            Err(zip::result::ZipError::FileNotFound) => Ok(None),
            Err(e) => Err(SessionError::Zip(e)),
        };
    if archive.len() > 16_384 {
        return Err(SessionError::Corrupt("Too many session files.".into()));
    }

    let manifest_bytes = read_zip_bytes(&mut archive, "manifest.json")?.ok_or_else(|| {
        SessionError::Corrupt("This .flatfield file is missing manifest.json.".to_string())
    })?;
    let (manifest, _) = parse_manifest_bytes(&manifest_bytes)?;

    let decisions = decisions(
        read_zip_bytes(&mut archive, "decisions.json")?,
        manifest.schema_version,
    )?;

    let zero_raw = read_zip_bytes(&mut archive, &format!("calibration/{CAL_0DEG_FILE}"))?
        .map(String::from_utf8)
        .transpose()
        .map_err(|_| {
            SessionError::Corrupt("Calibration file cal-0deg.txt is not valid UTF-8.".to_string())
        })?;
    let ninety_raw = read_zip_bytes(&mut archive, &format!("calibration/{CAL_90DEG_FILE}"))?
        .map(String::from_utf8)
        .transpose()
        .map_err(|_| {
            SessionError::Corrupt("Calibration file cal-90deg.txt is not valid UTF-8.".to_string())
        })?;
    let calibration = build_calibration_copy(manifest.calibration.as_ref(), zero_raw, ninety_raw);

    let mut captures = Vec::with_capacity(manifest.captures.len());
    for entry in &manifest.captures {
        validate_flat_filename(&entry.file, "capture")?;
        let zip_path = format!("captures/{}", entry.file);
        let bytes = read_zip_bytes(&mut archive, &zip_path)?.ok_or_else(|| {
            SessionError::Corrupt(format!("Missing capture file in archive: {zip_path}"))
        })?;
        let (rate, samples) = decode_cap(&bytes, &mut samples_left)?;
        if rate != entry.input_sample_rate_hz {
            return Err(SessionError::Corrupt(format!(
                "Sample rate mismatch in {zip_path}: FLAC header says {rate} Hz, manifest says {} Hz",
                entry.input_sample_rate_hz
            )));
        }
        captures.push(SessionCapture {
            entry: entry.clone(),
            samples,
        });
    }

    Ok(OpenedSession {
        session: Session {
            manifest,
            captures,
            calibration,
            decisions,
        },
        recovery_notice: None,
    })
}

fn open_work_dir(work_dir: &Path) -> Result<OpenedSession, SessionError> {
    let (mut left, mut samples_left) = (16 << 20, 128 << 20);
    let mut read = |path: &Path| {
        let f = File::open(path)?;
        let size = f.metadata()?.len();
        let audio = path.extension().is_some_and(|e| e == "flac");
        bounded(f, size, &mut left, audio)
    };
    let (mut manifest, mut referenced) =
        parse_manifest_bytes(&read(&work_dir.join("manifest.json"))?)?;
    let settings = work_dir.join(SETTINGS[manifest.alternate_settings as usize]);
    let raw = settings
        .try_exists()?
        .then(|| read(&settings))
        .transpose()?;
    let decisions = decisions(raw, manifest.schema_version)?;
    let cal_dir = work_dir.join("calibration");
    let mut cal = |name: Option<String>| String::from_utf8(read(&cal_dir.join(name?)).ok()?).ok();
    let [zero, ninety] = calibration_files(manifest.calibration.as_ref());
    let (zero_raw, ninety_raw) = (cal(zero), cal(ninety));
    let calibration = build_calibration_copy(manifest.calibration.as_ref(), zero_raw, ninety_raw);

    let captures_dir = work_dir.join("captures");
    referenced.extend(manifest.unfinished.iter().map(|c| c.file.clone()));
    let mut kept_captures = Vec::with_capacity(manifest.captures.len());
    let mut unfinished = 0usize;

    for entry in &manifest.captures {
        referenced.insert(entry.file.clone());
        let cap_path = captures_dir.join(&entry.file);
        match read(&cap_path).and_then(|b| {
            let (rate, samples) = decode_cap(&b, &mut samples_left)?;
            if rate != entry.input_sample_rate_hz {
                return Err(SessionError::Corrupt("rate mismatch".to_string()));
            }
            Ok(samples)
        }) {
            Ok(samples) => kept_captures.push(SessionCapture {
                entry: entry.clone(),
                samples,
            }),
            Err(SessionError::Flac(_)) => unfinished += 1,
            Err(SessionError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => unfinished += 1,
            Err(e) => return Err(e),
        }
    }

    // Count any unreferenced/half-written capture files created right before a crash
    // (before `manifest.json` was atomically updated).
    if let Ok(rd) = fs::read_dir(&captures_dir) {
        for item in rd.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            if made_here("captures", &name) && !referenced.contains(&name) {
                unfinished += 1;
            }
        }
    }

    manifest.captures = kept_captures.iter().map(|c| c.entry.clone()).collect();

    let kept = kept_captures.len();
    let rec_word = if kept == 1 { "recording" } else { "recordings" };
    let notice = if let Some(take) = manifest.unfinished.first() {
        format!(
            "Recovered {kept} completed {rec_word}. Spot {} was interrupted. Its sweeps are saved separately. Measure that spot again.",
            take.spot_index.unwrap_or(1)
        )
    } else if unfinished > 0 {
        let unfin_phrase = if unfinished == 1 {
            "1 unfinished recording was skipped"
        } else {
            // Dynamically format below.
            ""
        };
        if unfin_phrase.is_empty() {
            format!(
                "Recovered {kept} completed {rec_word} after an unexpected stop ({unfinished} unfinished recordings were skipped). You can pick up where you left off."
            )
        } else {
            format!(
                "Recovered {kept} completed {rec_word} after an unexpected stop ({unfin_phrase}). You can pick up where you left off."
            )
        }
    } else {
        format!(
            "Recovered {kept} completed {rec_word} from an unfinished measurement. You can pick up where you left off."
        )
    };

    Ok(OpenedSession {
        session: Session {
            manifest,
            captures: kept_captures,
            calibration,
            decisions,
        },
        recovery_notice: Some(notice),
    })
}

const SETTINGS: [&str; 2] = ["decisions.json", "decisions-next.json"];

/// The 0° and 90° files under a work folder's `calibration/` that belong to
/// `meta`. Older work folders used fixed names, and a file there whose
/// original name the manifest does not list belonged to an earlier microphone.
fn calibration_files(meta: Option<&CalibrationManifest>) -> [Option<String>; 2] {
    let Some(m) = meta else {
        return [None, None];
    };
    if m.zero_deg_file.is_some() || m.ninety_deg_file.is_some() {
        return [m.zero_deg_file.clone(), m.ninety_deg_file.clone()];
    }
    [
        m.zero_deg_original_name
            .as_ref()
            .map(|_| CAL_0DEG_FILE.into()),
        m.ninety_deg_original_name
            .as_ref()
            .map(|_| CAL_90DEG_FILE.into()),
    ]
}

/// Crash-safe incremental writer used during live measurement (SPEC §5.5 Autosave).
///
/// One writer: it holds the archive's lock (`<file>.lock`), and only while
/// holding that takes the work folder's (`<file>.work/.lock`).
#[derive(Debug)]
pub struct AutosaveSession {
    target_path: PathBuf,
    work_dir: PathBuf,
    session: Session,
    work_lock: Option<SessionLock>,
    _packed_lock: SessionLock,
}

impl AutosaveSession {
    /// Begin a new autosaved measurement targeting `session_path`, creating `<session_path>.work/`.
    pub fn create(
        session_path: impl AsRef<Path>,
        manifest: Manifest,
    ) -> Result<Self, SessionError> {
        let target_path = session_path.as_ref().to_path_buf();
        let work_dir = work_dir_for(&target_path);
        fs::create_dir_all(work_dir.parent().unwrap())?;
        let packed = SessionLock::acquire(lock_path_for(&target_path))?;
        fs::create_dir(&work_dir)?;
        // A failed create leaves nothing behind.
        let made = (|| {
            let mut me = Self {
                work_lock: Self::init_dirs(&work_dir, None)?,
                target_path,
                work_dir: work_dir.clone(),
                session: Session::new(manifest),
                _packed_lock: packed,
            };
            if me.target_path.try_exists()? {
                return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
            }
            me.set_decisions(serde_json::json!({}))?;
            me.update_manifest(|_| {})?;
            Ok(me)
        })();
        if made.is_err() {
            sweep(&work_dir, |_, _| false);
            let _ = fs::remove_dir(&work_dir);
        }
        made
    }

    /// Resume an interrupted autosave directory (or unpack an existing `.flatfield` file)
    /// so measurement continues cleanly from the last complete capture.
    pub fn resume(session_path: impl AsRef<Path>) -> Result<(Self, OpenedSession), SessionError> {
        Self::resume_holding(session_path, None)
    }

    /// As [`Self::resume`], handed the archive's lock by the one who holds it.
    /// Nothing in the work folder changes until it has been read and checked whole.
    pub fn resume_holding(
        session_path: impl AsRef<Path>,
        packed: Option<SessionLock>,
    ) -> Result<(Self, OpenedSession), SessionError> {
        let target_path = session_path.as_ref().to_path_buf();
        let work_dir = work_dir_for(&target_path);
        let packed = match packed {
            Some(lock) => lock,
            None => SessionLock::acquire(lock_path_for(&target_path))?,
        };
        let recovering = work_dir.join("manifest.json").try_exists()?;
        let early_lock = recovering
            .then(|| SessionLock::acquire(work_dir.join(".lock")))
            .transpose()?;
        if !recovering {
            // Temporary files of a create that stopped before its first manifest.
            sweep(&work_dir, |_, name| {
                name.is_empty() || tmp_base(name).is_none()
            });
        }
        let opened = Session::open(&target_path)?;
        clear_leftovers(&target_path);
        let unpack = opened.recovery_notice.is_none();
        let captures_dir = work_dir.join("captures");
        let pending = &opened.session.manifest.unfinished;
        let mut valid_names: BTreeSet<_> = pending.iter().map(|c| c.file.clone()).collect();
        valid_names.extend(opened.session.captures.iter().map(|c| c.entry.file.clone()));
        let work_lock = if unpack {
            if !work_dir.try_exists()? {
                fs::create_dir(&work_dir)?;
            }
            // What a finished save left behind is cleared; a folder holding
            // anything else is not Flatfield's to unpack into.
            let lock = SessionLock::acquire(work_dir.join(".lock"))?;
            sweep(&work_dir, |_, name| name.is_empty());
            let foreign = fs::read_dir(&work_dir)?.flatten().any(|i| {
                let name = i.file_name();
                !(name == ".lock"
                    || (name == "captures" || name == "calibration")
                        && fs::read_dir(i.path()).is_ok_and(|mut d| d.next().is_none()))
            });
            if foreign {
                return Err(SessionError::Corrupt(format!(
                    "{} holds files Flatfield did not make. Move them out, then try again.",
                    work_dir.display()
                )));
            }
            let lock = Self::init_dirs(&work_dir, Some(lock))?;
            for cap in &opened.session.captures {
                let flac_path = captures_dir.join(&cap.entry.file);
                write_flac_file_sync(&flac_path, cap.entry.input_sample_rate_hz, &cap.samples)?;
            }
            lock
        } else {
            let lock = Self::init_dirs(&work_dir, early_lock)?;
            // Remove truncated or unreferenced recordings left by the crash.
            sweep(&work_dir, |sub, name| {
                name.is_empty()
                    || tmp_base(name).is_none() && (sub != "captures" || valid_names.contains(name))
            });
            lock
        };
        sync_dir(&captures_dir)?;

        let mut me = Self {
            target_path,
            work_dir,
            session: opened.session.clone(),
            work_lock,
            _packed_lock: packed,
        };
        if unpack || me.session.manifest.schema_version == 1 {
            me.set_decisions(opened.session.decisions.clone())?;
            me.set_calibration(opened.session.calibration.clone())?;
        }
        me.clear_other_calibrations();
        Ok((me, opened))
    }

    fn init_dirs(
        work_dir: &Path,
        held: Option<SessionLock>,
    ) -> Result<Option<SessionLock>, SessionError> {
        let lock = match held {
            Some(lock) => lock,
            None => SessionLock::acquire(work_dir.join(".lock"))?,
        };
        for name in ["captures", "calibration"] {
            fs::create_dir_all(work_dir.join(name))?;
        }
        sync_dir(work_dir)?;
        sync_dir(work_dir.parent().unwrap())?;
        Ok(Some(lock))
    }

    #[must_use]
    pub fn target_path(&self) -> &Path {
        &self.target_path
    }

    #[must_use]
    pub fn work_dir(&self) -> &Path {
        &self.work_dir
    }

    #[must_use]
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Path where a capture's `.flac` file lives inside the working directory.
    #[must_use]
    pub fn capture_path(&self, file_name: &str) -> PathBuf {
        self.work_dir.join("captures").join(file_name)
    }

    /// Store calibration files in `<work_dir>/calibration/` under new names, then
    /// name them in `manifest.json`, then remove the old ones: at every step the
    /// manifest names one microphone's whole set.
    pub fn set_calibration(
        &mut self,
        calibration: Option<CalibrationCopy>,
    ) -> Result<(), SessionError> {
        let cal_dir = self.work_dir.join("calibration");
        let mut meta = calibration.as_ref().map(CalibrationCopy::to_manifest);
        if let (Some(cal), Some(m)) = (&calibration, &mut meta) {
            let files = [
                (&cal.zero_deg, &mut m.zero_deg_file, "0deg"),
                (&cal.ninety_deg, &mut m.ninety_deg_file, "90deg"),
            ];
            for (file, name, deg) in files {
                let Some(file) = file else { continue };
                let fresh = (1..)
                    .map(|n| format!("cal-{deg}-{n}.txt"))
                    .find(|f| !cal_dir.join(f).exists())
                    .unwrap();
                write_bytes_atomic(&cal_dir.join(&fresh), file.raw_text.as_bytes())?;
                *name = Some(fresh);
            }
        }
        // On a failure the files no manifest names are cleared later: the
        // manifest may have been published before its folder sync failed.
        self.update_manifest(|m| m.calibration = meta)?;
        self.session.calibration = calibration;
        self.clear_other_calibrations();
        Ok(())
    }

    /// Remove calibration files the manifest does not name.
    fn clear_other_calibrations(&self) {
        let keep = calibration_files(self.session.manifest.calibration.as_ref());
        sweep(&self.work_dir, |sub, name| {
            name.is_empty() || sub != "calibration" || keep.iter().flatten().any(|k| k == name)
        });
    }

    /// Save settings and the score of the solve that used them in one step.
    pub fn set_scored_decisions(
        &mut self,
        decisions: serde_json::Value,
        error_db: Option<f64>,
    ) -> Result<(), SessionError> {
        let slot = !self.session.manifest.alternate_settings;
        self.write_settings(slot, &decisions)?;
        self.update_manifest(|m| {
            m.alternate_settings = slot;
            m.error_db = error_db;
        })?;
        self.session.decisions = decisions;
        Ok(())
    }

    /// Write settings on their own, for example on leaving Review.
    pub fn set_decisions(&mut self, decisions: serde_json::Value) -> Result<(), SessionError> {
        self.write_settings(self.session.manifest.alternate_settings, &decisions)?;
        self.session.decisions = decisions;
        Ok(())
    }

    fn write_settings(&self, slot: bool, value: &serde_json::Value) -> Result<(), SessionError> {
        let path = self.work_dir.join(SETTINGS[slot as usize]);
        write_bytes_atomic(&path, &to_pretty_json_bytes(value)?)
    }

    /// Publish one complete checkpoint. On a failed write keep the last in-memory version.
    pub fn update_manifest(&mut self, f: impl FnOnce(&mut Manifest)) -> Result<(), SessionError> {
        let mut m = self.session.manifest.clone();
        f(&mut m);
        m.schema_version = m.schema_version.max(CURRENT_SCHEMA_VERSION);
        m.updated_at = now_utc_iso8601();
        let path = self.work_dir.join("manifest.json");
        write_bytes_atomic(&path, &to_pretty_json_bytes(&m)?)?;
        self.session.manifest = m;
        Ok(())
    }

    fn write_fresh(&self, entry: &mut CaptureEntry, pcm: &[f32]) -> Result<PathBuf, SessionError> {
        if entry.file.is_empty() {
            entry.file = capture_filename(
                entry.kind,
                entry.spot_index,
                &entry.target_label,
                entry.take,
            );
        }
        validate_flat_filename(&entry.file, "capture")?;
        let base = entry.file.clone();
        let mut generation = 1;
        while self.capture_path(&entry.file).try_exists()? {
            entry.file = format!("g{generation}-{base}");
            generation += 1;
        }
        let path = self.capture_path(&entry.file);
        write_flac_file_sync(&path, entry.input_sample_rate_hz, pcm)?;
        Ok(path)
    }

    /// An individually complete recording (room noise or a close-mic sweep).
    pub fn record_capture(
        &mut self,
        mut entry: CaptureEntry,
        samples: &[f32],
    ) -> Result<PathBuf, SessionError> {
        let path = self.write_fresh(&mut entry, samples)?;
        let old = self.session.captures.iter().position(|c| {
            let e = &c.entry;
            e.kind == entry.kind
                && e.spot_index == entry.spot_index
                && e.take == entry.take
                && e.target_label == entry.target_label
        });
        let quantized_samples: Vec<f32> = samples
            .iter()
            .copied()
            .map(|s| crate::flac_io::i24_to_f32(crate::flac_io::f32_to_i24(s)))
            .collect();
        let cap = SessionCapture::new(entry.clone(), quantized_samples);
        self.update_manifest(|m| {
            if let Some(i) = old {
                m.captures.remove(i);
            }
            m.captures.push(entry);
        })?;
        if let Some(i) = old {
            let old = self.session.captures.remove(i);
            let _ = fs::remove_file(self.capture_path(&old.entry.file));
        }
        self.session.captures.push(cap);
        Ok(path)
    }

    /// Durably record a sweep without counting it toward a completed spot.
    /// The first sweep of a run drops the sweeps of any earlier run that did not
    /// finish (one run at a time), so `unfinished` only ever holds the last run.
    pub fn stage_sweep(&mut self, q: &mut SessionCapture, first: bool) -> Result<(), SessionError> {
        self.write_fresh(&mut q.entry, &q.samples)?;
        let ended = if first {
            std::mem::take(&mut self.session.manifest.unfinished)
        } else {
            Vec::new()
        };
        let published = self.update_manifest(|m| {
            if let Some(input) = &mut m.devices.input {
                input.actual_sample_rate_hz = q.entry.input_sample_rate_hz;
            }
            if let Some(output) = &mut m.devices.output {
                output.actual_sample_rate_hz = q.entry.output_sample_rate_hz;
            }
            m.unfinished.push(q.entry.clone());
        });
        if published.is_err() {
            self.session.manifest.unfinished = ended;
            return published;
        }
        for entry in ended {
            let _ = fs::remove_file(self.capture_path(&entry.file));
        }
        Ok(())
    }

    /// Promote the finished rounds and their settings with a single manifest rename.
    pub fn complete_spot(
        &mut self,
        spot_index: usize,
        new: Vec<SessionCapture>,
        settings: serde_json::Value,
        error_db: Option<f64>,
    ) -> Result<(), SessionError> {
        let is_spot_sweep = |e: &CaptureEntry| {
            e.spot_index == Some(spot_index)
                && matches!(
                    e.kind,
                    CaptureKind::ChannelSweep | CaptureKind::TogetherSweep
                )
        };
        let slot = !self.session.manifest.alternate_settings;
        self.write_settings(slot, &settings)?;
        self.update_manifest(|m| {
            m.captures.retain(|e| !is_spot_sweep(e));
            m.unfinished.retain(|e| !is_spot_sweep(e));
            m.captures.extend(new.iter().map(|c| c.entry.clone()));
            m.alternate_settings = slot;
            m.error_db = error_db;
        })?;
        let dir = self.work_dir.join("captures");
        let captures = &mut self.session.captures;
        for cap in captures.extract_if(.., |c| is_spot_sweep(&c.entry)) {
            let _ = fs::remove_file(dir.join(cap.entry.file));
        }
        captures.extend(new);
        self.session.decisions = settings;
        Ok(())
    }

    /// Replace the sweeps of one spot from a batch.
    pub fn replace_spot_captures(
        &mut self,
        spot_index: usize,
        captures: Vec<(CaptureEntry, Vec<f32>)>,
    ) -> Result<(), SessionError> {
        let mut new = Vec::with_capacity(captures.len());
        for (entry, samples) in captures {
            let quantized: Vec<f32> = samples
                .iter()
                .map(|&s| crate::flac_io::i24_to_f32(crate::flac_io::f32_to_i24(s)))
                .collect();
            let mut cap = SessionCapture::new(entry, quantized);
            self.stage_sweep(&mut cap, new.is_empty())?;
            new.push(cap);
        }
        let settings = self.session.decisions.clone();
        self.complete_spot(spot_index, new, settings, self.session.manifest.error_db)
    }

    /// Pack every finished spot into the `.flatfield` file; sweeps of a run that
    /// did not finish are left out (that spot keeps what it had). After packing,
    /// retire the manifest first so interrupted cleanup can never shadow the archive.
    ///
    /// A file that took the archive's name meanwhile and is not this session
    /// stays: the archive then goes to the next free name, which is returned.
    /// Only files this writer made are removed; the folder stays if it holds others.
    pub fn finish(mut self) -> Result<PathBuf, SessionError> {
        let saved = self.session.publish(&self.target_path)?;
        fs::remove_file(self.work_dir.join("manifest.json"))?;
        sync_dir(&self.work_dir)?;
        sweep(&self.work_dir, |_, _| false);
        self.work_lock.take();
        let _ = fs::remove_dir(&self.work_dir);
        sync_dir(self.work_dir.parent().unwrap())?;
        Ok(saved)
    }
}
