//! Accessibility, keyboard navigation, focus ring, and responsive layout checks (item 4.4).

use super::every_button::{
    CAL, Laptop, app_sized, click, finish_all_spots, save_into, step_until, wait_export_ready,
    wait_saved,
};
use egui::{Key, Rect, Role, Vec2};
use egui_kittest::{Harness, Node, kittest::NodeT as _, kittest::Queryable as _};
use flatfield_app::{FlatfieldApp, Screen, ThemeMode};
use flatfield_audio::{
    Backend, Capture, DeviceInfo, LoopStreamRequest, PlayRecordRequest, RecordRequest, Result,
    StreamConfigDesc,
};
use flatfield_session::{RecentSessions, Session};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

fn node_id(n: &Node<'_>) -> String {
    let a = n.accesskit_node();
    let r = n.rect();
    format!(
        "{:?}:{:?}:[{:.0},{:.0},{:.0},{:.0}]",
        a.role(),
        a.label(),
        r.left(),
        r.top(),
        r.width(),
        r.height()
    )
}

type TreeNode = (Role, Option<String>, Rect);

fn collect_tree(h: &Harness<'_, FlatfieldApp>) -> (Vec<TreeNode>, Vec<TreeNode>) {
    let (mut focusable, mut buttons) = (Vec::new(), Vec::new());
    let win = h.ctx.content_rect();
    let bar_top = h
        .state()
        .bottom_bar_rect()
        .map_or(win.bottom() - 72.0, |r| r.top());
    fn walk(
        n: Node<'_>,
        win: Rect,
        bar_top: f32,
        focusable: &mut Vec<TreeNode>,
        buttons: &mut Vec<TreeNode>,
    ) {
        let a = n.accesskit_node();
        let role = a.role();
        if !matches!(role, Role::Window | Role::Pane | Role::GenericContainer) {
            let label = a.label();
            let r = a.raw_bounds().map_or(Rect::ZERO, |_| n.rect());
            let clipped = r.left() >= 64.0 && r.top() < bar_top && r.bottom() > bar_top + 2.0;
            if a.data().supports_action(egui::accesskit::Action::Focus) && !a.is_disabled() {
                focusable.push((role, label.clone(), r));
            }
            if matches!(
                role,
                Role::Button | Role::RadioButton | Role::ComboBox | Role::Link
            ) && !a.is_disabled()
                && r.is_positive()
                && !clipped
                && win.expand(1.0).intersects(r)
            {
                buttons.push((role, label, r));
            }
        }
        n.children()
            .for_each(|c| walk(c, win, bar_top, focusable, buttons));
    }
    walk(h.root(), win, bar_top, &mut focusable, &mut buttons);
    (focusable, buttons)
}

fn find_focused(n: Node<'_>) -> Option<(String, Role, Option<String>, Rect)> {
    for c in n.children() {
        let a = c.accesskit_node();
        if a.is_focused() && a.role() != Role::Window {
            return Some((node_id(&c), a.role(), a.label(), c.rect()));
        }
        if let Some(hit) = find_focused(c) {
            return Some(hit);
        }
    }
    None
}

fn walk_tab_ring(h: &mut Harness<'_, FlatfieldApp>) -> Vec<(Role, Option<String>, Rect)> {
    let mut visited = Vec::new();
    let mut first = None;
    for _ in 0..80 {
        h.key_press(Key::Tab);
        h.run_steps(2);
        let Some((id, role, label, rect)) = find_focused(h.root()) else {
            continue;
        };
        if first.as_ref() == Some(&id) {
            break;
        }
        first.get_or_insert(id);
        visited.push((role, label, rect));
    }
    visited
}

