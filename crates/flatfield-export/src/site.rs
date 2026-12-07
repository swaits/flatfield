//! The export folder as a small static web site: `index.html` at the top and one page per
//! app folder (`<App folder>/index.html`). Plain HTML with its style inline: no scripts and
//! nothing fetched, so it works opened straight from disk.
//!
//! The words come from the same places as the README: each app's [`Sheet`] and the
//! README's own opening. The files on a page are whatever is in that app's folder when the
//! pages are written, grouped by sound.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use flatfield_dsp::correction::Correction;

use crate::format::safe_channel_stem;
use crate::instructions::{NOTES_HEADING, STEPS_HEADING, has_high_pass, raise_volume_note};
pub use crate::instructions::{Sheet, Step};
use crate::{FormatId, ONE_EQ_SUFFIX, Profile, VOLUME_BACK_SUFFIX, WHICH_KIND};

/// File name of the front page and of every app's page.
const PAGE: &str = "index.html";

/// Whether the file named `name` holds one EQ for both speakers: its name ends in
/// [`ONE_EQ_SUFFIX`] before the extension.
fn is_combined(name: &str) -> bool {
    name.rsplit_once('.')
        .map_or(name, |(stem, _)| stem)
        .ends_with(ONE_EQ_SUFFIX)
}
/// Whether the file named `name` is an EasyEffects "louder" preset.
fn is_volume_back(name: &str) -> bool {
    name.rsplit_once('.')
        .map_or(name, |(stem, _)| stem)
        .ends_with(VOLUME_BACK_SUFFIX)
}
const EXACT_LABEL: &str = "Exact correction (use this one when you run Verify)";
const VOLUME_BACK_LABEL: &str = "Same correction, turned back up to normal loudness, with a limiter that keeps it from clipping.";
/// [`VOLUME_BACK_LABEL`] for a preset that holds a high-pass too.
const VOLUME_BACK_HIGH_PASS_LABEL: &str = "Same correction, turned back up to normal loudness, with a high-pass and a limiter that keeps it from clipping.";
const SEPARATE_LABEL: &str = "Separate EQ per speaker (best, if your app supports it)";
const COMBINED_LABEL: &str =
    "One EQ for both speakers (for apps that only have one EQ; loses the left/right level match)";

/// The instruction sheet for installing `written_files`, written by
/// [`crate::export_named`] with the same `name`. Write the "louder" preset
/// ([`crate::export_volume_back`]) into the same folder first: the steps read it to say
/// whether it has a high-pass.
#[must_use]
pub fn sheet(
    correction: &Correction,
    profile: &Profile,
    written_files: &[PathBuf],
    name: Option<&str>,
) -> Sheet {
    crate::instructions::sheet(correction, profile, written_files, name)
}

/// Everything the pages say, apart from the lists of files.
#[derive(Clone, Debug)]
pub struct Site<'a> {
    /// The README's opening: its `# ` title, what was measured and how it came out, then
    /// the "which sound to pick" part from the first `## ` on.
    pub readme_head: &'a str,
    /// The sounds saved, the recommended one first.
    pub sounds: Vec<Sound>,
    pub apps: Vec<App>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sound {
    pub name: String,
    pub sounds_like: String,
}

#[derive(Clone, Debug)]
pub struct App {
    /// The app's folder inside the export folder, also its name on the pages.
    pub folder: String,
    pub format: FormatId,
    pub what_it_is: String,
    /// How close this app gets to the best possible correction.
    pub closeness: String,
    /// What was saved, or the plain reason nothing was.
    pub saved: Result<Saved, String>,
}

#[derive(Clone, Debug)]
pub struct Saved {
    pub sheet: Sheet,
    /// Which sound's files the steps name. Same words as in the README.
    pub steps_note: String,
    /// Result of checking the saved files.
    pub check: String,
    /// The file names written for each sound: `(sound name, file names)`.
    pub files: Vec<(String, Vec<String>)>,
    /// Sounds that could not be saved for this app: `(sound name, plain reason)`.
    pub not_saved: Vec<(String, String)>,
}

/// Where an app's page goes, relative to the export folder.
#[must_use]
pub fn page_path(folder: &str) -> String {
    format!("{folder}/{PAGE}")
}

