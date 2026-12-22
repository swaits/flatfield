//! Offscreen wgpu walkthrough screenshots for `README.md` (`#[ignore]`: writes PNGs).
//!
//! Usage:
//! ```sh
//! cp "/home/swaits/.local/share/flatfield/sessions/2026-12-08 21-41 Laptop.flatfield" /tmp/readme-2141.flatfield
//! FLATFIELD_OWNER_SESSION=/tmp/readme-2141.flatfield \
//!   FLATFIELD_SHOTS=docs/images \
//!   prlimit --core=1:1 -- cargo test -p flatfield-app --test chart_screens readme_shots:: -- --ignored --nocapture
//! rm -f /tmp/readme-2141.flatfield
//! ```

use egui::Vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT as _, Queryable as _};
use flatfield_app::{FlatfieldApp, RecentSessions, Screen, ThemeMode, synthetic_laptop_backend};
use flatfield_audio::backend::{LoopStreamRequest, PlayRecordRequest, RecordRequest};
use flatfield_audio::{Backend, Capture, DeviceInfo, Result as AudioResult};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Wraps `synthetic_laptop_backend()` with realistic device names so the bottom status bar
/// reads cleanly in documentation screenshots.
struct CleanNamesBackend {
    inner: Arc<dyn Backend>,
}

impl CleanNamesBackend {
    fn to_inner_output(name: &str) -> &str {
        if name == "Built-in speakers" {
            "Fake Output"
        } else {
            name
        }
    }

    fn to_inner_input(name: &str) -> &str {
        if name == "miniDSP UMIK-2" {
            "Fake UMIK-1"
        } else {
            name
        }
    }
}

impl Backend for CleanNamesBackend {
    fn checks_mic_volume(&self, i: &str) -> bool {
        self.inner.checks_mic_volume(i)
    }

    fn devices(&self) -> AudioResult<Vec<DeviceInfo>> {
        let mut devs = self.inner.devices()?;
        for d in &mut devs {
            if d.name == "Fake Output" {
                d.name = "Built-in speakers".to_string();
            } else if d.name == "Fake UMIK-1" {
                d.name = "miniDSP UMIK-2".to_string();
            }
        }
        Ok(devs)
    }

    fn play_record(
        &self,
        output_name: &str,
        input_name: &str,
        req: PlayRecordRequest,
    ) -> AudioResult<Capture> {
        self.inner.play_record(
            Self::to_inner_output(output_name),
            Self::to_inner_input(input_name),
            req,
        )
    }

    fn record(&self, input_name: &str, req: RecordRequest) -> AudioResult<Capture> {
        self.inner.record(Self::to_inner_input(input_name), req)
    }

    fn effects_note(&self) -> Option<String> {
        self.inner.effects_note()
    }

    fn play_loop(
        &self,
        output_name: &str,
        input_name: &str,
        req: LoopStreamRequest,
        on_chunk: &mut dyn FnMut(&[f64]),
    ) -> AudioResult<()> {
        self.inner.play_loop(
            Self::to_inner_output(output_name),
            Self::to_inner_input(input_name),
            req,
            on_chunk,
        )
    }
}

fn step_until(h: &mut Harness<'_, FlatfieldApp>, what: &str, done: impl Fn(&FlatfieldApp) -> bool) {
    let started = std::time::Instant::now();
    while !done(h.state()) {
        h.step();
        std::thread::sleep(std::time::Duration::from_millis(10));
        assert!(started.elapsed().as_secs() < 900, "{what} did not finish");
    }
    h.run_steps(4);
}

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("flatfield-readme-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn build_app(dir: &Path) -> Harness<'static, FlatfieldApp> {
    let (sessions, recents) = (
        dir.join("sessions"),
        RecentSessions::at(dir.join("recent.json")),
    );
    let backend: Arc<dyn Backend> = Arc::new(CleanNamesBackend {
        inner: synthetic_laptop_backend(),
    });
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .with_render_cursor(false)
        .wgpu()
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, backend, false);
            a.set_cal_store(None);
            a.set_session_store(Some(sessions), Some(recents));
            a.set_theme_mode(ThemeMode::Dark);
            a.set_countdown_s(0.0);
            a
        });
    step_until(&mut h, "devices", |s| !s.devices_loading());
    h
}