fn assert_accessible_screen(h: &mut Harness<'_, FlatfieldApp>, state_name: &str) {
    let (focusable, visible_buttons) = collect_tree(h);
    let unnamed: Vec<_> = focusable
        .iter()
        .filter(|(_, l, _)| l.as_deref().is_none_or(|s| s.trim().is_empty()))
        .map(|(role, _, r)| format!("{state_name}: unnamed focusable {role:?} at {r:?}"))
        .collect();
    assert!(unnamed.is_empty(), "{unnamed:#?}");

    let ring = walk_tab_ring(h);
    assert!(!ring.is_empty(), "{state_name}: Tab reached nothing");
    for (role, lbl, r) in &visible_buttons {
        assert!(
            ring.iter()
                .any(|(rr, rl, rrct)| rr == role && rl == lbl && (*rrct == *r || rl.is_some())),
            "{state_name}: visible {role:?} {lbl:?} at {r:?} never reached by Tab; ring={ring:?}"
        );
    }
    if let Some(bi) = ring.iter().position(|(_, lbl, _)| {
        lbl.as_deref() == Some("Back") || lbl.as_deref().is_some_and(|s| s.starts_with("Next: "))
    }) {
        let win_w = h.ctx.content_rect().width();
        let bar_top = h
            .state()
            .bottom_bar_rect()
            .map_or(h.ctx.content_rect().bottom() - 72.0, |r| r.top());
        let later: Vec<_> = ring[bi..]
            .iter()
            .filter(|(_, lbl, rect)| {
                let is_rail = (rect.left() < 275.0 && win_w >= 1100.0)
                    || (rect.left() < 68.0 && win_w < 1100.0);
                rect.top() < bar_top + 10.0 && !is_rail && lbl.as_deref() != Some("Home")
            })
            .collect();
        assert!(
            later.is_empty(),
            "{state_name}: page controls after bottom bar: {later:?}"
        );
    }
}

fn assert_layout_fits(h: &Harness<'_, FlatfieldApp>, state_name: &str) {
    let win = h.ctx.content_rect();
    let mut errors = BTreeSet::new();
    if let Some(page) = h.state().page_content_rect()
        && page.right() > win.right() + 0.5
    {
        errors.insert(format!(
            "{state_name}: page right {:.1} > {:.1}",
            page.right(),
            win.right()
        ));
    }
    fn walk_shapes(s: &egui::Shape, clip: Rect, out: &mut Vec<(String, Rect, Rect)>) {
        match s {
            egui::Shape::Vec(v) => v.iter().for_each(|x| walk_shapes(x, clip, out)),
            egui::Shape::Text(t) => out.push((
                t.galley.text().into(),
                t.galley.mesh_bounds.translate(t.pos.to_vec2()),
                clip,
            )),
            _ => {}
        }
    }
    let mut texts = Vec::new();
    h.output()
        .shapes
        .iter()
        .for_each(|c| walk_shapes(&c.shape, c.clip_rect, &mut texts));
    for (text, ink, clip) in texts {
        if text.trim().is_empty()
            || !ink.is_positive()
            || ink.bottom() <= clip.top()
            || ink.top() >= clip.bottom()
        {
            continue;
        }
        if clip.right() <= win.right() + 0.5 && clip.left() >= win.left() - 0.5 && text.len() > 60 {
            continue;
        }
        if ink.left() < win.left() - 0.5 || ink.right() > win.right() + 0.5 {
            errors.insert(format!(
                "{state_name}: text {text:?} outside window ({ink:?} vs {win:?})"
            ));
        }
        if ink.left() < clip.left() - 2.0 || ink.right() > clip.right() + 2.0 {
            errors.insert(format!(
                "{state_name}: text {text:?} clipped ({ink:?} vs {clip:?})"
            ));
        }
    }

    let bottom_top = h
        .state()
        .bottom_bar_rect()
        .map_or(win.bottom() - 72.0, |r| r.top());
    let (_, buttons) = collect_tree(h);
    let (mut rail, mut bottom, mut page) = (Vec::new(), Vec::new(), Vec::new());
    for (r, l, b) in buttons {
        let is_rail = (b.left() < 275.0 && win.width() >= 1100.0)
            || (b.left() < 68.0 && win.width() < 1100.0);
        let is_bottom_label = l.as_deref().is_some_and(|s| {
            matches!(
                s,
                "Back" | "Done" | "Keep spot" | "Measure this spot again" | "Measure again"
            ) || s.starts_with("Next: ")
                || s.starts_with("Spot ")
                || s.ends_with("up close")
        });
        if is_rail {
            rail.push((r, l, b));
        } else if b.top() >= bottom_top + 10.0 && b.bottom() <= win.bottom() && is_bottom_label {
            bottom.push((r, l, b));
        } else if b.top() < bottom_top {
            page.push((r, l, b));
        }
    }
    for group in [&rail, &bottom, &page] {
        for (i, (r1, l1, b1)) in group.iter().enumerate() {
            if b1.left() < win.left() - 0.5 || b1.right() > win.right() + 0.5 {
                errors.insert(format!(
                    "{state_name}: {r1:?} {l1:?} outside window ({b1:?} vs {win:?})"
                ));
            }
            for (r2, l2, b2) in &group[i + 1..] {
                if b1.shrink(1.0).intersects(b2.shrink(1.0)) {
                    errors.insert(format!(
                        "{state_name}: {r1:?} {l1:?} {b1:?} overlaps {r2:?} {l2:?} {b2:?}"
                    ));
                }
            }
        }
    }
    assert!(
        errors.is_empty(),
        "layout faults:\n{}",
        errors.into_iter().collect::<Vec<_>>().join("\n")
    );
}