/// Write the page of every app that saved, then the front page, into `root`. Call it once
/// every other file is in place: each page lists what its folder holds at that moment.
pub fn write(root: &Path, site: &Site<'_>) -> io::Result<()> {
    let title = site
        .readme_head
        .lines()
        .find_map(|l| l.strip_prefix("# "))
        .unwrap_or("Flatfield correction");
    for app in &site.apps {
        if let Ok(saved) = &app.saved {
            let dir = root.join(&app.folder);
            let files = files_in(&dir)?;
            let html = app_page(title, site, app, saved, &dir, &files);
            fs::write(dir.join(PAGE), html)?;
        }
    }
    fs::write(root.join(PAGE), index_page(title, site))
}

/// The files a page offers: everything in `dir` but the page itself and hidden files.
fn files_in(dir: &Path) -> io::Result<Vec<OsString>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let shown = name != PAGE && !name.as_encoded_bytes().starts_with(b".");
        if shown && fs::metadata(entry.path()).is_ok_and(|m| m.is_file()) {
            files.push(name);
        }
    }
    files.sort();
    Ok(files)
}

fn who_for(format: FormatId) -> &'static str {
    match format {
        FormatId::Pipewire => {
            "For Linux, with no extra app to install: the correction becomes an output device that every app can use."
        }
        FormatId::Easyeffects => "For Linux, if you use the EasyEffects app.",
        FormatId::EqualizerApo => {
            "For Windows, using the free Equalizer APO (with Peace, if you like)."
        }
        FormatId::Camilladsp => "For people who run CamillaDSP on Linux, macOS or a Raspberry Pi.",
        FormatId::GenericPeq => {
            "For any other equalizer or sound box that takes a list of filters."
        }
        FormatId::GraphicEq => {
            "For apps that take a GraphicEQ curve, such as Wavelet or Poweramp on Android."
        }
        FormatId::Convolver => {
            "For convolvers: EasyEffects' Convolver, PipeWire, Equalizer APO, CamillaDSP and convolution plugins in music apps. The same correction as a filter file per sound."
        }
    }
}

/// The situations "Start here" names, in the order it lists them.
const START_HERE: [(FormatId, &str); 7] = [
    (FormatId::Easyeffects, "Linux with EasyEffects"),
    (FormatId::Pipewire, "Linux without EasyEffects"),
    (FormatId::EqualizerApo, "Windows"),
    (FormatId::GraphicEq, "Android (Wavelet or Poweramp)"),
    (FormatId::Camilladsp, "You already run CamillaDSP"),
    (FormatId::GenericPeq, "Any other equalizer"),
    (
        FormatId::Convolver,
        "A convolver or a music app (DAW) plugin",
    ),
];

fn index_page(title: &str, site: &Site<'_>) -> String {
    let (opening, sounds) = match site.readme_head.find("\n## ") {
        Some(i) => site.readme_head.split_at(i),
        None => (site.readme_head, ""),
    };
    let mut body = String::new();
    let _ = writeln!(body, "<h1>{}</h1>", escape(title));
    body.push_str(&markdown(opening));

    body.push_str("<div class=\"start\">\n<p><strong>Start here.</strong> You only need one of these: the one for what you use.</p>\n<ul>\n");
    for (format, situation) in START_HERE {
        if let Some(app) = site
            .apps
            .iter()
            .find(|a| a.format == format && a.saved.is_ok())
        {
            let _ = writeln!(
                body,
                "<li>{situation}: <a href=\"{}\">{}</a></li>",
                href(&[app.folder.as_ref(), PAGE.as_ref()]),
                escape(&app.folder)
            );
        }
    }
    body.push_str("</ul>\n</div>\n");

    if let Some(note) = volume_note(site) {
        let _ = writeln!(body, "<div class=\"note\"><p>{note}</p></div>");
    }

    body.push_str("<h2>Apps</h2>\n<div class=\"cards\">\n");
    for app in &site.apps {
        let name = escape(&app.folder);
        let who = escape(who_for(app.format));
        match &app.saved {
            Ok(_) => {
                let _ = writeln!(
                    body,
                    "<a class=\"card\" href=\"{}\"><h3>{name}</h3><p>{who}</p><span class=\"go\">Files and steps →</span></a>",
                    href(&[app.folder.as_ref(), PAGE.as_ref()])
                );
            }
            Err(reason) => {
                let _ = writeln!(
                    body,
                    "<div class=\"card\"><h3>{name}</h3><p>{who}</p><p class=\"warn\">Not saved: {}</p></div>",
                    escape(reason)
                );
            }
        }
    }
    body.push_str("</div>\n");
    body.push_str(&markdown(sounds));
    document(title, &body)
}

