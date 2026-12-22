//! Export target profiles loaded from embedded TOML and `$XDG_CONFIG_HOME/flatfield/profiles/`.

use std::fs;
use std::path::{Path, PathBuf};

use flatfield_dsp::correction::Constraints;
use serde::Deserialize;

use crate::{ExportError, FormatId, Profile};

const BUILTIN_TOMLS: &[(&str, &str)] = &[
    ("pipewire.toml", include_str!("../profiles/pipewire.toml")),
    (
        "easyeffects.toml",
        include_str!("../profiles/easyeffects.toml"),
    ),
    (
        "equalizer-apo.toml",
        include_str!("../profiles/equalizer-apo.toml"),
    ),
    (
        "camilladsp.toml",
        include_str!("../profiles/camilladsp.toml"),
    ),
    (
        "generic-peq.toml",
        include_str!("../profiles/generic-peq.toml"),
    ),
    (
        "graphic-eq.toml",
        include_str!("../profiles/graphic-eq.toml"),
    ),
    ("convolver.toml", include_str!("../profiles/convolver.toml")),
    (
        "soundsource.toml",
        include_str!("../profiles/soundsource.toml"),
    ),
];

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProfile {
    id: String,
    name: String,
    format: FormatId,
    max_filters: usize,
    shelves: bool,
    q_min: f64,
    q_max: f64,
    gain_min_db: f64,
    gain_max_db: f64,
    freq_min_hz: f64,
    freq_max_hz: f64,
    #[serde(default)]
    freq_decimals: Option<u32>,
    #[serde(default)]
    gain_decimals: Option<u32>,
    #[serde(default)]
    q_decimals: Option<u32>,
    sample_rate: f64,
    per_channel: bool,
    delay: bool,
}

fn parse_profile(source_path: &Path, text: &str) -> Result<Profile, ExportError> {
    let raw: RawProfile = toml::from_str(text).map_err(|e| ExportError::InvalidProfile {
        path: source_path.to_path_buf(),
        reason: e.message().to_string(),
    })?;
    validate_raw(source_path, raw)
}

fn validate_raw(source_path: &Path, raw: RawProfile) -> Result<Profile, ExportError> {
    let err = |reason: &str| ExportError::InvalidProfile {
        path: source_path.to_path_buf(),
        reason: reason.to_string(),
    };
    if raw.id.trim().is_empty() {
        return Err(err("id must not be empty"));
    }
    if raw.name.trim().is_empty() {
        return Err(err("name must not be empty"));
    }
    if raw.max_filters == 0 {
        return Err(err("max_filters must be at least 1"));
    }
    if !(raw.sample_rate.is_finite() && raw.sample_rate > 0.0) {
        return Err(err("sample_rate must be a positive finite number"));
    }
    if !(raw.q_min.is_finite() && raw.q_max.is_finite() && raw.q_min > 0.0 && raw.q_min < raw.q_max)
    {
        return Err(err("q_min must be > 0 and strictly less than q_max"));
    }
    if !(raw.gain_min_db.is_finite()
        && raw.gain_max_db.is_finite()
        && raw.gain_min_db < raw.gain_max_db)
    {
        return Err(err("gain_min_db must be strictly less than gain_max_db"));
    }
    let nyquist = raw.sample_rate / 2.0;
    if !(raw.freq_min_hz.is_finite()
        && raw.freq_max_hz.is_finite()
        && raw.freq_min_hz > 0.0
        && raw.freq_min_hz < raw.freq_max_hz
        && raw.freq_max_hz < nyquist)
    {
        return Err(err(
            "freq_min_hz must be > 0, less than freq_max_hz, and freq_max_hz must be below Nyquist (sample_rate / 2)",
        ));
    }
    Ok(Profile {
        id: raw.id,
        name: raw.name,
        format: raw.format,
        constraints: Constraints {
            max_filters: raw.max_filters,
            shelves: raw.shelves,
            q_min: raw.q_min,
            q_max: raw.q_max,
            gain_min_db: raw.gain_min_db,
            gain_max_db: raw.gain_max_db,
            freq_min_hz: raw.freq_min_hz,
            freq_max_hz: raw.freq_max_hz,
            freq_decimals: raw.freq_decimals,
            gain_decimals: raw.gain_decimals,
            q_decimals: raw.q_decimals,
            sample_rate: raw.sample_rate,
            per_channel: raw.per_channel,
            delay: raw.delay,
        },
    })
}

pub(crate) fn builtin_profiles() -> Vec<Profile> {
    BUILTIN_TOMLS
        .iter()
        .map(|(name, text)| {
            parse_profile(Path::new(name), text)
                .unwrap_or_else(|e| panic!("built-in profile {name} is invalid: {e}"))
        })
        .collect()
}

pub(crate) fn user_profiles_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("flatfield").join("profiles"));
    }
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|home| {
            PathBuf::from(home)
                .join(".config")
                .join("flatfield")
                .join("profiles")
        })
}

pub(crate) fn load_profiles_from_dir(dir: &Path) -> Result<Vec<Profile>, ExportError> {
    let mut profiles = builtin_profiles();
    if !dir.exists() {
        return Ok(profiles);
    }
    let read_dir = fs::read_dir(dir).map_err(|e| ExportError::ProfileIo {
        path: dir.to_path_buf(),
        reason: e.to_string(),
    })?;
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in read_dir {
        let entry = entry.map_err(|e| ExportError::ProfileIo {
            path: dir.to_path_buf(),
            reason: e.to_string(),
        })?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("toml") {
            paths.push(path);
        }
    }
    paths.sort();

    for path in paths {
        let text = fs::read_to_string(&path).map_err(|e| ExportError::ProfileIo {
            path: path.clone(),
            reason: e.to_string(),
        })?;
        let user_profile = parse_profile(&path, &text)?;
        if let Some(existing) = profiles.iter_mut().find(|p| p.id == user_profile.id) {
            *existing = user_profile;
        } else {
            profiles.push(user_profile);
        }
    }
    Ok(profiles)
}

pub(crate) fn list_profiles() -> Result<Vec<Profile>, ExportError> {
    match user_profiles_dir() {
        Some(dir) => load_profiles_from_dir(&dir),
        None => Ok(builtin_profiles()),
    }
}
