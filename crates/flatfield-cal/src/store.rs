//! Flatfield's own copy of each microphone's calibration files (SPEC §5.3).
//!
//! Once a calibration file is loaded for a mic, a copy goes into the data store, so
//! the next time that mic model is plugged in its calibration loads by itself and
//! the original file can be lost or moved.
//!
//! Layout (plain files a person can read):
//!
//! ```text
//! <root>/<mic model>/<cal serial>/cal-0deg.txt    the 0° file, byte-identical
//! <root>/<mic model>/<cal serial>/cal-90deg.txt   the 90° file, if loaded
//! <root>/<mic model>/<cal serial>/last-used       nanoseconds since 1970
//! ```
//!
//! The key is the mic model plus the calibration serial (`SERNO:` in the file's
//! header). The USB serial is not used: the UMIK-2 reports a shared "00000".
//! A file without a serial is keyed by a hash of its contents.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{Calibration, Orientation, orientation_hint};

/// A calibration stored for one mic.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredCal {
    /// Mic model, e.g. "UMIK-2".
    pub model: String,
    /// Calibration serial, e.g. "8199999".
    pub serial: String,
    /// Path of the 0° (or orientation-unknown) file, if stored.
    pub zero_deg: Option<PathBuf>,
    /// Path of the 90° file, if stored.
    pub ninety_deg: Option<PathBuf>,
    /// When it was last used, nanoseconds since 1970 (0 = never).
    pub last_used: u128,
}

impl StoredCal {
    /// The file for this orientation, falling back to the other one.
    #[must_use]
    pub fn file_for(&self, ninety: bool) -> Option<&Path> {
        let (want, other) = if ninety {
            (&self.ninety_deg, &self.zero_deg)
        } else {
            (&self.zero_deg, &self.ninety_deg)
        };
        want.as_deref().or(other.as_deref())
    }
}

/// The calibration store rooted at one directory.
#[derive(Clone, Debug)]
pub struct CalStore {
    root: PathBuf,
}

impl CalStore {
    /// A store at `root` (created on first save).
    #[must_use]
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Under `%LOCALAPPDATA%` on Windows, otherwise `$XDG_DATA_HOME` or `~/.local/share`.
    #[must_use]
    pub fn default_location() -> Option<Self> {
        Self::from_env(cfg!(windows), |key| std::env::var_os(key))
    }

    fn from_env(windows: bool, var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<Self> {
        let dir = |key| var(key).filter(|v| !v.is_empty()).map(PathBuf::from);
        let base = if windows {
            dir("LOCALAPPDATA").filter(|p| p.is_absolute()).or_else(|| {
                dir("USERPROFILE")
                    .filter(|p| p.is_absolute())
                    .map(|p| p.join("AppData").join("Local"))
            })
        } else {
            dir("XDG_DATA_HOME").or_else(|| dir("HOME").map(|h| h.join(".local/share")))
        }?;
        Some(Self::at(base.join("flatfield").join("calibrations")))
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Copy a parsed calibration file into the store for `model`, mark it used
    /// and return its entry. The orientation comes from the file name.
    pub fn save(
        &self,
        model: &str,
        file_name: &str,
        cal: &Calibration,
    ) -> std::io::Result<StoredCal> {
        let serial = cal
            .serial
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("file-{:016x}", fnv1a(cal.raw_text.as_bytes())));
        let dir = self.root.join(safe(model)).join(safe(&serial));
        std::fs::create_dir_all(&dir)?;
        let name = match orientation_hint(file_name) {
            Orientation::NinetyDeg => "cal-90deg.txt",
            _ => "cal-0deg.txt",
        };
        std::fs::write(dir.join(name), cal.raw_text.as_bytes())?;
        self.touch_dir(&dir)?;
        read_entry(model, &serial, &dir)
    }

    /// Mark an entry as just used.
    pub fn touch(&self, entry: &StoredCal) -> std::io::Result<()> {
        self.touch_dir(&self.root.join(safe(&entry.model)).join(safe(&entry.serial)))
    }

    fn touch_dir(&self, dir: &Path) -> std::io::Result<()> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::fs::write(dir.join("last-used"), now.to_string())
    }

    /// Every stored calibration for `model`, most recently used first.
    #[must_use]
    pub fn find(&self, model: &str) -> Vec<StoredCal> {
        let dir = self.root.join(safe(model));
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut out: Vec<StoredCal> = rd
            .flatten()
            .filter(|e| e.path().is_dir())
            .filter_map(|e| {
                let serial = e.file_name().to_string_lossy().into_owned();
                read_entry(model, &serial, &e.path()).ok()
            })
            .filter(|c| c.zero_deg.is_some() || c.ninety_deg.is_some())
            .collect();
        out.sort_by(|a, b| {
            b.last_used
                .cmp(&a.last_used)
                .then_with(|| a.serial.cmp(&b.serial))
        });
        out
    }
}