/// The note on turning the volume up, once for the whole folder.
fn volume_note(site: &Site<'_>) -> Option<String> {
    let mut amounts: Vec<&str> = site
        .apps
        .iter()
        .filter_map(|a| a.saved.as_ref().ok())
        .filter_map(|s| s.sheet.volume_raise_db.as_deref())
        .collect();
    let value = |s: &str| s.parse::<f64>().unwrap_or(0.0);
    amounts.sort_by(|a, b| value(a).total_cmp(&value(b)));
    let (low, high) = (*amounts.first()?, *amounts.last()?);
    Some(if low == high {
        inline(&raise_volume_note(low))
    } else {
        format!(
            "{} The exact figure differs a little between apps: each app's page gives its own.",
            inline(&raise_volume_note(&format!("{low} to {high}")))
        )
    })
}

fn app_page(
    title: &str,
    site: &Site<'_>,
    app: &App,
    saved: &Saved,
    dir: &Path,
    files: &[OsString],
) -> String {
    let back = "<nav><a href=\"../index.html\">← All apps</a></nav>\n";
    let mut body = String::from(back);
    let _ = writeln!(body, "<h1>{}</h1>", escape(&app.folder));
    let _ = writeln!(body, "<p>{}</p>", escape(who_for(app.format)));
    let _ = writeln!(
        body,
        "<p class=\"muted\">What it is: {}. {}. {}.</p>",
        escape(&app.what_it_is),
        escape(&app.closeness),
        escape(&saved.check)
    );

    body.push_str("<h2>Which file to pick</h2>\n");
    if files.iter().any(|f| is_combined(&f.to_string_lossy())) {
        let _ = writeln!(body, "<p>{}</p>", escape(WHICH_KIND));
    }
    let groups = group_files(&site.sounds, &saved.files, files);
    for (i, sound) in site.sounds.iter().enumerate() {
        let recommended = i == 0;
        if i == 1 {
            body.push_str("<h2>Other sounds</h2>\n");
        }
        let reason = saved.not_saved.iter().find(|(n, _)| *n == sound.name);
        if groups.by_sound[i].is_empty() && reason.is_none() {
            continue;
        }
        let (class, tag) = if recommended {
            ("sound rec", " <span class=\"tag\">Recommended</span>")
        } else {
            ("sound", "")
        };
        let _ = writeln!(
            body,
            "<section class=\"{class}\">\n<h3>{}{tag}</h3>\n<p>{}.</p>",
            escape(&sound.name),
            escape(&capitalized(&sound.sounds_like))
        );
        if let Some((_, reason)) = reason {
            let _ = writeln!(body, "<p class=\"warn\">Not saved: {}</p>", escape(reason));
        }
        file_list(&mut body, dir, &groups.by_sound[i]);
        body.push_str("</section>\n");
    }
    if !groups.rest.is_empty() {
        body.push_str("<h2>Other files in this folder</h2>\n<section class=\"sound\">\n");
        file_list(&mut body, dir, &groups.rest);
        body.push_str("</section>\n");
    }

    let _ = writeln!(body, "<h2>{NOTES_HEADING}</h2>\n<div class=\"note\">\n<ul>");
    for note in &saved.sheet.notes {
        let _ = writeln!(body, "<li>{}</li>", inline(note));
    }
    body.push_str("</ul>\n</div>\n");

    let _ = writeln!(
        body,
        "<h2>{STEPS_HEADING}</h2>\n<p>{}</p>\n<ol class=\"steps\">",
        inline(&saved.steps_note)
    );
    for step in &saved.sheet.steps {
        let _ = write!(body, "<li>{}", inline(&step.text));
        if let Some(command) = &step.command {
            let _ = write!(body, "\n<pre><code>{}</code></pre>", escape(command));
        }
        if !step.points.is_empty() {
            body.push_str("\n<ul>\n");
            for point in &step.points {
                let _ = writeln!(body, "<li>{}</li>", inline(point));
            }
            body.push_str("</ul>");
        }
        body.push_str("</li>\n");
    }
    body.push_str("</ol>\n");
    body.push_str(back);
    document(&format!("{} – {title}", app.folder), &body)
}

