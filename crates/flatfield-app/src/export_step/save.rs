//! Writing every format into the chosen folder, and the numbers the saved files carry.

use super::*;

/// Write every app's files, check each, then write the web pages and the README. Runs off
/// the UI thread.
pub(crate) fn run_save(job: SaveJob) -> SaveOutcome {
    let started = Instant::now();
    std::thread::sleep(job.delay);
    let root = job.root;
    let mut problems = Vec::new();
    let app_folders: Vec<&str> = job.apps.iter().map(|a| a.folder_name.as_str()).collect();
    let (mut listed, blocked) = remove_previous_files(&root, &app_folders, &mut problems);
    let mut results = Vec::with_capacity(job.apps.len());
    // One section per app, put after the opening once it is known what saved.
    let mut readme = String::new();
    let mut page_apps: Vec<site::App> = Vec::with_capacity(job.apps.len());
    let name = job.curve.name();
    let file_name = flatfield_export::export_name(&job.device, name);
    let mut any_saved = false;
    let mut easyeffects_preset = None;

    for app in job.apps {
        let dir = root.join(&app.folder_name);
        readme.push_str(&format!(
            "\n## {}\n\nWhat it is: {}.\n\n{}.\n\n",
            app.folder_name,
            plain_profile_description(&app.profile),
            app.closeness,
        ));
        let speaker = job.speaker.as_ref();
        let low_ends = written_low_ends(job.high_pass.as_ref(), &app.correction, speaker);
        let correction =
            flatfield_export::with_output_gain(&app.correction, &app.profile, &low_ends, speaker);
        let exported = if blocked.contains(&app.folder_name) {
            Err(
                "An earlier file in this folder could not be set aside, so it was not overwritten."
                    .to_string(),
            )
        } else {
            flatfield_export::export_preset(
                &correction,
                &app.profile,
                &dir,
                Some(&file_name),
                &low_ends,
                speaker,
            )
            .map_err(|e| match e {
                ExportError::UnsupportedCorrection { reason, .. } => reason,
                other => other.to_string(),
            })
        };
        let (outcome, saved_page) = match exported {
            Ok(written) => {
                any_saved = true;
                let verification = flatfield_export::verify_with_high_pass(
                    &correction,
                    &app.profile,
                    &written,
                    &low_ends,
                )
                .map_err(|e| e.to_string());
                let mut one_eq_files = Vec::new();
                let mut verification_all = verification.clone();
                if let Some(one) = &app.one_eq {
                    let one_low_ends = written_low_ends(job.high_pass.as_ref(), one, speaker);
                    let one = flatfield_export::with_output_gain(
                        one,
                        &app.profile,
                        &one_low_ends,
                        speaker,
                    );
                    let one_check = flatfield_export::export_one_eq_preset(
                        &one,
                        &app.profile,
                        &dir,
                        Some(&file_name),
                        &one_low_ends,
                    )
                    .and_then(|files| {
                        one_eq_files = files;
                        flatfield_export::verify_with_high_pass(
                            &one,
                            &app.profile,
                            &one_eq_files,
                            &one_low_ends,
                        )
                    })
                    .map_err(|e| e.to_string());
                    verification_all = one_check.and_then(|one_report| {
                        verification.clone().map(|report| {
                            let passed = report.passed && one_report.passed;
                            let mut worst = if report
                                .max_error_db
                                .total_cmp(&one_report.max_error_db)
                                .is_lt()
                            {
                                one_report
                            } else {
                                report
                            };
                            worst.passed = passed;
                            worst
                        })
                    });
                }
                let sheet = site::sheet(&correction, &app.profile, &written, Some(&file_name));
                if app.profile.format == FormatId::Easyeffects {
                    easyeffects_preset = written
                        .first()
                        .and_then(|f| f.file_name())
                        .map(|f| (app.folder_name.clone(), f.to_string_lossy().into_owned()));
                }
                let both_kinds = !one_eq_files.is_empty();
                let written_files: Vec<_> = written.into_iter().chain(one_eq_files).collect();
                let page_files = written_files
                    .iter()
                    .filter_map(|f| f.file_name())
                    .map(|f| f.to_string_lossy().into_owned())
                    .collect();
                let rels: Vec<_> = written_files
                    .iter()
                    .map(|f| f.strip_prefix(&root).unwrap_or(f).display().to_string())
                    .collect();
                readme.push_str(&format!(
                    "Files:\n- {name}: {} (check: {})\n",
                    rels.iter()
                        .map(|r| format!("`{r}`"))
                        .collect::<Vec<_>>()
                        .join(", "),
                    plain_verification_text(&verification),
                ));
                if both_kinds {
                    readme.push_str(&format!("\n{WHICH_KIND}\n"));
                }
                for rel in rels {
                    record_hashed_file(&root, &rel, &mut listed);
                }
                let check_note = plain_verification_text(&verification_all);
                let steps_note =
                    format!("The steps below use your measured **{name}** target curve.");
                let instructions_markdown = sheet.to_markdown();
                readme.push_str(&format!("\nCheck: {check_note}.\n\n{steps_note}\n\n"));
                readme.push_str(&demote_headings(&instructions_markdown));
                // Recorded after every app, so an interrupted save can still be cleaned up.
                if let Err(e) = write_saved_list(&root, &listed) {
                    let msg = format!(
                        "Could not record which files were saved ({e}), so saving here again may leave old files behind."
                    );
                    if !problems.contains(&msg) {
                        problems.push(msg);
                    }
                }
                (
                    Ok(SavedProfileSuccess {
                        written_files,
                        verification: verification_all,
                        instructions_markdown,
                        output_gain_db: correction.preamp_db,
                    }),
                    Ok(site::Saved {
                        sheet,
                        steps_note,
                        check: check_note,
                        files: page_files,
                    }),
                )
            }
            Err(reason) => {
                readme.push_str(&format!("Not saved: {reason}\n"));
                (Err(reason.clone()), Err(reason))
            }
        };
        page_apps.push(site::App {
            folder: app.folder_name.clone(),
            format: app.profile.format,
            what_it_is: plain_profile_description(&app.profile).to_string(),
            closeness: app.closeness,
            saved: saved_page,
        });
        results.push(SavedProfileResult {
            profile_id: app.profile.id,
            profile_name: app.profile.name,
            plain_name: app.folder_name,
            dir,
            outcome,
        });
    }

    let mut head = job.readme_intro;
    if any_saved {
        head.push_str(&format!(
            " Its files are the ones whose names start with `{file_name}`."
        ));
        if let Some((folder, preset)) = easyeffects_preset {
            head.push_str(&format!(
                " With EasyEffects, load `{preset}` from the {folder} folder.",
            ));
        }
    }
    head.push_str(&format!("\n\n- **{name}**: {}.\n", job.curve.sounds_like()));
    readme.insert_str(0, &head);
    let pages = site::Site {
        readme_head: &head,
        sound: site::Sound {
            name: name.into(),
            sounds_like: job.curve.sounds_like().into(),
        },
        apps: page_apps,
    };

    let prepared = std::fs::create_dir_all(&root);
    // Last but for the README: the pages list what the app folders hold by now.
    let mut pages_written = false;
    if !blocked.contains("index.html") {
        match prepared.as_ref().map(|()| site::write(&root, &pages)) {
            Ok(Ok(())) => {
                pages_written = true;
                record_hashed_file(&root, "index.html", &mut listed);
                for app in pages.apps.iter().filter(|a| a.saved.is_ok()) {
                    record_hashed_file(&root, &site::page_path(&app.folder), &mut listed);
                }
                let after_title = readme.find('\n').map_or(readme.len(), |i| i + 1);
                readme.insert_str(
                    after_title,
                    "\nFor the same steps laid out one page per app, open `index.html` in this \
                     folder in your web browser.\n",
                );
            }
            Ok(Err(e)) => problems.push(format!("Could not write the web pages: {e}")),
            Err(_) => {}
        }
    }
    let readme_written = !blocked.contains("README.md")
        && match prepared.and_then(|()| std::fs::write(root.join("README.md"), &readme)) {
            Ok(()) => {
                record_hashed_file(&root, "README.md", &mut listed);
                true
            }
            Err(e) => {
                problems.push(format!("Could not write README.md: {e}"));
                false
            }
        };
    let _ = write_saved_list(&root, &listed);
    SaveOutcome {
        root,
        results,
        readme,
        readme_written,
        pages_written,
        problems,
        took: started.elapsed(),
    }
}

