//! How every exported file is named, in one place:
//! `<Device> – <Sound> sound[ – <variant>].<ext>`, the variant being plain words joined by
//! ", " (for example `Framework 13 – Laptop sound – convolver, for PipeWire.conf`), so
//! a file says what it is for wherever it ends up.

use std::path::{Path, PathBuf};

/// The variant of a file holding one EQ for every speaker.
pub const SAME_EQ: &str = "same EQ both speakers";

/// The variant of the files that load the correction filter into an app's convolver, so
/// they never take the place of the same app's equalizer file.
pub(crate) const CONVOLVER: &str = "convolver";

/// The name when a caller gives none.
const UNNAMED: &str = "Flatfield";

/// Longest device name used in a file name, in bytes (file systems stop at 255 for the
/// whole name).
const DEVICE_BYTES: usize = 100;

/// The device part of every file name, from the name typed for the export: without a
/// leading date, and with the characters Windows, macOS or Linux refuse in a file name
/// (and the backtick, which breaks the instructions' formatting) replaced. Empty when
/// nothing is left.
#[must_use]
pub fn device_name(typed: &str) -> String {
    let typed = typed.trim();
    let b = typed.as_bytes();
    let dated = b.len() >= 10
        && b[..10].iter().enumerate().all(|(i, c)| match i {
            4 | 7 => *c == b'-',
            _ => c.is_ascii_digit(),
        })
        && !b.get(10).is_some_and(u8::is_ascii_alphanumeric);
    let rest = if dated {
        typed[10..].trim_start_matches([' ', '-', '_', '–', '—'])
    } else {
        typed
    };
    let mut out = String::with_capacity(rest.len());
    for c in rest.chars() {
        let c = match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '-',
            '`' => '\'',
            c if c.is_control() => ' ',
            c => c,
        };
        if out.len() + c.len_utf8() > DEVICE_BYTES {
            break;
        }
        out.push(c);
    }
    // A leading dot hides the file; Windows drops trailing dots and blanks.
    out.trim_matches([' ', '.']).to_string()
}

/// A folder name that is safe to create on Windows, macOS and Linux, from the name typed
/// for the export: the characters Windows forbids become `-`, trailing blanks and dots
/// (which Windows drops) go, and a name Windows reserves (`CON`, `NUL`, `COM1`, ...) gets
/// a `-` after its first part. Everything else, an en-dash included, stays. Empty when
/// nothing usable is left.
#[must_use]
pub fn folder_name(typed: &str) -> String {
    let name: String = typed
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '-',
            c if c.is_control() => '-',
            c => c,
        })
        .collect();
    let name = name.trim_matches([' ', '.']);
    let (stem, rest) = name.split_at(name.find('.').unwrap_or(name.len()));
    let upper = stem.trim_end().to_ascii_uppercase();
    let numbered = |prefix: &str| {
        upper
            .strip_prefix(prefix)
            .is_some_and(|n| matches!(n.as_bytes(), [b'1'..=b'9']))
    };
    let reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || numbered("COM")
        || numbered("LPT");
    if reserved {
        format!("{stem}-{rest}")
    } else {
        name.to_string()
    }
}

/// `<Device> – <Sound> sound`: the `name` every export function takes.
#[must_use]
pub fn export_name(device: &str, sound: &str) -> String {
    format!("{device} – {sound} sound").replace(['/', '\\'], "-")
}

/// The names of one export's files.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Label<'a> {
    pub name: Option<&'a str>,
    /// One EQ for every speaker.
    pub same_eq: bool,
}

impl<'a> Label<'a> {
    pub(crate) fn new(name: Option<&'a str>) -> Self {
        Self {
            name,
            same_eq: false,
        }
    }

    fn base(&self) -> String {
        self.name.unwrap_or(UNNAMED).replace(['/', '\\'], "-")
    }

    /// `<name>[ – <variants>].<ext>`.
    pub(crate) fn file(&self, variants: &[&str], ext: &str) -> String {
        let all: Vec<&str> = self
            .same_eq
            .then_some(SAME_EQ)
            .into_iter()
            .chain(variants.iter().copied())
            .collect();
        if all.is_empty() {
            format!("{}.{ext}", self.base())
        } else {
            format!("{} – {}.{ext}", self.base(), all.join(", "))
        }
    }