struct Listed<'a> {
    file: &'a OsString,
    combined: bool,
    volume_back: bool,
}

struct Groups<'a> {
    /// One list per sound, in the sounds' order: separate files first.
    by_sound: Vec<Vec<Listed<'a>>>,
    rest: Vec<Listed<'a>>,
}

fn group_files<'a>(
    sounds: &[Sound],
    written: &[(String, Vec<String>)],
    files: &'a [OsString],
) -> Groups<'a> {
    let mut groups = Groups {
        by_sound: sounds.iter().map(|_| Vec::new()).collect(),
        rest: Vec::new(),
    };
    for file in files {
        let name = file.to_string_lossy();
        let (stem, ext) = name
            .rsplit_once('.')
            .map_or((name.as_ref(), String::new()), |(s, e)| {
                (s, format!(".{e}"))
            });
        let (stem, combined) = match stem.strip_suffix(ONE_EQ_SUFFIX) {
            Some(plain) => (plain, true),
            None => (stem, false),
        };
        let volume_back = is_volume_back(&name);
        let stem = stem.strip_suffix(VOLUME_BACK_SUFFIX).unwrap_or(stem);
        let plain_name = format!("{stem}{ext}");
        // The file saved for a sound; else (a file of the same name without the one-EQ
        // mark); else a name that holds the sound's name.
        let saved_for = |wanted: &str| {
            sounds.iter().position(|s| {
                written
                    .iter()
                    .any(|(n, f)| *n == s.name && f.iter().any(|f| *f == wanted))
            })
        };
        let sound = saved_for(&name)
            .or_else(|| saved_for(&plain_name))
            .or_else(|| sound_named_in(sounds, stem));
        let listed = Listed {
            file,
            combined,
            volume_back,
        };
        match sound {
            Some(i) => groups.by_sound[i].push(listed),
            None => groups.rest.push(listed),
        }
    }
    for list in &mut groups.by_sound {
        list.sort_by_key(|l| (l.combined, l.volume_back));
    }
    groups
}

/// The sound whose name appears in `stem` as whole words ("flat" is not in "flatfield").
fn sound_named_in(sounds: &[Sound], stem: &str) -> Option<usize> {
    let words = |s: &str| -> Vec<String> {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect()
    };
    let have = words(stem);
    sounds
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            [words(&s.name), words(&safe_channel_stem(&s.name))]
                .into_iter()
                .filter(|w| !w.is_empty() && have.windows(w.len()).any(|h| h == w.as_slice()))
                .map(|w| w.concat().len())
                .max()
                .map(|len| (len, i))
        })
        .max_by_key(|&(len, _)| len)
        .map(|(_, i)| i)
}