pub(crate) fn write_saved_list(root: &Path, listed: &[String]) -> std::io::Result<()> {
    let mut text = listed.join("\n");
    text.push('\n');
    std::fs::write(root.join(SAVED_LIST), text)
}

fn aside_path(path: &Path) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = path.extension().and_then(|e| e.to_str());
    (1usize..)
        .map(|n| {
            let tag = if n == 1 {
                "earlier".into()
            } else {
                format!("earlier {n}")
            };
            parent.join(match ext {
                Some(e) => format!("{stem} ({tag}).{e}"),
                None => format!("{stem} ({tag})"),
            })
        })
        .find(|p| std::fs::symlink_metadata(p).is_err())
        .unwrap()
}

fn record_hashed_file(root: &Path, rel: &str, listed: &mut Vec<String>) {
    if let Ok(bytes) = std::fs::read(root.join(rel)) {
        let entry = format!("{}\t{rel}", content_hash(&bytes));
        if !listed.contains(&entry) {
            listed.push(entry);
        }
    }
}

/// Remove only files listed in `.flatfield-files` whose on-disk hash matches. Any file
/// whose hash differs or is missing is never deleted: if it lies where this save writes,
/// it is renamed aside to `<stem> (earlier).<ext>` and leaves the list; anywhere else it
/// stays in place. A rename failure blocks overwriting that target.
pub(crate) fn remove_previous_files(
    root: &Path,
    app_folders: &[&str],
    problems: &mut Vec<String>,
) -> (Vec<String>, std::collections::BTreeSet<String>) {
    let mut blocked = std::collections::BTreeSet::new();
    let list = match std::fs::read_to_string(root.join(SAVED_LIST)) {
        Ok(list) => list,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), blocked),
        Err(e) => {
            problems.push(format!(
                "Could not read the list of files saved last time ({e}), so none were removed."
            ));
            return (Vec::new(), blocked);
        }
    };
    let (mut left, mut folders) = (Vec::new(), Vec::new());
    for raw in list
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.is_empty())
    {
        let (expected, rel) = match raw.split_once('\t') {
            Some((h, r)) if h.len() == 32 && h.bytes().all(|b| b.is_ascii_hexdigit()) => {
                (Some(h), r)
            }
            _ => (None, raw),
        };
        let parts: Vec<Component> = Path::new(rel).components().collect();
        let (folder_name, path) = match parts.as_slice() {
            [Component::Normal(f)] if *f != SAVED_LIST => (None, root.join(f)),
            [Component::Normal(d), Component::Normal(f)]
                if std::fs::symlink_metadata(root.join(d)).is_ok_and(|m| m.is_dir()) =>
            {
                (d.to_str(), root.join(d).join(f))
            }
            _ => continue,
        };
        if !std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file()) {
            continue;
        }
        let target = match folder_name {
            Some(d) if app_folders.contains(&d) => Some(d),
            None if matches!(rel, "index.html" | "README.md") => Some(rel),
            _ => None,
        };
        if let Some(h) = expected
            && std::fs::read(&path).is_ok_and(|b| content_hash(&b) == h)
        {
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    if let Some(d) = folder_name {
                        let dir = root.join(d);
                        if !folders.contains(&dir) {
                            folders.push(dir);
                        }
                    }
                }
                Err(e) => {
                    problems.push(format!("Could not remove the old file {rel}: {e}"));
                    left.push(raw.to_string());
                    if let Some(t) = target {
                        blocked.insert(t.to_string());
                    }
                }
            }
            continue;
        }
        if let Some(t) = target {
            let aside = aside_path(&path);
            let aside_rel = aside.strip_prefix(root).unwrap_or(&aside).display();
            match std::fs::rename(&path, &aside) {
                Ok(()) => problems.push(format!(
                    "Kept your earlier {rel} as {aside_rel} before writing the new files."
                )),
                Err(e) => {
                    problems.push(format!(
                        "Could not set aside {rel} ({e}), so Flatfield did not overwrite it."
                    ));
                    left.push(raw.to_string());
                    blocked.insert(t.to_string());
                }
            }
        } else {
            problems.push(format!(
                "Kept {rel} in place because it was not confirmed as Flatfield's last save."
            ));
        }
    }
    folders.into_iter().for_each(|f| {
        let _ = std::fs::remove_dir(f);
    });
    (left, blocked)
}