struct LongNamesBackend(Arc<Laptop>);

impl Backend for LongNamesBackend {
    fn checks_mic_volume(&self, i: &str) -> bool {
        self.0.checks_mic_volume(i)
    }
    fn devices(&self) -> Result<Vec<DeviceInfo>> {
        let mut devs = self.0.devices()?;
        let long_out =
            "Studio Reference Monitor Audio Output Interface With Eighty Characters Long Name 0123";
        let long_in =
            "Precision Calibrated UMIK-2 Measurement Microphone Eighty Character Device Name 01";
        assert!(long_out.len() >= 80 && long_in.len() >= 80);
        devs.push(DeviceInfo {
            name: "hw:CARD=LongOut,DEV=0".into(),
            is_input: false,
            is_output: true,
            is_default_input: false,
            is_default_output: true,
            is_measurement_mic: false,
            default_input_config: None,
            default_output_config: None,
            supported_sample_rates: vec![48_000],
            max_channels: 2,
            card_desc: Some(long_out.into()),
        });
        devs.push(DeviceInfo {
            name: "hw:CARD=UMIK2Long,DEV=0".into(),
            is_input: true,
            is_output: false,
            is_default_input: false,
            is_default_output: false,
            is_measurement_mic: true,
            default_input_config: Some(StreamConfigDesc {
                channels: 2,
                sample_rate: 48_000,
                sample_format: "I32".into(),
            }),
            default_output_config: None,
            supported_sample_rates: vec![48_000],
            max_channels: 2,
            card_desc: Some(long_in.into()),
        });
        Ok(devs)
    }
    fn play_record(&self, o: &str, i: &str, req: PlayRecordRequest) -> Result<Capture> {
        self.0.play_record(o, i, req)
    }
    fn record(&self, i: &str, req: RecordRequest) -> Result<Capture> {
        self.0.record(i, req)
    }
    fn play_loop(
        &self,
        o: &str,
        i: &str,
        req: LoopStreamRequest,
        cb: &mut dyn FnMut(&[f64]),
    ) -> Result<()> {
        self.0.play_loop(o, i, req, cb)
    }
    fn play_listen(&self, o: &str, req: flatfield_audio::ListenStreamRequest) -> Result<()> {
        self.0.play_listen(o, req)
    }
}