fn file_list(body: &mut String, dir: &Path, files: &[Listed<'_>]) {
    if files.is_empty() {
        return;
    }
    // The two kinds are only worth naming where there is a choice between them.
    let both_kinds = files.iter().any(|f| f.combined);
    let volume_back = files.iter().any(|f| f.volume_back);
    body.push_str("<ul class=\"files\">\n");
    for f in files {
        let _ = write!(
            body,
            "<li><a href=\"{}\">{}</a>",
            href(&[f.file.as_os_str()]),
            escape(&f.file.to_string_lossy())
        );
        if volume_back {
            let label = if !f.volume_back {
                EXACT_LABEL
            } else if has_high_pass(&dir.join(f.file)) {
                VOLUME_BACK_HIGH_PASS_LABEL
            } else {
                VOLUME_BACK_LABEL
            };
            let _ = write!(body, " <span class=\"kind\">{label}</span>");
        } else if both_kinds {
            let label = if f.combined {
                COMBINED_LABEL
            } else {
                SEPARATE_LABEL
            };
            let _ = write!(body, " <span class=\"kind\">{label}</span>");
        }
        body.push_str("</li>\n");
    }
    body.push_str("</ul>\n");
}

/// A relative link made of `parts`, each percent-encoded.
fn href(parts: &[&std::ffi::OsStr]) -> String {
    let mut out = String::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            out.push('/');
        }
        for &b in part.as_encoded_bytes() {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                out.push(char::from(b));
            } else {
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Escaped text with its `**bold**` and `` `code` `` marks turned into HTML.
fn inline(s: &str) -> String {
    let escaped = escape(s);
    let mut out = String::with_capacity(escaped.len());
    let mut rest = escaped.as_str();
    let (mut bold, mut code) = (false, false);
    while let Some(c) = rest.chars().next() {
        if c == '`' {
            out.push_str(if code { "</code>" } else { "<code>" });
            code = !code;
            rest = &rest[1..];
        } else if !code && rest.starts_with("**") {
            out.push_str(if bold { "</strong>" } else { "<strong>" });
            bold = !bold;
            rest = &rest[2..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// The few kinds of line in the README's opening: `## ` headings, `- ` points and
/// paragraphs. Its `# ` title is the page's own heading, so it is left out.
fn markdown(md: &str) -> String {
    let mut out = String::new();
    let mut in_list = false;
    for line in md.lines().map(str::trim) {
        let point = line.strip_prefix("- ");
        if in_list && point.is_none() {
            out.push_str("</ul>\n");
            in_list = false;
        }
        if let Some(point) = point {
            if !in_list {
                out.push_str("<ul>\n");
                in_list = true;
            }
            let _ = writeln!(out, "<li>{}</li>", inline(point));
        } else if let Some(heading) = line.strip_prefix("## ") {
            let _ = writeln!(out, "<h2>{}</h2>", inline(heading));
        } else if !line.is_empty() && !line.starts_with("# ") {
            let _ = writeln!(out, "<p>{}</p>", inline(line));
        }
    }
    if in_list {
        out.push_str("</ul>\n");
    }
    out
}

fn capitalized(s: &str) -> String {
    let mut chars = s.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

fn document(title: &str, body: &str) -> String {
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<title>{}</title>\n<style>\n{STYLE}</style>\n</head>\n<body>\n<main>\n<div class=\"brand\"><span class=\"mark\"></span>flatfield</div>\n{body}</main>\n</body>\n</html>\n",
        escape(title)
    )
}

/// "Studio graphite" (docs/ui-tokens.md): light by default, dark when the system is.
const STYLE: &str = r#":root {
  color-scheme: light dark;
  --bg: #FBFAF8; --card: #FFFFFF; --input: #FFFFFF; --border: #DDD9D2;
  --text: #17161A; --muted: #6B6770;
  --accent: #E9A320; --accent-on: #17161A; --accent-text: #B7790F; --tint: #FBEFD3;
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: #171619; --card: #1C1B1E; --input: #232225; --border: #3A383C;
    --text: #F4F2EE; --muted: #8C898C;
    --accent: #F5B52E; --accent-on: #171619; --accent-text: #F5B52E; --tint: #3E331C;
  }
}
* { box-sizing: border-box; }
body {
  margin: 0; background: var(--bg); color: var(--text);
  font: 14px/1.6 Inter, system-ui, sans-serif; overflow-wrap: anywhere;
}
main { max-width: 720px; margin: 0 auto; padding: 24px 16px 48px; }
h1 { font-size: 28px; line-height: 1.25; font-weight: 600; margin: 16px 0 12px; }
h2 { font-size: 18px; font-weight: 600; margin: 32px 0 12px; color: var(--accent-text); }
h3 { font-size: 18px; font-weight: 600; margin: 0 0 4px; }
p { margin: 0 0 12px; }
ul, ol { margin: 0; padding-left: 20px; }
li { margin: 0 0 8px; }
a { color: var(--text); text-decoration-color: var(--accent); text-decoration-thickness: 2px; text-underline-offset: 3px; }
code, pre { font-family: "JetBrains Mono", ui-monospace, monospace; font-size: 12.5px; overflow-wrap: anywhere; }
code { background: var(--input); border: 1px solid var(--border); border-radius: 6px; padding: 0 4px; box-decoration-break: clone; -webkit-box-decoration-break: clone; }
pre { background: var(--input); border: 1px solid var(--border); border-radius: 6px; padding: 8px 12px; margin: 8px 0 0; white-space: pre-wrap; }
pre code { background: none; border: 0; padding: 0; }
nav { margin: 16px 0; }
nav a { display: inline-block; padding: 4px 0; color: var(--accent-text); font-weight: 600; text-decoration: none; }
.brand { display: flex; align-items: center; gap: 8px; font-size: 18px; font-weight: 600; letter-spacing: -0.02em; }
.mark { width: 20px; height: 20px; border-radius: 6px; border: 1px solid var(--border); background: linear-gradient(var(--accent), var(--accent)) center / 12px 2px no-repeat #171619; }
.muted { color: var(--muted); }
.warn { color: var(--accent-text); font-weight: 600; }
.start, .sound, .card { background: var(--card); border: 1px solid var(--border); border-radius: 8px; padding: 16px; margin: 0 0 16px; }
.note { background: var(--tint); border: 1px solid var(--border); border-radius: 8px; padding: 16px; margin: 0 0 16px; }
.start p, .note p, .note li:last-child, .start li:last-child, .files li:last-child { margin-bottom: 0; }
.start ul { margin-top: 8px; }
.cards { display: grid; gap: 16px; }
.card { display: block; margin: 0; text-decoration: none; }
.card p { margin: 0 0 8px; }
a.card:hover, a.card:focus-visible { border-color: var(--accent); }
.go { color: var(--accent-text); font-weight: 600; }
.rec { border: 2px solid var(--accent); background: var(--tint); }
.sound p { margin: 0 0 8px; }
.tag { display: inline-block; background: var(--accent); color: var(--accent-on); font-size: 12px; font-weight: 600; border-radius: 999px; padding: 0 8px; vertical-align: 2px; margin-left: 4px; }
.files { list-style: none; padding: 0; }
.files a { display: inline-block; padding: 4px 0; font-family: "JetBrains Mono", ui-monospace, monospace; font-weight: 600; }
.kind { display: block; font-size: 12px; color: var(--muted); }
.rec .kind { color: var(--text); }
.steps > li { margin-bottom: 16px; padding-left: 4px; }
.steps ul { margin-top: 8px; }
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn sounds() -> Vec<Sound> {
        ["Laptop", "Flat", "Harman room", "B&K"]
            .map(|n| Sound {
                name: n.into(),
                sounds_like: "x".into(),
            })
            .to_vec()
    }

    /// A file no sound was saved as (a one-EQ file with a name of its own) is grouped by
    /// the sound's name as whole words: "flatfield" is not "Flat".
    #[test]
    fn files_are_grouped_by_whole_words_of_the_sound_name() {
        let s = sounds();
        for (stem, want) in [
            ("flatfield-eq-Laptop", Some(0)),
            ("flatfield-Flat", Some(1)),
            ("Harman_room_ALL_peq", Some(2)),
            ("Flatfield – B&K", Some(3)),
            ("camilladsp-BK", Some(3)),
            ("flatfield", None),
        ] {
            assert_eq!(sound_named_in(&s, stem), want, "{stem}");
        }
    }

    /// An app that saved nothing gets a card with the reason and no page or link.
    #[test]
    fn refused_app_has_a_reason_and_no_link() {
        let root = std::env::temp_dir().join(format!("flatfield-site-ref-{}", std::process::id()));
        fs::create_dir_all(&root).expect("temp dir");
        write(
            &root,
            &Site {
                readme_head: "# Flatfield correction: A <b>\n",
                sounds: sounds(),
                apps: vec![App {
                    folder: "EasyEffects".into(),
                    format: FormatId::Easyeffects,
                    what_it_is: "x".into(),
                    closeness: "y".into(),
                    saved: Err("levels too far <apart>".into()),
                }],
            },
        )
        .expect("write");
        let index = fs::read_to_string(root.join(PAGE)).expect("index");
        let made_folder = root.join("EasyEffects").exists();
        let _ = fs::remove_dir_all(&root);
        assert!(
            index.contains("Not saved: levels too far &lt;apart&gt;"),
            "{index}"
        );
        assert!(!index.contains("href="), "{index}");
        assert!(!made_folder);
    }
}
