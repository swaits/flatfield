//! Saving, opening, crash-safe autosave, and Share-for-support export for `.flatfield` files.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{BufWriter, Cursor, Read, Write};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::flac_io::{decode_flac_24bit, encode_flac_24bit, write_flac_file_sync};
use crate::model::{
    CURRENT_SCHEMA_VERSION, CalibrationCopy, CalibrationFile, CalibrationManifest, CaptureEntry,
    CaptureKind, ExportRecord, Manifest, OpenedSession, Session, SessionCapture, SessionError,
    SupportExportOptions, SupportSummary, VerifyRun, VerifyRunMeta, capture_filename,
    now_utc_iso8601,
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

fn tmp_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".tmp");
    PathBuf::from(os)
}

fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    {
        if let Ok(d) = File::open(dir) {
            let _ = d.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

fn write_bytes_atomic(path: &Path, bytes: &[u8]) -> Result<(), SessionError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let tmp = tmp_path_for(path);
    {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    if let Some(parent) = path.parent() {
        sync_dir(parent);
    }
    Ok(())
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

fn parse_manifest_bytes(bytes: &[u8]) -> Result<Manifest, SessionError> {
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
    let manifest: Manifest = serde_json::from_slice(bytes)?;
    Ok(manifest)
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
        m.captures = self.captures.iter().map(|c| c.entry.clone()).collect();
        m.calibration = self.calibration.as_ref().map(CalibrationCopy::to_manifest);
        m
    }

    /// Save this session atomically as a `.flatfield` zip archive at `path`.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), SessionError> {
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
        let mut seen_verify = BTreeSet::new();
        for run in &self.verify_runs {
            for cap in &run.captures {
                if !seen_verify.insert(cap.entry.file.clone()) {
                    return Err(SessionError::Corrupt(format!(
                        "Two verify recordings use the same file name ({}); give each verify run its own name.",
                        cap.entry.file
                    )));
                }
            }
        }
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let tmp = tmp_path_for(path);
        let file = File::create(&tmp)?;
        let mut zip = ZipWriter::new(BufWriter::new(file));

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

        zip.add_directory("exports/", deflated)?;
        for exp in &self.exports {
            validate_flat_filename(&exp.id, "export id")?;
            zip.start_file(format!("exports/{}.json", exp.id), deflated)?;
            zip.write_all(&to_pretty_json_bytes(exp)?)?;
        }

        zip.add_directory("verify/", deflated)?;
        for run in &self.verify_runs {
            validate_flat_filename(&run.id, "verify id")?;
            let meta = VerifyRunMeta {
                id: run.id.clone(),
                verified_at: run.verified_at.clone(),
                export_id: run.export_id.clone(),
                notes: run.notes.clone(),
                summary: run.summary.clone(),
                captures: run.captures.iter().map(|c| c.entry.clone()).collect(),
            };
            zip.start_file(format!("verify/{}.json", run.id), deflated)?;
            zip.write_all(&to_pretty_json_bytes(&meta)?)?;

            for cap in &run.captures {
                validate_flat_filename(&cap.entry.file, "verify capture")?;
                let mut flac_buf = Cursor::new(Vec::new());
                encode_flac_24bit(&mut flac_buf, cap.entry.input_sample_rate_hz, &cap.samples)?;
                zip.start_file(format!("verify/{}", cap.entry.file), stored)?;
                zip.write_all(flac_buf.get_ref())?;
            }
        }

        let mut buf_writer = zip.finish()?;
        buf_writer.flush()?;
        let file = buf_writer.into_inner().map_err(|e| e.into_error())?;
        file.sync_all()?;
        drop(file);

        fs::rename(&tmp, path)?;
        if let Some(parent) = path.parent() {
            sync_dir(parent);
        }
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
        if work.is_dir() {
            return open_work_dir(&work);
        }
        open_zip_file(path)
    }

    /// Describe what [`Session::export_for_support`] will include and strip.
    #[must_use]
    pub fn describe_support_export(&self, opts: &SupportExportOptions) -> SupportSummary {
        let main_noise = self
            .captures
            .iter()
            .filter(|c| c.entry.kind == CaptureKind::NoiseFloor)
            .count();
        let verify_noise: usize = self
            .verify_runs
            .iter()
            .map(|r| {
                r.captures
                    .iter()
                    .filter(|c| c.entry.kind == CaptureKind::NoiseFloor)
                    .count()
            })
            .sum();
        let noise_removed = main_noise + verify_noise;
        let sweeps_kept = self.captures.len().saturating_sub(main_noise);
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

        for run in &mut copy.verify_runs {
            run.captures
                .retain(|c| c.entry.kind != CaptureKind::NoiseFloor);
            if !opts.include_notes {
                run.notes.clear();
            }
        }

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

fn read_zip_bytes(
    archive: &mut ZipArchive<File>,
    name: &str,
) -> Result<Option<Vec<u8>>, SessionError> {
    match archive.by_name(name) {
        Ok(mut entry) => {
            let mut buf = Vec::with_capacity(entry.size() as usize);
            entry.read_to_end(&mut buf)?;
            Ok(Some(buf))
        }
        Err(zip::result::ZipError::FileNotFound) => Ok(None),
        Err(e) => Err(SessionError::Zip(e)),
    }
}

fn open_zip_file(path: &Path) -> Result<OpenedSession, SessionError> {
    let file = File::open(path)?;
    let mut archive = ZipArchive::new(file)?;

    let manifest_bytes = read_zip_bytes(&mut archive, "manifest.json")?.ok_or_else(|| {
        SessionError::Corrupt("This .flatfield file is missing manifest.json.".to_string())
    })?;
    let manifest = parse_manifest_bytes(&manifest_bytes)?;

    let decisions = match read_zip_bytes(&mut archive, "decisions.json")? {
        Some(bytes) => serde_json::from_slice(&bytes)?,
        None => serde_json::json!({}),
    };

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
        let (rate, samples) = decode_flac_24bit(&bytes)?;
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

    let all_names: Vec<String> = archive
        .file_names()
        .map(|r| r.map(|c| c.into_owned()))
        .collect::<Result<_, _>>()?;

    let mut export_names: Vec<String> = all_names
        .iter()
        .filter(|n| n.starts_with("exports/") && n.ends_with(".json"))
        .cloned()
        .collect();
    export_names.sort();

    let mut exports = Vec::with_capacity(export_names.len());
    for name in export_names {
        let rel = &name["exports/".len()..];
        validate_flat_filename(rel, "export")?;
        if let Some(bytes) = read_zip_bytes(&mut archive, &name)? {
            exports.push(serde_json::from_slice::<ExportRecord>(&bytes)?);
        }
    }

    let mut verify_json_names: Vec<String> = all_names
        .iter()
        .filter(|n| n.starts_with("verify/") && n.ends_with(".json"))
        .cloned()
        .collect();
    verify_json_names.sort();

    let mut verify_runs = Vec::with_capacity(verify_json_names.len());
    for name in verify_json_names {
        let rel = &name["verify/".len()..];
        validate_flat_filename(rel, "verify metadata")?;
        let Some(bytes) = read_zip_bytes(&mut archive, &name)? else {
            continue;
        };
        let meta: VerifyRunMeta = serde_json::from_slice(&bytes)?;
        let mut run_caps = Vec::with_capacity(meta.captures.len());
        for entry in meta.captures {
            validate_flat_filename(&entry.file, "verify capture")?;
            let cap_path = format!("verify/{}", entry.file);
            let flac_bytes = read_zip_bytes(&mut archive, &cap_path)?.ok_or_else(|| {
                SessionError::Corrupt(format!("Missing verify capture in archive: {cap_path}"))
            })?;
            let (rate, samples) = decode_flac_24bit(&flac_bytes)?;
            if rate != entry.input_sample_rate_hz {
                return Err(SessionError::Corrupt(format!(
                    "Verify capture sample rate mismatch in {cap_path}: {rate} vs {}",
                    entry.input_sample_rate_hz
                )));
            }
            run_caps.push(SessionCapture { entry, samples });
        }
        verify_runs.push(VerifyRun {
            id: meta.id,
            verified_at: meta.verified_at,
            export_id: meta.export_id,
            notes: meta.notes,
            summary: meta.summary,
            captures: run_caps,
        });
    }

    Ok(OpenedSession {
        session: Session {
            manifest,
            captures,
            calibration,
            decisions,
            exports,
            verify_runs,
        },
        recovery_notice: None,
    })
}

fn open_work_dir(work_dir: &Path) -> Result<OpenedSession, SessionError> {
    let manifest_path = work_dir.join("manifest.json");
    let manifest_tmp = tmp_path_for(&manifest_path);
    let manifest_bytes = if manifest_path.is_file() {
        fs::read(&manifest_path)?
    } else if manifest_tmp.is_file() {
        fs::read(&manifest_tmp)?
    } else {
        return Err(SessionError::Corrupt(
            "Autosave folder is missing manifest.json.".to_string(),
        ));
    };

    let mut manifest = parse_manifest_bytes(&manifest_bytes)?;

    let decisions_path = work_dir.join("decisions.json");
    let decisions = fs::read(&decisions_path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| serde_json::json!({}));

    let cal_dir = work_dir.join("calibration");
    let zero_raw = fs::read_to_string(cal_dir.join(CAL_0DEG_FILE)).ok();
    let ninety_raw = fs::read_to_string(cal_dir.join(CAL_90DEG_FILE)).ok();
    let calibration = build_calibration_copy(manifest.calibration.as_ref(), zero_raw, ninety_raw);

    let captures_dir = work_dir.join("captures");
    let mut referenced = BTreeSet::new();
    let mut kept_captures = Vec::with_capacity(manifest.captures.len());
    let mut unfinished = 0usize;

    for entry in &manifest.captures {
        if validate_flat_filename(&entry.file, "capture").is_err() {
            unfinished += 1;
            continue;
        }
        referenced.insert(entry.file.clone());
        let cap_path = captures_dir.join(&entry.file);
        match fs::read(&cap_path).map_err(SessionError::Io).and_then(|b| {
            let (rate, samples) = decode_flac_24bit(&b)?;
            if rate != entry.input_sample_rate_hz {
                return Err(SessionError::Corrupt("rate mismatch".to_string()));
            }
            Ok(samples)
        }) {
            Ok(samples) => kept_captures.push(SessionCapture {
                entry: entry.clone(),
                samples,
            }),
            Err(_) => {
                unfinished += 1;
            }
        }
    }

    // Count any unreferenced/half-written capture files created right before a crash
    // (before `manifest.json` was atomically updated).
    if let Ok(rd) = fs::read_dir(&captures_dir) {
        for item in rd.flatten() {
            let name = item.file_name().to_string_lossy().into_owned();
            if !referenced.contains(&name) {
                unfinished += 1;
            }
        }
    }

    manifest.captures = kept_captures.iter().map(|c| c.entry.clone()).collect();

    let mut exports = Vec::new();
    if let Ok(rd) = fs::read_dir(work_dir.join("exports")) {
        let mut paths: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
            .collect();
        paths.sort();
        for p in paths {
            if let Ok(bytes) = fs::read(&p)
                && let Ok(exp) = serde_json::from_slice::<ExportRecord>(&bytes)
            {
                exports.push(exp);
            }
        }
    }

    let mut verify_runs = Vec::new();
    let verify_dir = work_dir.join("verify");
    if let Ok(rd) = fs::read_dir(&verify_dir) {
        let mut paths: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
            .collect();
        paths.sort();
        for p in paths {
            let Ok(bytes) = fs::read(&p) else { continue };
            let Ok(meta) = serde_json::from_slice::<VerifyRunMeta>(&bytes) else {
                continue;
            };
            let mut run_caps = Vec::new();
            let mut all_ok = true;
            for entry in meta.captures {
                if validate_flat_filename(&entry.file, "verify capture").is_err() {
                    all_ok = false;
                    break;
                }
                match fs::read(verify_dir.join(&entry.file))
                    .map_err(SessionError::Io)
                    .and_then(|b| decode_flac_24bit(&b))
                {
                    Ok((rate, samples)) if rate == entry.input_sample_rate_hz => {
                        run_caps.push(SessionCapture { entry, samples });
                    }
                    _ => {
                        all_ok = false;
                        break;
                    }
                }
            }
            if all_ok {
                verify_runs.push(VerifyRun {
                    id: meta.id,
                    verified_at: meta.verified_at,
                    export_id: meta.export_id,
                    notes: meta.notes,
                    summary: meta.summary,
                    captures: run_caps,
                });
            }
        }
    }

    let kept = kept_captures.len();
    let rec_word = if kept == 1 { "recording" } else { "recordings" };
    let notice = if unfinished > 0 {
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
            exports,
            verify_runs,
        },
        recovery_notice: Some(notice),
    })
}

/// Crash-safe incremental writer used during live measurement (SPEC §5.5 Autosave).
#[derive(Debug)]
pub struct AutosaveSession {
    target_path: PathBuf,
    work_dir: PathBuf,
    session: Session,
}

impl AutosaveSession {
    /// Begin a new autosaved measurement targeting `session_path`, creating `<session_path>.work/`.
    pub fn create(
        session_path: impl AsRef<Path>,
        manifest: Manifest,
    ) -> Result<Self, SessionError> {
        let target_path = session_path.as_ref().to_path_buf();
        let work_dir = work_dir_for(&target_path);
        if work_dir.exists() {
            fs::remove_dir_all(&work_dir)?;
        }
        Self::init_dirs(&work_dir)?;

        let session = Session::new(manifest);
        let me = Self {
            target_path,
            work_dir,
            session,
        };
        me.persist_manifest_and_decisions()?;
        Ok(me)
    }

    /// Resume an interrupted autosave directory (or unpack an existing `.flatfield` file)
    /// so measurement continues cleanly from the last complete capture.
    pub fn resume(session_path: impl AsRef<Path>) -> Result<(Self, OpenedSession), SessionError> {
        let target_path = session_path.as_ref().to_path_buf();
        let work_dir = work_dir_for(&target_path);
        let opened = Session::open(&target_path)?;

        Self::init_dirs(&work_dir)?;
        let captures_dir = work_dir.join("captures");

        // Ensure every kept capture exists as a valid .flac in `<work_dir>/captures/`
        // (covers both resuming `.work/` and unpacking an already-finished `.flatfield` zip).
        let mut valid_names = BTreeSet::new();
        for cap in &opened.session.captures {
            validate_flat_filename(&cap.entry.file, "capture")?;
            valid_names.insert(cap.entry.file.clone());
            let flac_path = captures_dir.join(&cap.entry.file);
            if !flac_path.is_file() {
                write_flac_file_sync(&flac_path, cap.entry.input_sample_rate_hz, &cap.samples)?;
            }
        }

        // Remove any truncated or unreferenced files left behind by the crash.
        if let Ok(rd) = fs::read_dir(&captures_dir) {
            for item in rd.flatten() {
                let name = item.file_name().to_string_lossy().into_owned();
                if !valid_names.contains(&name) {
                    let _ = fs::remove_file(item.path());
                }
            }
        }
        sync_dir(&captures_dir);

        let mut me = Self {
            target_path,
            work_dir,
            session: opened.session.clone(),
        };
        if let Some(cal) = opened.session.calibration.clone() {
            me.set_calibration(Some(cal))?;
        }
        me.persist_manifest_and_decisions()?;
        me.persist_exports_and_verify()?;
        Ok((me, opened))
    }

    fn init_dirs(work_dir: &Path) -> Result<(), SessionError> {
        fs::create_dir_all(work_dir.join("captures"))?;
        fs::create_dir_all(work_dir.join("calibration"))?;
        fs::create_dir_all(work_dir.join("exports"))?;
        fs::create_dir_all(work_dir.join("verify"))?;
        sync_dir(work_dir);
        Ok(())
    }

    /// Write export records and verify history into the work dir, so a second
    /// crash after [`Self::resume`] cannot lose them (they otherwise live only
    /// in memory until [`Self::finish`]).
    fn persist_exports_and_verify(&self) -> Result<(), SessionError> {
        for exp in &self.session.exports {
            validate_flat_filename(&exp.id, "export id")?;
            write_bytes_atomic(
                &self
                    .work_dir
                    .join("exports")
                    .join(format!("{}.json", exp.id)),
                &to_pretty_json_bytes(exp)?,
            )?;
        }
        for run in &self.session.verify_runs {
            validate_flat_filename(&run.id, "verify id")?;
            let meta = VerifyRunMeta {
                id: run.id.clone(),
                verified_at: run.verified_at.clone(),
                export_id: run.export_id.clone(),
                notes: run.notes.clone(),
                summary: run.summary.clone(),
                captures: run.captures.iter().map(|c| c.entry.clone()).collect(),
            };
            write_bytes_atomic(
                &self
                    .work_dir
                    .join("verify")
                    .join(format!("{}.json", run.id)),
                &to_pretty_json_bytes(&meta)?,
            )?;
            for cap in &run.captures {
                validate_flat_filename(&cap.entry.file, "verify capture")?;
                write_flac_file_sync(
                    &self.work_dir.join("verify").join(&cap.entry.file),
                    cap.entry.input_sample_rate_hz,
                    &cap.samples,
                )?;
            }
        }
        Ok(())
    }

    fn persist_manifest_and_decisions(&self) -> Result<(), SessionError> {
        let manifest = self.session.synced_manifest();
        write_bytes_atomic(
            &self.work_dir.join("manifest.json"),
            &to_pretty_json_bytes(&manifest)?,
        )?;
        write_bytes_atomic(
            &self.work_dir.join("decisions.json"),
            &to_pretty_json_bytes(&self.session.decisions)?,
        )?;
        Ok(())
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

    /// Store calibration files durably in `<work_dir>/calibration/` and update `manifest.json`.
    pub fn set_calibration(
        &mut self,
        calibration: Option<CalibrationCopy>,
    ) -> Result<(), SessionError> {
        let cal_dir = self.work_dir.join("calibration");
        let p0 = cal_dir.join(CAL_0DEG_FILE);
        let p90 = cal_dir.join(CAL_90DEG_FILE);
        let _ = fs::remove_file(&p0);
        let _ = fs::remove_file(&p90);

        if let Some(cal) = &calibration {
            if let Some(z) = &cal.zero_deg {
                write_bytes_atomic(&p0, z.raw_text.as_bytes())?;
            }
            if let Some(n) = &cal.ninety_deg {
                write_bytes_atomic(&p90, n.raw_text.as_bytes())?;
            }
        }
        self.session.set_calibration(calibration);
        self.session.manifest.updated_at = now_utc_iso8601();
        let manifest = self.session.synced_manifest();
        write_bytes_atomic(
            &self.work_dir.join("manifest.json"),
            &to_pretty_json_bytes(&manifest)?,
        )
    }

    /// Update `decisions.json` durably in the working directory.
    pub fn set_decisions(&mut self, decisions: serde_json::Value) -> Result<(), SessionError> {
        self.session.decisions = decisions;
        write_bytes_atomic(
            &self.work_dir.join("decisions.json"),
            &to_pretty_json_bytes(&self.session.decisions)?,
        )
    }

    /// Update manifest metadata (e.g. devices, level, spots, notes) durably in `manifest.json`.
    pub fn update_manifest(&mut self, f: impl FnOnce(&mut Manifest)) -> Result<(), SessionError> {
        f(&mut self.session.manifest);
        self.session.manifest.updated_at = now_utc_iso8601();
        let manifest = self.session.synced_manifest();
        write_bytes_atomic(
            &self.work_dir.join("manifest.json"),
            &to_pretty_json_bytes(&manifest)?,
        )
    }

    /// Write one capture's 24-bit FLAC file, `fsync` it, and atomically update `manifest.json`.
    /// Returns the path of the written `.flac` file in `<work_dir>/captures/`.
    pub fn record_capture(
        &mut self,
        mut entry: CaptureEntry,
        samples: &[f32],
    ) -> Result<PathBuf, SessionError> {
        if entry.file.is_empty() {
            entry.file = capture_filename(
                entry.kind,
                entry.spot_index,
                &entry.target_label,
                entry.take,
            );
        }
        validate_flat_filename(&entry.file, "capture")?;

        let captures_dir = self.work_dir.join("captures");
        let flac_path = captures_dir.join(&entry.file);
        write_flac_file_sync(&flac_path, entry.input_sample_rate_hz, samples)?;
        sync_dir(&captures_dir);

        // Store the exact quantized samples in memory so `self.session` matches what is on disk.
        let quantized_samples: Vec<f32> = samples
            .iter()
            .copied()
            .map(|s| crate::flac_io::i24_to_f32(crate::flac_io::f32_to_i24(s)))
            .collect();
        let cap = SessionCapture::new(entry.clone(), quantized_samples);

        if let Some(pos) = self
            .session
            .captures
            .iter()
            .position(|c| c.entry.file == entry.file)
        {
            self.session.captures[pos] = cap;
        } else {
            self.session.captures.push(cap);
        }

        self.session.manifest.updated_at = now_utc_iso8601();
        let manifest = self.session.synced_manifest();
        write_bytes_atomic(
            &self.work_dir.join("manifest.json"),
            &to_pretty_json_bytes(&manifest)?,
        )?;
        Ok(flac_path)
    }

    /// Replace every sweep capture of spot `spot_index` (channel and together sweeps)
    /// with `captures`, as a whole: a finished measurement of a spot is the only thing
    /// that counts for it, so takes from an earlier run never mix with a new one. The
    /// new files are written first, then `manifest.json` (one atomic write), then the
    /// earlier run's files no longer listed are removed.
    pub fn replace_spot_captures(
        &mut self,
        spot_index: usize,
        captures: Vec<(CaptureEntry, Vec<f32>)>,
    ) -> Result<(), SessionError> {
        let is_spot_sweep = |e: &CaptureEntry| {
            e.spot_index == Some(spot_index)
                && matches!(
                    e.kind,
                    CaptureKind::ChannelSweep | CaptureKind::TogetherSweep
                )
        };
        let captures_dir = self.work_dir.join("captures");
        let mut new = Vec::with_capacity(captures.len());
        for (mut entry, samples) in captures {
            if entry.file.is_empty() {
                entry.file = capture_filename(
                    entry.kind,
                    entry.spot_index,
                    &entry.target_label,
                    entry.take,
                );
            }
            validate_flat_filename(&entry.file, "capture")?;
            write_flac_file_sync(
                &captures_dir.join(&entry.file),
                entry.input_sample_rate_hz,
                &samples,
            )?;
            let quantized: Vec<f32> = samples
                .iter()
                .map(|&s| crate::flac_io::i24_to_f32(crate::flac_io::f32_to_i24(s)))
                .collect();
            new.push(SessionCapture::new(entry, quantized));
        }
        sync_dir(&captures_dir);
        let old: Vec<String> = self
            .session
            .captures
            .iter()
            .filter(|c| is_spot_sweep(&c.entry))
            .map(|c| c.entry.file.clone())
            .collect();
        let new_files: BTreeSet<String> = new.iter().map(|c| c.entry.file.clone()).collect();
        self.session
            .captures
            .retain(|c| !is_spot_sweep(&c.entry) && !new_files.contains(&c.entry.file));
        self.session.captures.extend(new);
        self.session.manifest.updated_at = now_utc_iso8601();
        let manifest = self.session.synced_manifest();
        write_bytes_atomic(
            &self.work_dir.join("manifest.json"),
            &to_pretty_json_bytes(&manifest)?,
        )?;
        for file in old.iter().filter(|f| !new_files.contains(*f)) {
            let _ = fs::remove_file(captures_dir.join(file));
        }
        sync_dir(&captures_dir);
        Ok(())
    }

    /// Package the working directory into the final `.flatfield` zip, `fsync` it, and remove `.work/`.
    pub fn finish(self) -> Result<PathBuf, SessionError> {
        self.session.save(&self.target_path)?;
        if self.work_dir.exists() {
            fs::remove_dir_all(&self.work_dir)?;
            if let Some(parent) = self.work_dir.parent() {
                sync_dir(parent);
            }
        }
        Ok(self.target_path)
    }
}