/// Deterministic 128-bit FNV-1a content hash (32 lowercase hex digits).
#[must_use]
pub fn content_hash(data: &[u8]) -> String {
    let h = data
        .iter()
        .fold(0x6c62_272e_07bb_0142_62b8_2175_6295_c58du128, |a, &b| {
            (a ^ u128::from(b)).wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b)
        });
    format!("{h:032x}")
}

/// Make every Markdown heading two levels deeper so the app's sheet sits under its own
/// `##` section of the README.
pub(crate) fn demote_headings(md: &str) -> String {
    let mut in_code = false;
    let mut out = String::new();
    for line in md.lines() {
        if line.trim_start().starts_with("```") {
            in_code = !in_code;
        }
        if !in_code && line.starts_with('#') {
            out.push_str("##");
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// A folder name that is safe to create on any system (see [`flatfield_export::folder_name`]).
pub(crate) fn clean_name(name: &str) -> String {
    flatfield_export::folder_name(name)
}

pub(crate) fn default_name(title: &str) -> String {
    format!("{} {title}", today_ymd())
}

pub(crate) fn home_from(
    windows: bool,
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let dir = |key| var(key).filter(|v| !v.is_empty()).map(PathBuf::from);
    if windows {
        ["USERPROFILE", "HOME"]
            .into_iter()
            .filter_map(dir)
            .find(|p| p.is_absolute())
    } else {
        dir("HOME")
    }
}

pub(crate) fn default_parent_folder(
    windows: bool,
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let base = home_from(windows, var).or_else(|| (!windows).then(|| PathBuf::from(".")))?;
    Some(base.join("Documents").join("Flatfield"))
}

pub(crate) fn expand_tilde(path_str: &str) -> PathBuf {
    let trimmed = path_str.trim();
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = home_from(cfg!(windows), |key| std::env::var_os(key))
    {
        return home.join(rest);
    }
    PathBuf::from(trimmed)
}

pub(crate) fn today_ymd() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    local_date_ymd(secs as i64)
}

/// The date, `YYYY-MM-DD`, that the person's clock shows at `unix_secs`.
#[doc(hidden)]
#[must_use]
pub fn local_date_ymd(unix_secs: i64) -> String {
    let (year, month, day, _, _) = local_datetime(unix_secs);
    format!("{year:04}-{month:02}-{day:02}")
}

/// The file-name-safe timestamp, `YYYY-MM-DD HH-MM`, that the person's clock shows at
/// `unix_secs`.
#[doc(hidden)]
#[must_use]
pub fn local_timestamp_hm(unix_secs: i64) -> String {
    let (year, month, day, hour, minute) = local_datetime(unix_secs);
    format!("{year:04}-{month:02}-{day:02} {hour:02}-{minute:02}")
}

pub(crate) fn local_datetime(unix_secs: i64) -> (i32, u32, u32, u32, u32) {
    #[cfg(any(unix, windows))]
    {
        let time = unix_secs as libc::time_t;
        // SAFETY: `tm` is a plain C struct for which all-zero bytes are valid, and both
        // pointers are valid for the duration of the call.
        let tm = unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            #[cfg(unix)]
            let ok = !libc::localtime_r(&raw const time, &raw mut tm).is_null();
            #[cfg(windows)]
            let ok = time >= 0 && libc::localtime_s(&raw mut tm, &raw const time) == 0;
            ok.then_some(tm)
        };
        if let Some(tm) = tm {
            return (
                tm.tm_year + 1900,
                (tm.tm_mon + 1) as u32,
                tm.tm_mday as u32,
                tm.tm_hour as u32,
                tm.tm_min as u32,
            );
        }
    }
    utc_datetime(unix_secs)
}

/// Fallback where the local time zone is not available.
pub(crate) fn utc_datetime(unix_secs: i64) -> (i32, u32, u32, u32, u32) {
    let days = unix_secs.div_euclid(86_400);
    let rem = unix_secs.rem_euclid(86_400) as u64;
    let hour = (rem / 3_600) as u32;
    let minute = ((rem % 3_600) / 60) as u32;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = (if m <= 2 { y + 1 } else { y }) as i32;
    (year, m, d, hour, minute)
}

/// The measured speakers as the volume search hears them: each spot's response per
/// speaker (its deviation from the target plus the target, so level-normalized) with the
/// spot weights. `None` when the speakers were not measured at the same spots.
#[must_use]
pub fn measured_speaker(
    freqs: &[f64],
    regions: &[flatfield_dsp::target::ChannelRegion],
) -> Option<flatfield_dsp::volume::Speaker> {
    let first = regions.first()?;
    let spots = first.position_weights.len();
    if spots == 0 || regions.iter().any(|r| r.deviation_db.len() != spots) {
        return None;
    }
    Some(flatfield_dsp::volume::Speaker {
        freqs_hz: freqs.to_vec(),
        spots: (0..spots)
            .map(|p| flatfield_dsp::volume::Spot {
                weight: first.position_weights[p],
                response_db: regions
                    .iter()
                    .map(|r| {
                        r.deviation_db[p]
                            .iter()
                            .zip(&r.target_db)
                            .map(|(d, t)| d + t)
                            .collect()
                    })
                    .collect(),
            })
            .collect(),
    })
}

/// Real low-end drive over the plain sweep, dB: the correction's actual EQ boost at the
/// low-end band (`boost_db`, preamp excluded) plus the written output gain
/// (`written_gain_db`), floored at 0 dB. Overall headroom/preamp alone (`-written_gain_db`)
/// never counts as extra bass drive when the low end is not boosted.
#[must_use]
pub fn low_end_drive_db(boost_db: f64, written_gain_db: f64) -> f64 {
    (boost_db + written_gain_db).max(0.0)
}

/// Channel `ch`'s EQ gain (filters and channel trim, preamp excluded) at `freq_hz`, dB.
pub(crate) fn channel_eq_gain_db(correction: &Correction, ch: usize, freq_hz: f64) -> f64 {
    let idx = ch.min(correction.channels.len().saturating_sub(1));
    let filters = if correction.channels.is_empty() {
        correction.shared.clone()
    } else {
        correction.filters_for(idx)
    };
    let trim = correction.channels.get(idx).map_or(0.0, |c| c.gain_db);
    let cascade = flatfield_dsp::biquad::Cascade::from_specs(&filters, 48_000.0);
    flatfield_dsp::response::db(cascade.response(freq_hz)) + trim
}

/// The evidenced playable low edge a preset may put its steep high-pass under, for one
/// speaker (`None`: no high-pass). The high-pass takes away deep bass, so it requires
/// clean evidence (owner 2026-12-05, 2026-12-07):
///
/// 1. the mid-band is measured and the roll-off at and above `playable_low_hz` was
///    measured at ≥ 10 dB over the noise (`playable_low_hz` itself is not too quiet to
///    measure, and at least two-thirds of the 1/3-octave window `[playable_low_hz,
///    playable_low_hz * 2^(1/3)]` is clean, without requiring signal below
///    `playable_low_hz` where a band-limited speaker naturally falls into room noise);
///    and
/// 2. either the speaker has an evidenced out-of-bounds low-frequency range it cannot play
///    (`playable_low_hz` above [`flatfield_export::NO_HIGH_PASS_AT_OR_BELOW_HZ`] and above
///    the sweep floor, so the measured response genuinely fell ≥ 20 dB under mid-band), or
///    a band at or below `lf_cutoff_hz` was measured to distort or stop rising within the
///    real low-end drive `drive_db` ([`low_end_drive_db`]).
#[must_use]
pub fn high_pass_low_end(
    freqs: &[f64],
    region: &flatfield_dsp::target::ChannelRegion,
    limits: &flatfield_dsp::push::Limits,
    drive_db: f64,
) -> Option<f64> {
    let gate = high_pass_gate(freqs, region, limits);
    let strain_exceeded = gate.strained.iter().any(|&(_, bad)| bad <= drive_db);
    (gate.measured && (gate.out_of_band || strain_exceeded)).then_some(gate.low_hz)
}

/// One speaker's high-pass evidence, gathered where the measurement is at hand; the
/// decision itself waits for the gain actually written ([`written_low_ends`]).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct HighPassGate {
    /// Evidenced playable low edge (`region.playable_low_hz`), Hz.
    pub(crate) low_hz: f64,
    /// Mid-band is measured, `low_hz` itself is cleanly measured, and the 1/3-octave band
    /// `[low_hz, low_hz * 2^(1/3)]` establishing the roll-off is predominantly clean
    /// (not noise-induced).
    pub(crate) measured: bool,
    /// Cleanly measured out-of-bounds low-frequency range above the full-range threshold.
    pub(crate) out_of_band: bool,
    /// Bands `(hz, bad_db)` at or below `lf_cutoff_hz` that distorted or stopped rising.
    pub(crate) strained: Vec<(f64, f64)>,
}