#[test]
fn every_page_is_accessible_and_locked_steps_say_locked() {
    let mut h = app_sized(Laptop::new(0, None), Vec2::new(1280.0, 800.0));
    assert!(h.query_by_label("What you're tuning (locked)").is_some());
    assert_accessible_screen(&mut h, "home");

    for _ in 0..20 {
        h.key_press(Key::Tab);
        h.run_steps(2);
        if find_focused(h.root()).and_then(|f| f.2).as_deref() == Some("New measurement") {
            break;
        }
    }
    h.key_press(Key::Space);
    h.run_steps(3);
    assert_eq!(h.state().screen(), Screen::Scenario);
    assert_accessible_screen(&mut h, "scenario-laptop");
    h.get_all_by_label("Stereo")
        .find(|n| n.accesskit_node().role() == Role::RadioButton)
        .unwrap()
        .click();
    h.run_steps(2);
    assert_accessible_screen(&mut h, "scenario-stereo");

    click(&mut h, "Next: Connect", true);
    assert_accessible_screen(&mut h, "connect-nocal");
    h.state_mut().load_cal_bytes("8199999.txt", CAL.as_bytes());
    h.step();
    assert_accessible_screen(&mut h, "connect-cal");

    click(&mut h, "Next: Level", true);
    assert_accessible_screen(&mut h, "level-idle");
    click(&mut h, "Start test sound", true);
    step_until(&mut h, |s| s.level_view().is_some());
    assert!(
        h.query_by_label_contains("Esc").is_some(),
        "page must say Esc stops sound while playing"
    );
    assert_accessible_screen(&mut h, "level-running");
    h.key_press(Key::Escape);
    step_until(&mut h, |s| !s.is_level_running());

    h.state_mut()
        .assume_level_reading(flatfield_app::safe_level::LevelReading {
            bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
            calibrated: true,
        });
    h.step();
    click(&mut h, "Next: Measure", true);
    assert_accessible_screen(&mut h, "measure-ready");
    finish_all_spots(&mut h);
    assert_accessible_screen(&mut h, "measure-done");

    click(&mut h, "Next: Review", true);
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    h.step();
    assert_accessible_screen(&mut h, "review");

    // Start Listen on Review: check names, Tab reachability, and single header Stop button.
    h.get_all_by_label("With correction")
        .find(|n| n.accesskit_node().role() == Role::Button)
        .unwrap()
        .scroll_to_me();
    h.run_steps(2);
    h.get_all_by_label("With correction")
        .find(|n| n.accesskit_node().role() == Role::Button)
        .unwrap()
        .click_accesskit();
    step_until(&mut h, |s| s.listen_state().is_playing());
    h.run_steps(2);
    assert!(
        h.query_by_label("Playback position").is_some(),
        "Listen position slider must have a screen-reader name"
    );
    assert_accessible_screen(&mut h, "review-listening");
    h.key_press(Key::Escape);
    step_until(&mut h, |s| !s.listen_state().is_playing());

    click(&mut h, "Next: Export", true);
    wait_export_ready(&mut h);
    assert_accessible_screen(&mut h, "export-ready");

    let tmp = save_into(&mut h, "access-done", "Saved");
    static OPENED: AtomicBool = AtomicBool::new(false);
    h.state_mut().export_state_mut().set_open_folder_fn(|_| {
        OPENED.store(true, Ordering::SeqCst);
        Ok(())
    });
    click(&mut h, "Save all formats", true);
    wait_saved(&mut h);
    assert_accessible_screen(&mut h, "export-saved");
    assert!(h.query_by_label("Ready to save.").is_none());
    super::measure_screens::assert_primary(&h, "Done");

    click(&mut h, "Open folder", true);
    assert!(OPENED.load(Ordering::SeqCst));
    assert_eq!(h.state().export_state().open_folder_error(), None);
    h.state_mut()
        .export_state_mut()
        .set_open_folder_fn(|_| Err("no file manager".to_string()));
    click(&mut h, "Open folder", true);
    assert!(
        h.query_by_label_contains("Couldn't open the folder automatically (no file manager)")
            .is_some()
    );

    click(&mut h, "Done", true);
    assert_eq!(h.state().screen(), Screen::Home);
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn focus_ring_is_visible_in_both_themes() {
    for (name, mode) in [("dark", ThemeMode::Dark), ("light", ThemeMode::Light)] {
        let mut h = Harness::builder()
            .with_size(Vec2::new(1280.0, 800.0))
            .with_render_cursor(false)
            .wgpu()
            .build_eframe(move |cc| {
                let mut a = FlatfieldApp::new(cc, Laptop::new(0, None), true);
                a.set_countdown_s(0.0);
                a.set_theme_mode(mode);
                a
            });
        step_until(&mut h, |s| !s.devices_loading());
        h.step();
        let unfocused = h.render().expect("unfocused");
        let rect = (0..12)
            .find_map(|_| {
                h.key_press(Key::Tab);
                h.run_steps(2);
                find_focused(h.root())
                    .and_then(|(_, _, l, r)| (l.as_deref() == Some("New measurement")).then_some(r))
            })
            .expect("focused New measurement");
        let focused = h.render().expect("focused");
        let ring = rect.expand(4.0);
        let diff = (ring.top().max(0.0) as u32..ring.bottom().min(800.0) as u32)
            .flat_map(|y| {
                (ring.left().max(0.0) as u32..ring.right().min(1280.0) as u32).map(move |x| (x, y))
            })
            .filter(|&(x, y)| unfocused.get_pixel(x, y) != focused.get_pixel(x, y))
            .count();
        assert!(
            diff >= 50,
            "{name}: focus ring must change pixels, got {diff}"
        );
    }
}

#[test]
fn layout_fits_390_960_1280_normal_and_1_5x_text_with_80_letter_device_name() {
    let backend = Arc::new(LongNamesBackend(Laptop::new(0, None)));
    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, backend, true);
            a.set_countdown_s(0.0);
            a
        });
    step_until(&mut h, |s| !s.devices_loading());
    h.step();
    let check_all = |h: &mut Harness<'_, FlatfieldApp>, tag: &str| {
        for scale in [1.0f32, 1.5] {
            h.state_mut().set_text_scale(scale);
            for (w, hgt) in [(390.0, 844.0), (960.0, 600.0), (1280.0, 800.0)] {
                h.set_size(Vec2::new(w, hgt));
                h.run_steps(3);
                assert_layout_fits(h, &format!("{tag}-{w}-x{scale}"));
            }
        }
        h.state_mut().set_text_scale(1.0);
        h.set_size(Vec2::new(1280.0, 800.0));
        h.run_steps(2);
    };

    check_all(&mut h, "home");
    click(&mut h, "New measurement", true);
    check_all(&mut h, "scenario-laptop");
    h.get_all_by_label("Stereo")
        .find(|n| n.accesskit_node().role() == Role::RadioButton)
        .unwrap()
        .click();
    h.run_steps(2);
    check_all(&mut h, "scenario-stereo");
    click(&mut h, "Next: Connect", true);
    check_all(&mut h, "connect-long");
    h.state_mut().load_cal_bytes("8199999.txt", CAL.as_bytes());
    h.step();
    check_all(&mut h, "connect-cal");
    click(&mut h, "Next: Level", true);
    check_all(&mut h, "level-idle");
    h.state_mut()
        .assume_level_reading(flatfield_app::safe_level::LevelReading {
            bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
            calibrated: true,
        });
    h.step();
    click(&mut h, "Next: Measure", true);
    check_all(&mut h, "measure-ready");
    finish_all_spots(&mut h);
    check_all(&mut h, "measure-done");
    click(&mut h, "Next: Review", true);
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    check_all(&mut h, "review");

    // Review with the Listen panel actively playing at 390/960/1280 and 1.0x/1.5x text.
    h.get_all_by_label("With correction")
        .find(|n| n.accesskit_node().role() == Role::Button)
        .unwrap()
        .scroll_to_me();
    h.run_steps(2);
    h.get_all_by_label("With correction")
        .find(|n| n.accesskit_node().role() == Role::Button)
        .unwrap()
        .click_accesskit();
    step_until(&mut h, |s| s.listen_state().is_playing());
    for scale in [1.0f32, 1.5] {
        h.state_mut().set_text_scale(scale);
        for (w, hgt) in [(390.0, 844.0), (960.0, 600.0), (1280.0, 800.0)] {
            h.set_size(Vec2::new(w, hgt));
            h.run_steps(2);
            h.get_all_by_label("With correction")
                .find(|n| n.accesskit_node().role() == Role::Button)
                .unwrap()
                .scroll_to_me();
            h.run_steps(3);
            assert_layout_fits(&h, &format!("review-listening-{w}-x{scale}"));
        }
    }
    h.state_mut().set_text_scale(1.0);
    h.set_size(Vec2::new(1280.0, 800.0));
    h.run_steps(2);
    h.state_mut().listen_state_mut().stop();
    step_until(&mut h, |s| !s.listen_state().is_playing());
    click(&mut h, "Next: Export", true);
    wait_export_ready(&mut h);
    let tmp = save_into(&mut h, "access-layout", "Saved");
    click(&mut h, "Save all formats", true);
    wait_saved(&mut h);
    check_all(&mut h, "export-saved");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn home_with_recents_and_undo_is_accessible_and_fits_390_at_1_5x_text() {
    let dir = std::env::temp_dir().join(format!("flatfield-access-home-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let sdir = dir.join("sessions");
    std::fs::create_dir_all(&sdir).unwrap();
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/old_session_2spot.flatfield");
    let first = sdir.join("2026-12-08 21-41 Laptop Living Room Long Session Name.flatfield");
    let second = sdir.join("2026-12-07 16-19 Laptop.flatfield");
    std::fs::copy(&fixture, &first).unwrap();
    std::fs::copy(&fixture, &second).unwrap();
    let recents = RecentSessions::at(dir.join("recent.json"));
    recents
        .record(&second, &Session::open(&second).unwrap().session)
        .unwrap();
    recents
        .record(&first, &Session::open(&first).unwrap().session)
        .unwrap();

    let mut h = Harness::builder()
        .with_size(Vec2::new(1280.0, 800.0))
        .build_eframe({
            let (sdir, recents) = (sdir.clone(), recents.clone());
            move |cc| {
                let mut a = FlatfieldApp::new(cc, Laptop::new(0, None), true);
                a.set_countdown_s(0.0);
                a.set_session_store(Some(sdir), Some(recents));
                a
            }
        });
    step_until(&mut h, |s| !s.devices_loading());
    h.step();

    let check_all = |h: &mut Harness<'_, FlatfieldApp>, tag: &str| {
        assert_accessible_screen(h, tag);
        for scale in [1.0f32, 1.5] {
            h.state_mut().set_text_scale(scale);
            for (w, hgt) in [(390.0, 844.0), (960.0, 600.0), (1280.0, 800.0)] {
                h.set_size(Vec2::new(w, hgt));
                h.run_steps(3);
                assert_layout_fits(h, &format!("{tag}-{w}-x{scale}"));
            }
        }
        h.state_mut().set_text_scale(1.0);
        h.set_size(Vec2::new(1280.0, 800.0));
        h.run_steps(2);
    };

    check_all(&mut h, "home-recents");
    h.get_all_by_label("Remove").next().unwrap().click();
    h.run_steps(2);
    assert!(
        h.query_by_label_contains("Kept for 30 days.").is_some()
            && h.query_by_label("Undo").is_some()
    );
    check_all(&mut h, "home-undo");
    click(&mut h, "Undo", true);
    assert_eq!(h.state().recent_entries().len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore = "writes audit/access screenshots"]
fn render_access_390_both_themes() {
    let out = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("audit/access");
    std::fs::create_dir_all(&out).unwrap();
    let dir = std::env::temp_dir().join(format!("flatfield-access-shots-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sess_copy = dir.join("recent.flatfield");
    std::fs::copy(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/old_session_2spot.flatfield"),
        &sess_copy,
    )
    .unwrap();
    let recents = RecentSessions::at(dir.join("recent.json"));
    recents
        .record(&sess_copy, &Session::open(&sess_copy).unwrap().session)
        .unwrap();

    let backend = Arc::new(LongNamesBackend(Laptop::new(0, None)));
    let dir_app = dir.clone();
    let mut h = Harness::builder()
        .with_size(Vec2::new(390.0, 844.0))
        .with_render_cursor(false)
        .wgpu()
        .build_eframe(move |cc| {
            let mut a = FlatfieldApp::new(cc, backend, true);
            a.set_countdown_s(0.0);
            a.set_session_store(Some(dir_app.join("sessions")), Some(recents));
            a
        });
    step_until(&mut h, |s| !s.devices_loading());
    h.step();
    let save_pair = |h: &mut Harness<'_, FlatfieldApp>, name: &str| {
        for (tn, mode) in [("dark", ThemeMode::Dark), ("light", ThemeMode::Light)] {
            h.state_mut().set_theme_mode(mode);
            h.run_steps(3);
            h.render()
                .expect("render")
                .save(out.join(format!("{name}-390-{tn}.png")))
                .unwrap();
        }
        h.state_mut().set_theme_mode(ThemeMode::Dark);
        h.run_steps(2);
    };
    save_pair(&mut h, "01-home");
    click(&mut h, "New measurement", true);
    save_pair(&mut h, "02-scenario");
    click(&mut h, "Next: Connect", true);
    save_pair(&mut h, "03-connect-long");
    h.state_mut().load_cal_bytes("8199999.txt", CAL.as_bytes());
    click(&mut h, "Next: Level", true);
    click(&mut h, "Start test sound", true);
    step_until(&mut h, |s| {
        s.level_view()
            .and_then(|v| v.assessment.as_ref())
            .is_some_and(|a| a.instruction.is_settled())
    });
    save_pair(&mut h, "04-level-settled");
    click(&mut h, "Next: Measure", true);
    step_until(&mut h, |s| {
        s.screen() == Screen::Measure && !s.is_level_running()
    });
    finish_all_spots(&mut h);
    save_pair(&mut h, "05-measure-done");
    click(&mut h, "Next: Review", true);
    step_until(&mut h, |s| !s.is_solving() && s.solved_review().is_some());
    save_pair(&mut h, "06-review");
    click(&mut h, "Next: Export", true);
    wait_export_ready(&mut h);
    h.state_mut()
        .export_state_mut()
        .set_parent_folder(dir.join("exports"));
    h.state_mut().export_state_mut().set_name("Living Room");
    click(&mut h, "Save all formats", true);
    wait_saved(&mut h);
    save_pair(&mut h, "07-export-saved");
    let _ = std::fs::remove_dir_all(&dir);
}