    /// The name a program shows (a PipeWire device, a CamillaDSP title); `None` when
    /// there is nothing to say beyond the format's own.
    pub(crate) fn shown(&self) -> Option<String> {
        if self.same_eq {
            Some(format!("{} – {SAME_EQ}", self.base()))
        } else {
            self.name.map(str::to_string)
        }
    }
}

/// The variant part of a file's name (after its last " – "), without the extension.
fn variant(file: &str) -> &str {
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
    stem.rsplit_once(" – ").map_or("", |(_, v)| v)
}

/// Whether `file`'s variant starts with the whole part `first` ("left speaker" is not
/// the start of "rear left speaker").
fn variant_starts(file: &str, first: &str) -> bool {
    variant(file)
        .strip_prefix(first)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(", "))
}

/// Whether the file named `file` holds one EQ for every speaker.
pub(crate) fn is_same_eq(file: &str) -> bool {
    variant_starts(file, SAME_EQ)
}

/// How a file name says which speaker it is for: "left speaker", "right speaker".
pub(crate) fn speaker_variant(channel: &str) -> String {
    let name = channel.trim().to_lowercase().replace(
        ['<', '>', ':', '"', '/', '\\', '|', '?', '*', ',', '.'],
        "-",
    );
    if name.contains("speaker") || name.contains("subwoofer") {
        name
    } else if name.is_empty() {
        "speaker".to_string()
    } else {
        format!("{name} speaker")
    }
}

/// The file among `paths` holding `channel`'s own EQ; the only file when there is just
/// one speaker.
pub(crate) fn speaker_file<'a>(
    paths: &'a [PathBuf],
    channel: &str,
    speakers: usize,
) -> Option<&'a PathBuf> {
    if speakers == 1 && paths.len() == 1 {
        return paths.first();
    }
    let want = speaker_variant(channel);
    paths.iter().find(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| variant_starts(n, &want))
    })
}

/// Whether `paths` is a single file holding one EQ for every speaker.
pub(crate) fn is_one_same_eq_file(paths: &[PathBuf]) -> bool {
    matches!(paths, [p] if file_name(p).is_some_and(is_same_eq))
}

fn file_name(path: &Path) -> Option<&str> {
    path.file_name().and_then(|n| n.to_str())
}

/// `s` quoted for a POSIX shell command: names are the person's own words.
pub(crate) fn shell_quote(s: &str) -> String {
    if s.contains(['"', '$', '`', '\\', '!']) {
        format!("'{}'", s.replace('\'', "'\\''"))
    } else {
        format!("\"{s}\"")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_is_the_typed_name_without_its_date_and_safe_everywhere() {
        for (typed, want) in [
            ("2026-12-07 Framework 13", "Framework 13"),
            ("2026-12-07 - Framework 13", "Framework 13"),
            ("Framework 13", "Framework 13"),
            ("2026-12-07", ""),
            ("2026-12-071 desk", "2026-12-071 desk"),
            ("Desk <b> & \"room\": A/B|C?*", "Desk -b- & -room-- A-B-C--"),
            ("..hidden. ", "hidden"),
            ("Büro `1`", "Büro '1'"),
        ] {
            assert_eq!(device_name(typed), want, "{typed:?}");
        }
        assert!(device_name(&"é".repeat(200)).len() <= DEVICE_BYTES);
    }

    #[test]
    fn names_follow_one_pattern() {
        let name = export_name("Framework 13", "B&K");
        let label = Label::new(Some(&name));
        assert_eq!(label.file(&[], "json"), "Framework 13 – B&K sound.json");
        assert_eq!(
            label.file(&[CONVOLVER], "json"),
            "Framework 13 – B&K sound – convolver.json"
        );
        let same = Label {
            same_eq: true,
            ..label
        };
        let file = same.file(&["for PipeWire"], "conf");
        assert_eq!(
            file,
            "Framework 13 – B&K sound – same EQ both speakers, for PipeWire.conf"
        );
        assert!(is_same_eq(&file));
        let paths = [
            PathBuf::from("x – rear left speaker, EQ filter list.txt"),
            PathBuf::from("x – left speaker, EQ filter list.txt"),
        ];
        assert_eq!(speaker_file(&paths, "Left", 2), Some(&paths[1]));
        assert_eq!(speaker_file(&paths, "Rear Left", 2), Some(&paths[0]));
    }

    #[test]
    fn shell_commands_keep_the_persons_words_as_words() {
        assert_eq!(shell_quote("Desk – Flat.irs"), "\"Desk – Flat.irs\"");
        assert_eq!(shell_quote("$HOME's"), "'$HOME'\\''s'");
    }
}