fn click_button(h: &mut Harness<'_, FlatfieldApp>, label: &str) {
    h.get_all_by_label(label)
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no button {label:?}"))
        .click();
    h.run_steps(4);
}

#[test]
#[ignore = "writes offscreen setup screenshots to FLATFIELD_SHOTS"]
fn render_stereo_setup() {
    let out = PathBuf::from(std::env::var_os("FLATFIELD_SHOTS").expect("set FLATFIELD_SHOTS"));
    std::fs::create_dir_all(&out).unwrap();
    let dir = temp_dir("stereo");
    let mut h = build_app(&dir);
    click_button(&mut h, "New measurement");
    for label in ["Stereo", "Add subwoofer"] {
        h.get_by_label(label).click();
        h.run_steps(4);
    }
    assert!(h.state().has_subwoofer());
    h.render().unwrap().save(out.join("stereo.png")).unwrap();
    click_button(&mut h, "Add seat");
    assert_eq!(h.state().spot_count(), 2);
    h.set_size(Vec2::new(390.0, 844.0));
    h.run_steps(5);
    h.render()
        .unwrap()
        .save(out.join("stereo-phone.png"))
        .unwrap();
    h.get_by_label("Home theater").click();
    h.run_steps(4);
    h.render()
        .unwrap()
        .save(out.join("theater-phone.png"))
        .unwrap();
    drop(h);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[ignore = "writes screenshots"]
fn render_readme_walkthrough() {
    let session_path =
        std::env::var("FLATFIELD_OWNER_SESSION").expect("set FLATFIELD_OWNER_SESSION");
    let out = std::env::var_os("FLATFIELD_SHOTS").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/images"),
        PathBuf::from,
    );
    std::fs::create_dir_all(&out).unwrap();

    // 1. Setup ("What are you tuning?")
    let dir1 = temp_dir("setup");
    let mut h1 = build_app(&dir1);
    click_button(&mut h1, "New measurement");
    assert_eq!(h1.state().screen(), Screen::Scenario);
    h1.run_steps(4);
    let p1 = out.join("01-setup.png");
    h1.render().expect("render 01-setup").save(&p1).unwrap();
    println!("saved {}", p1.display());
    drop(h1);
    let _ = std::fs::remove_dir_all(&dir1);

    // 2–4. Open the real Laptop session and render Measure, Review, Export.
    let dir2 = temp_dir("session");
    let mut h = build_app(&dir2);
    h.state_mut().open_session(&session_path);
    assert_eq!(h.state().error_message(), None);
    step_until(&mut h, "review solve", |s| {
        !s.is_solving() && s.solved_review().is_some()
    });
    assert_eq!(h.state().screen(), Screen::Review);
    println!(
        "summary: {}",
        h.state().solved_review().unwrap().summary_sentence
    );

    // 3. Review
    let p3 = out.join("03-review.png");
    h.render().expect("render 03-review").save(&p3).unwrap();
    println!("saved {}", p3.display());

    // 2. Measure
    h.state_mut().set_screen(Screen::Measure);
    h.run_steps(4);
    let p2 = out.join("02-measure.png");
    h.render().expect("render 02-measure").save(&p2).unwrap();
    println!("saved {}", p2.display());

    // 4. Export (ready to save all formats)
    h.state_mut().set_screen(Screen::Export);
    h.state_mut()
        .export_state_mut()
        .set_name("2026-12-08 Framework 13 Speakers");
    step_until(&mut h, "export ready", |s| {
        s.solved_review()
            .is_some_and(|r| s.export_state().is_ready_for(r))
    });
    let p4 = out.join("04-export.png");
    h.render().expect("render 04-export").save(&p4).unwrap();
    println!("saved {}", p4.display());

    drop(h);
    let _ = std::fs::remove_dir_all(&dir2);
}
