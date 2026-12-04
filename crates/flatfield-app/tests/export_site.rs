//! "Save all formats" also makes the folder a small static web site: `index.html` plus
//! one page per app folder, saying the same as the README, linking every file, working
//! straight from disk (no network, no scripts).

use egui::Vec2;
use egui_kittest::{Harness, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::{FlatfieldApp, Screen};
use flatfield_audio::{
    Backend, Capture, DeviceInfo, FakeBackend, LoopStreamRequest, PlayRecordRequest, RecordRequest,
    Result, StreamConfigDesc,
};
use flatfield_dsp::sim::{Rng, SimSystem};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const CAL: &str = include_str!("fixtures/umik2_8107550.txt");

const SEPARATE: &str = "Separate EQ per speaker (best, if your app supports it)";
const COMBINED: &str =
    "One EQ for both speakers (for apps that only have one EQ; loses the left/right level match)";

/// This laptop's devices with fake audio behind them (as in `every_button.rs`), in a
/// room whose noise is steady and does not follow the level a sweep plays at.
struct Laptop {
    level: FakeBackend,
    measure: FakeBackend,
}

fn dev(name: &str, desc: &str, input: bool, output: bool) -> DeviceInfo {
    DeviceInfo {
        name: name.into(),
        is_input: input,
        is_output: output,
        is_default_input: false,
        is_default_output: false,
        is_measurement_mic: input && name.contains("UMIK"),
        default_input_config: input.then(|| StreamConfigDesc {
            channels: 2,
            sample_rate: 48_000,
            sample_format: "I32".into(),
        }),
        default_output_config: None,
        supported_sample_rates: vec![48_000],
        max_channels: 2,
        card_desc: Some(desc.into()),
    }
}

impl Laptop {
    fn new() -> Arc<Self> {
        let mut level = FakeBackend::delay_gain(240, 0.092);
        level.ambient = (0..48_000)
            .map(|i| 1e-4 * ((i * 7919 % 1000) as f64 / 500.0 - 1.0))
            .collect();
        let n = AtomicUsize::new(0);
        Arc::new(Self {
            level,
            measure: FakeBackend::with_closure(move |played| {
                let k = n.fetch_add(1, Ordering::SeqCst) + 1;
                let mut sys = SimSystem::laptop(48_000.0);
                sys.seed = k as u64;
                sys.snr_db = None;
                let mut y = sys.run(played, 48_000);
                let mut room = Rng::new(1_000 + k as u64);
                for v in &mut y {
                    *v += 3e-5 * room.gaussian();
                }
                y
            }),
        })
    }
}

impl Backend for Laptop {
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        let mut d = vec![
            dev("default", "", true, true),
            dev("front:CARD=PCH,DEV=0", "HDA Intel PCH", true, true),
            dev("front:CARD=UMIK2,DEV=0", "UMIK-2", true, false),
        ];
        d[0].card_desc = None;
        d[0].is_default_output = true;
        Ok(d)
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        self.measure.play_record(o, i, req)
    }
    fn record(&self, i: &str, req: RecordRequest) -> Result<Capture> {
        self.level.record(i, req)
    }
    fn play_loop(
        &self,
        o: &str,
        i: &str,
        req: LoopStreamRequest,
        on_chunk: &mut dyn FnMut(&[f64]),
    ) -> Result<()> {
        self.level.play_loop(o, i, req, on_chunk)
    }
}

const FRAME_CAP: usize = 2_000_000;

fn step_until(h: &mut Harness<'_, FlatfieldApp>, cond: impl Fn(&FlatfieldApp) -> bool) {
    for _ in 0..FRAME_CAP {
        h.step();
        if cond(h.state()) {
            return;
        }
        std::thread::yield_now();
    }
    panic!("condition never held");
}

fn click(h: &mut Harness<'_, FlatfieldApp>, label: &str) {
    h.get_all_by_label(label)
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no {label}"))
        .click();
    h.step();
    h.step();
}

fn click_scrolled(h: &mut Harness<'_, FlatfieldApp>, label: &str) {
    h.get_by_label(label).scroll_to_me();
    h.step();
    h.step();
    h.get_by_label(label).click_accesskit();
    h.step();
    h.step();
}

/// Two measured spots, reviewed, on the Export screen with every curve and app ready.
fn app_on_export() -> Harness<'static, FlatfieldApp> {
    let mut h = Harness::builder()
        .with_size(Vec2::new(960.0, 700.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, Laptop::new(), true);
            a.set_countdown_s(0.2);
            a
        });
    step_until(&mut h, |s| !s.devices_loading());
    h.step();
    h.state_mut().load_cal_bytes("8107550.txt", CAL.as_bytes());
    h.get_all_by_label("Measure")
        .next()
        .expect("Measure")
        .click();
    h.step();
    h.step();
    for _ in 0..2 {
        let lbl = format!("Measure spot {}", h.state().current_spot() + 1);
        click(&mut h, &lbl);
        step_until(&mut h, |s| !s.is_measuring());
        h.step();
        click(&mut h, "Next spot");
    }
    h.get_all_by_label("Review").next().expect("Review").click();
    h.step();
    h.step();
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    step_until(&mut h, |s| s.review_state().all_curves_ready());
    h.step();
    h.get_all_by_label("Export").next().expect("Export").click();
    h.step();
    h.step();
    assert_eq!(h.state().screen(), Screen::Export);
    step_until(&mut h, |s| {
        s.solved_review()
            .is_some_and(|r| s.export_state().is_ready_for(r))
    });
    h.step();
    h
}