pub(crate) fn high_pass_gate(
    freqs: &[f64],
    region: &flatfield_dsp::target::ChannelRegion,
    limits: &flatfield_dsp::push::Limits,
) -> HighPassGate {
    let low = region.playable_low_hz;
    // Check at and above `playable_low_hz` (a 1/3-octave window `[low, low * 2^(1/3)]`
    // plus a measured mid-band and a clean point at `low` itself): confirms the 20 dB
    // roll-off is genuine without failing when sub-bass below `playable_low_hz` is
    // buried in room noise or a narrow notch just above `low` dips into noise.
    let third = 2f64.powf(1.0 / 3.0);
    let has_mid = freqs.iter().zip(&region.quiet).any(|(&f, &q)| {
        !q && f >= flatfield_dsp::target::MID_BAND_HZ.0 && f <= flatfield_dsp::target::MID_BAND_HZ.1
    });
    let edge_clean = freqs
        .iter()
        .zip(&region.quiet)
        .find(|(f, _)| **f >= low)
        .is_some_and(|(_, &q)| !q);
    let (mut total, mut clean) = (0usize, 0usize);
    for (&f, &q) in freqs.iter().zip(&region.quiet) {
        if f >= low && f <= low * third {
            total += 1;
            if !q {
                clean += 1;
            }
        }
    }
    let measured = has_mid && edge_clean && total > 0 && clean * 3 >= total * 2;
    let out_of_band = measured
        && low > flatfield_export::NO_HIGH_PASS_AT_OR_BELOW_HZ
        && low > freqs.first().copied().unwrap_or(0.0);
    let strained = limits
        .bands
        .iter()
        .filter(|b| {
            b.hz <= region.lf_cutoff_hz
                && matches!(
                    b.why,
                    flatfield_dsp::push::Why::Distorts | flatfield_dsp::push::Why::NoRise
                )
        })
        .filter_map(|b| b.bad_db.map(|d| (b.hz, d)))
        .collect();
    HighPassGate {
        low_hz: low,
        measured,
        out_of_band,
        strained,
    }
}