fn read_entry(model: &str, serial: &str, dir: &Path) -> std::io::Result<StoredCal> {
    let file = |n: &str| Some(dir.join(n)).filter(|p| p.is_file());
    let last_used = std::fs::read_to_string(dir.join("last-used"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    Ok(StoredCal {
        model: model.to_string(),
        serial: serial.to_string(),
        zero_deg: file("cal-0deg.txt"),
        ninety_deg: file("cal-90deg.txt"),
        last_used,
    })
}

/// A path component made only of letters, digits, `-`, `_` and `.` (no `..`).
fn safe(s: &str) -> String {
    let t: String = s
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if t.is_empty() || t.chars().all(|c| c == '.') {
        "_".to_string()
    } else {
        t
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let p =
            std::env::temp_dir().join(format!("flatfield-calstore-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    const CAL: &str = "\"Sens Factor =-10.75dB, AGain =18dB, SERNO: 8199999\"\n20 0.5\n20000 -1\n";

    #[test]
    fn explorer_store_survives_reopen_without_home() {
        let local = tmp("Local AppData");
        let env = |k: &str| (k == "LOCALAPPDATA").then(|| local.clone().into());
        let open = || CalStore::from_env(true, env).unwrap();
        let store = open();
        assert_eq!(store.root(), local.join("flatfield/calibrations"));
        let cal = Calibration::parse(CAL).unwrap();
        let saved = store.save("UMIK-2", "8199999.txt", &cal).unwrap();
        drop(store);
        let reopened = open().find("UMIK-2");
        assert_eq!(reopened, [saved]);
        let file = reopened[0].file_for(false).unwrap();
        assert_eq!(std::fs::read_to_string(file).unwrap(), CAL);
        std::fs::remove_dir_all(local).unwrap();
    }

    #[test]
    fn data_directory_fallbacks_follow_the_platform() {
        let home = std::env::temp_dir().join("profile");
        let env = |k: &str| matches!(k, "USERPROFILE" | "HOME").then(|| home.clone().into());
        let path = |windows| CalStore::from_env(windows, env).unwrap().root;
        assert_eq!(
            path(true),
            home.join("AppData/Local/flatfield/calibrations")
        );
        assert_eq!(
            path(false),
            home.join(".local/share/flatfield/calibrations")
        );
        assert!(CalStore::from_env(true, |_| Some("relative".into())).is_none());
    }

    #[test]
    fn save_find_and_orientation() {
        let root = tmp("basic");
        let store = CalStore::at(&root);
        let cal = Calibration::parse(CAL).unwrap();
        let e = store.save("UMIK-2", "8199999.txt", &cal).unwrap();
        assert_eq!(e.serial, "8199999");
        let zero = e.zero_deg.clone().unwrap();
        assert_eq!(std::fs::read_to_string(&zero).unwrap(), CAL);
        let e = store.save("UMIK-2", "8199999_90deg.txt", &cal).unwrap();
        assert!(e.ninety_deg.is_some() && e.zero_deg.is_some());
        assert_eq!(e.file_for(true), e.ninety_deg.as_deref());
        assert_eq!(e.file_for(false), e.zero_deg.as_deref());
        assert_eq!(store.find("UMIK-2").len(), 1);
        assert!(store.find("UMIK-1").is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn last_used_comes_first_and_odd_names_stay_inside() {
        let root = tmp("order");
        let store = CalStore::at(&root);
        let a = Calibration::parse(CAL).unwrap();
        let b = Calibration::parse(&CAL.replace("8199999", "8100001")).unwrap();
        store.save("UMIK-2", "a.txt", &a).unwrap();
        let eb = store.save("UMIK-2", "b.txt", &b).unwrap();
        assert_eq!(store.find("UMIK-2")[0].serial, "8100001");
        let ea = store.find("UMIK-2")[1].clone();
        std::thread::sleep(std::time::Duration::from_millis(2));
        store.touch(&ea).unwrap();
        assert_eq!(store.find("UMIK-2")[0].serial, "8199999");
        assert_ne!(eb.serial, ea.serial);
        // No serial: keyed by content hash; a hostile model name stays in the root.
        let c = Calibration::parse("20 0\n20000 0\n").unwrap();
        let e = store.save("../../etc", "c.txt", &c).unwrap();
        assert!(e.serial.starts_with("file-"));
        assert!(e.zero_deg.unwrap().starts_with(&root));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn single_orientation_falls_back_and_blank_serial_hashes() {
        let root = tmp("fallback");
        let store = CalStore::at(&root);
        let cal = Calibration::parse(CAL).unwrap();

        let only_zero = store.save("ZeroOnly", "zero.txt", &cal).unwrap();
        assert_eq!(only_zero.file_for(false), only_zero.zero_deg.as_deref());
        assert_eq!(only_zero.file_for(true), only_zero.zero_deg.as_deref());

        let only_ninety = store.save("NinetyOnly", "cal_90deg.txt", &cal).unwrap();
        assert_eq!(
            only_ninety.file_for(true),
            only_ninety.ninety_deg.as_deref()
        );
        assert_eq!(
            only_ninety.file_for(false),
            only_ninety.ninety_deg.as_deref()
        );

        let mut blank_serial = Calibration::parse("20 0\n20000 0\n").unwrap();
        blank_serial.serial = Some("   ".into());
        let hashed = store.save("BlankSerial", "c.txt", &blank_serial).unwrap();
        assert!(hashed.serial.starts_with("file-"), "{hashed:?}");

        let _ = std::fs::remove_dir_all(&root);
    }
}