/// Every quoted value that follows `attr=` in `html`.
fn attr_values(html: &str, attr: &str) -> Vec<String> {
    html.split(&format!(" {attr}=\""))
        .skip(1)
        .map(|rest| rest[..rest.find('"').expect("closing quote")].to_string())
        .collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).expect("percent escape"));
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).expect("utf-8")
}

/// The file a relative `href` on `page` points at, with `..` resolved.
fn resolve(page: &Path, href: &str) -> PathBuf {
    assert!(
        !href.contains([' ', '(', ')']),
        "{}: link not percent-encoded: {href}",
        page.display()
    );
    assert!(
        !href.contains(':') && !href.starts_with('/'),
        "{}: link not relative: {href}",
        page.display()
    );
    let mut out = page.parent().unwrap().to_path_buf();
    for part in Path::new(&percent_decode(href)).components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(p) => out.push(p),
            _ => panic!("odd link {href}"),
        }
    }
    out
}

fn links(page: &Path, html: &str) -> Vec<PathBuf> {
    attr_values(html, "href")
        .iter()
        .map(|h| resolve(page, h))
        .collect()
}

/// What a reader sees: no tags, entities decoded, runs of blanks as one.
fn visible_text(html: &str) -> String {
    let body = &html[html.find("<body").expect("body")..];
    let mut out = String::new();
    let mut rest = body;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let end = i + rest[i..].find('>').expect("tag end");
        let tag = rest[i + 1..end].trim_start_matches('/');
        let name = tag.split(|c: char| !c.is_ascii_alphanumeric()).next();
        if !matches!(name, Some("strong" | "code" | "a")) {
            out.push(' ');
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    let out = out
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    squash(&out)
}

fn squash(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The sentences of one app's README section from "Before you start" to its end: notes,
/// numbered steps, their sub-points and commands, without Markdown marks.
fn readme_sentences(section: &str) -> Vec<String> {
    let from = section
        .find("Before you start (important)")
        .expect("notes heading");
    section[from..]
        .lines()
        .skip(1)
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("```"))
        .map(|l| {
            let l = l.strip_prefix("- ").unwrap_or(l);
            let l = match l.split_once(". ") {
                Some((n, rest)) if n.chars().all(|c| c.is_ascii_digit()) => rest,
                _ => l,
            };
            squash(&l.replace("**", "").replace('`', ""))
        })
        .collect()
}

/// The `<li>` that holds the link to `href`.
fn item_of<'a>(html: &'a str, href: &str) -> &'a str {
    let at = html
        .find(&format!("href=\"{href}\""))
        .unwrap_or_else(|| panic!("no link {href}"));
    let start = html[..at].rfind("<li").expect("in a list item");
    &html[start..at + html[at..].find("</li>").expect("item end")]
}