/// Every speaker's evidenced playable low edge for the high-pass, or none (every speaker
/// or none): decided in the background save from the output gain actually written.
/// A high-pass changes that gain (either way: its phase turn can raise a loud
/// master's peaks), so strain evidence must hold both at the gain without one and at the
/// gain written with it; both reads are kept, so the save does not compute them again.
pub(crate) fn written_low_ends(
    gates: Option<&Vec<HighPassGate>>,
    correction: &Correction,
    speaker: Option<&flatfield_dsp::volume::Speaker>,
) -> Vec<f64> {
    let Some(gates) = gates.filter(|g| !g.is_empty()) else {
        return Vec::new();
    };
    if gates
        .iter()
        .any(|g| !g.measured || (!g.out_of_band && g.strained.is_empty()))
    {
        return Vec::new();
    }
    let low_ends: Vec<f64> = gates.iter().map(|g| g.low_hz).collect();
    if gates.iter().all(|g| g.out_of_band) {
        return low_ends;
    }
    let needed_at = |high_pass: &[f64]| {
        let written = flatfield_export::output_gain(correction, high_pass, speaker).limited_db;
        gates.iter().enumerate().all(|(ch, g)| {
            g.out_of_band
                || g.strained.iter().any(|&(hz, bad)| {
                    let boost = channel_eq_gain_db(correction, ch, hz);
                    bad <= low_end_drive_db(boost, written)
                })
        })
    };
    if needed_at(&[]) && needed_at(&low_ends) {
        low_ends
    } else {
        Vec::new()
    }
}