#[test]
fn save_all_formats_makes_a_small_web_site_of_the_folder() {
    let mut h = app_on_export();
    let tmp = std::env::temp_dir().join(format!("flatfield-site-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    // The session name is free text: it must be escaped on the pages.
    let name = "Desk <b> & \"room\"";
    let root = tmp.join(name);
    // Files that appear in the app folders next to the ones saved now (the "one EQ for
    // both speakers" files) must be picked up by looking in the folder.
    let apo_combined = "flatfield-Laptop (one EQ for both speakers).txt";
    let generic_combined = "Harman_room_peq (one EQ for both speakers).txt";
    for (folder, file) in [
        ("Equalizer APO", apo_combined),
        ("Generic EQ list", generic_combined),
    ] {
        std::fs::create_dir_all(root.join(folder)).unwrap();
        std::fs::write(root.join(folder).join(file), "Preamp: -6 dB\n").unwrap();
    }
    h.state_mut().export_state_mut().set_parent_folder(&tmp);
    h.state_mut().export_state_mut().set_name(name);
    h.step();
    click(&mut h, "Save all formats");
    assert!(h.state().export_state().is_asking_to_overwrite());
    h.step();
    click_scrolled(&mut h, "Save over them");
    step_until(&mut h, |s| {
        !s.export_state().is_saving() && s.export_state().has_saved()
    });

    // A copy for looking at in a browser.
    if let Some(keep) = std::env::var_os("FLATFIELD_SITE_KEEP") {
        copy_dir(&root, Path::new(&keep));
    }

    let readme = std::fs::read_to_string(root.join("README.md")).unwrap();
    let results = h.state().export_state().results().to_vec();
    let index_path = root.join("index.html");
    let index = std::fs::read_to_string(&index_path).expect("index.html written");
    let index_links = links(&index_path, &index);
    let index_text = visible_text(&index);

    assert!(
        index.contains("Desk &lt;b&gt; &amp; &quot;room&quot;"),
        "session name, escaped"
    );
    assert!(!index.contains("<b>"), "unescaped name");
    assert!(index_text.contains("Start here"), "{index_text}");
    assert!(index_text.contains("Made on "), "date: {index_text}");
    assert_eq!(
        index_text.matches("Never go above 100%").count(),
        1,
        "the volume note, once: {index_text}"
    );
    let raise = readme
        .split("(or your speakers' volume dial) by about **")
        .nth(1)
        .and_then(|s| s.split(" dB**").next())
        .expect("README states the raise");
    assert!(index_text.contains(raise), "{raise} dB: {index_text}");

    let mut pages = vec![(index_path.clone(), index.clone())];
    assert!(results.len() >= 6);
    for res in &results {
        let ok = res.outcome.as_ref().expect("saved");
        let dir = root.join(&res.plain_name);
        let page_path = dir.join("index.html");
        assert!(
            index_links.contains(&page_path),
            "index does not link {}: {index_links:?}",
            page_path.display()
        );
        let page = std::fs::read_to_string(&page_path).expect("app page");
        let page_links = links(&page_path, &page);
        assert!(
            page_links.contains(&index_path),
            "{}: no way back",
            res.plain_name
        );
        let mut files = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let file = entry.unwrap().path();
            if file == page_path {
                continue;
            }
            files += 1;
            assert!(
                page_links.contains(&file),
                "{}: no link to {}",
                res.plain_name,
                file.display()
            );
        }
        assert!(files >= ok.written_files.len());
        let text = visible_text(&page);
        let rec = text.find("Recommended").expect("recommended marked");
        let others = text.find("Other sounds").expect("others listed after");
        assert!(rec < others, "{}: recommended first", res.plain_name);

        // One source of text: every sentence of this app's README steps is on its page.
        let start = readme
            .find(&format!("\n## {}\n", res.plain_name))
            .expect("README section");
        let section = &readme[start + 1..];
        let section = &section[..section.find("\n## ").unwrap_or(section.len())];
        let sentences = readme_sentences(section);
        assert!(sentences.len() >= 6, "{sentences:?}");
        for s in sentences {
            assert!(
                text.contains(&s),
                "{}: page lacks {s:?}\n{text}",
                res.plain_name
            );
        }
        assert!(
            readme.contains("index.html"),
            "README points at the web page"
        );
        // Saved pages are Flatfield's own files: the next save removes them.
        let list = std::fs::read_to_string(root.join(".flatfield-files")).unwrap();
        assert!(
            list.lines()
                .any(|l| l == format!("{}/index.html", res.plain_name)),
            "{list}"
        );
        pages.push((page_path, page));
    }

    // The planted files are linked and labelled, next to the separate ones.
    for (folder, file, encoded, curve) in [
        (
            "Equalizer APO",
            apo_combined,
            "flatfield-Laptop%20%28one%20EQ%20for%20both%20speakers%29.txt",
            "Laptop",
        ),
        (
            "Generic EQ list",
            generic_combined,
            "Harman_room_peq%20%28one%20EQ%20for%20both%20speakers%29.txt",
            "Harman room",
        ),
    ] {
        let page = &std::fs::read_to_string(root.join(folder).join("index.html")).unwrap();
        let item = visible_text(&format!("<body>{}", item_of(page, encoded)));
        assert!(item.contains(file) && item.contains(COMBINED), "{item}");
        assert!(!item.contains(SEPARATE), "{item}");
        // It sits in its own curve's group, with that curve's separate file(s).
        let at = page.find(encoded).unwrap();
        let group = &page[page[..at].rfind("<section").unwrap()..];
        let group = &group[..group.find("</section>").unwrap()];
        assert!(
            visible_text(&format!("<body>{group}")).starts_with(curve),
            "{group}"
        );
        assert!(group.contains(SEPARATE), "{group}");
    }
    // Nothing to tell apart where there is only one kind.
    let pipewire = std::fs::read_to_string(root.join("PipeWire/index.html")).unwrap();
    assert!(!pipewire.contains(COMBINED) && !pipewire.contains(SEPARATE));

    for (path, html) in &pages {
        for target in links(path, html) {
            assert!(
                target.is_file(),
                "{}: dead link {}",
                path.display(),
                target.display()
            );
        }
        let mut outside = attr_values(html, "href");
        outside.extend(attr_values(html, "src"));
        outside.extend(
            html.split("@import")
                .skip(1)
                .map(|s| s[..s.find(';').unwrap_or(s.len())].to_string()),
        );
        for v in outside {
            assert!(
                !v.contains("http://") && !v.contains("https://"),
                "{}: reaches outside: {v}",
                path.display()
            );
        }
        assert!(!html.contains("<script"), "{}: script", path.display());
        assert!(html.contains("prefers-color-scheme: dark"));
        assert!(html.contains("overflow-wrap: anywhere"));
    }
    let _ = std::fs::remove_dir_all(&tmp);
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let p = e.unwrap().path();
        let dest = to.join(p.file_name().unwrap());
        if p.is_dir() {
            copy_dir(&p, &dest);
        } else {
            std::fs::copy(&p, &dest).unwrap();
        }
    }
}
