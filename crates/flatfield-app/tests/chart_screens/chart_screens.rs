//! Every screen's frequency chart goes through `chart.rs` with its spec layers in the
//! spec's painting order (`docs/charts.md` §3, §12), and Review's header numbers are the
//! solve's (§13 check 6, on `old_session_2spot` with the Laptop curve). The numbers
//! themselves move with the solver; `old_session_2spot.expected.txt` pins the solve.
//!
//! `chart_screenshots` (ignored: writes files) saves offscreen wgpu renders, never a
//! window, under `target/chart-shots/`.

use egui::Vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT as _, Queryable as _};
use flatfield_app::chart::painted;
use flatfield_app::{FlatfieldApp, RecentSessions, Screen, synthetic_laptop_backend};
use flatfield_dsp::curves::HouseCurve;
use std::path::{Path, PathBuf};

fn step_until(h: &mut Harness<'_, FlatfieldApp>, what: &str, done: impl Fn(&FlatfieldApp) -> bool) {
    let started = std::time::Instant::now();
    while !done(h.state()) {
        h.step();
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert!(started.elapsed().as_secs() < 900, "{what} did not finish");
    }
    h.run_steps(2);
}

fn harness(size: Vec2, wgpu: bool, dir: &Path) -> Harness<'static, FlatfieldApp> {
    let (sessions, recents) = (
        dir.join("sessions"),
        RecentSessions::at(dir.join("recent.json")),
    );
    let b = Harness::builder().with_size(size).with_render_cursor(false);
    let b = if wgpu { b.wgpu() } else { b };
    let mut h = b.build_eframe(move |cc| {
        let mut a = FlatfieldApp::new(cc, synthetic_laptop_backend(), true);
        a.set_session_store(Some(sessions), Some(recents));
        a.set_countdown_s(0.0);
        a
    });
    step_until(&mut h, "devices", |s| !s.devices_loading());
    h
}

fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("flatfield-chart-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Review on the recorded two-spot session, with its saved Laptop target.
fn review_session(h: &mut Harness<'_, FlatfieldApp>, dir: &Path) {
    let path = dir.join("old.flatfield");
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/old_session_2spot.flatfield");
    std::fs::copy(fixture, &path).unwrap();
    h.state_mut().open_session(&path);
    h.step();
    h.state_mut().set_screen(Screen::Review);
    step_until(h, "saved target", |a| {
        !a.is_solving() && a.solved_review().is_some()
    });
    assert_eq!(
        h.state().solved_review().unwrap().curve(),
        HouseCurve::Laptop
    );
}

fn click_button(h: &mut Harness<'_, FlatfieldApp>, label: &str) {
    h.get_all_by_label(label)
        .find(|n| n.accesskit_node().role() == egui::Role::Button)
        .unwrap_or_else(|| panic!("no button {label:?}"))
        .click();
    h.step();
    h.step();
}

fn go_to_level(h: &mut Harness<'_, FlatfieldApp>) {
    click_button(h, "New measurement");
    click_button(h, "Next: Connect");
    click_button(h, "Next: Level");
    assert_eq!(h.state().screen(), Screen::Level);
}

fn go_to_measure(h: &mut Harness<'_, FlatfieldApp>) {
    go_to_level(h);
    h.state_mut()
        .assume_level_reading(flatfield_app::safe_level::LevelReading {
            bands: vec![(50.0, 70.0), (1_000.0, 70.0), (16_000.0, 70.0)],
            calibrated: false,
        });
    h.step();
    click_button(h, "Next: Measure");
    assert_eq!(h.state().screen(), Screen::Measure);
}

fn finish_measure(h: &mut Harness<'_, FlatfieldApp>) {
    let total = h.state().spot_count();
    for spot in 1..=total {
        if spot > 1 {
            click_button(h, "Next spot");
        }
        click_button(h, &format!("Measure spot {spot}"));
        step_until(h, &format!("spot {spot}"), |s| {
            s.measured_spots() == spot && !s.is_measuring()
        });
    }
    while let Some(label) = h.state().close_mic_next() {
        click_button(
            h,
            &format!("Measure {} speaker up close", label.to_lowercase()),
        );
        step_until(h, "close-mic", |s| !s.is_measuring());
    }
}

/// Review draws each speaker through chart.rs: BroadOnly, Grid + lane (with the proven-lift
/// line), Spread, Before, Target, After, then the played range dimmed around (no numbered
/// pins), labels; the header numbers are the solve's. (The played range replaced the
/// can't-lift hatch on Review; chart.rs's layer-order test still covers that layer.)
#[test]
fn review_chart_is_the_shared_chart_with_the_solves_numbers() {
    let dir = temp("review");
    let mut h = harness(Vec2::new(1280.0, 720.0), false, &dir);
    review_session(&mut h, &dir);
    let s = h.state().solved_review().unwrap().clone();
    for sp in &s.speaker_plots {
        let order = painted(&h.ctx, &sp.chart_id);
        let want: Vec<&str> = [
            "BroadOnly",
            "Grid",
            "Lane",
            "ProvenLift",
            "Spread",
            "Before",
            "Target",
            "After",
            "Range",
            "Labels",
        ]
        .into_iter()
        .filter(|l| *l != "Spread" || !sp.spread_min.is_empty())
        // Broad-only is shaded only when the person turned the range down.
        .filter(|l| *l != "BroadOnly" || sp.upper_limit_hz < sp.high_edge_hz * 0.99)
        .filter(|l| *l != "ProvenLift" || !sp.proven.is_empty())
        .collect();
        assert_eq!(order, want, "{}", sp.name);
        assert!(!order.contains(&"Pins"), "{}: no numbered pins", sp.name);
        println!(
            "{}: {:.2} dB -> {:.2} dB, low end {:.0} Hz, up to {:.0} Hz",
            sp.name, sp.miss_before_db, sp.miss_after_db, sp.lf_cutoff_hz, sp.upper_limit_hz
        );
        // The header's numbers are the drawn lines' unweighted RMS distance from the
        // drawn target over the corrected range.
        let range =
            |x: f64| x >= sp.lf_cutoff_hz.log10() - 1e-9 && x <= sp.upper_limit_hz.log10() + 1e-9;
        let rms = |line: &[flatfield_app::plot::PlotPoint]| {
            let d: Vec<f64> = line
                .iter()
                .zip(&sp.target_curve)
                .filter(|(p, _)| range(p.x))
                .map(|(p, t)| p.y - t.y)
                .collect();
            (d.iter().map(|v| v * v).sum::<f64>() / d.len() as f64).sqrt()
        };
        assert!((rms(&sp.overall_measured) - sp.miss_before_db).abs() < 1e-9);
        assert!((rms(&sp.predicted_curve) - sp.miss_after_db).abs() < 1e-9);
        assert!(sp.miss_after_db < sp.miss_before_db, "{}", sp.name);
        // And the header on screen shows exactly those.
        let text = |p: &flatfield_app::review::SpeakerReviewPlot| {
            flatfield_app::chart::miss_words(p.miss_before_db, p.miss_after_db)
        };
        let numbers = text(sp);
        let want = s
            .speaker_plots
            .iter()
            .filter(|p| text(p) == numbers)
            .count();
        let shown = h.query_all_by_label(&numbers).count();
        assert_eq!(shown, want, "{}: header {numbers:?}", sp.name);
        // What a ten-second reading of the chart claims, as numbers.
        for hz in [100.0, 450.0, 900.0, 2_000.0, 4_200.0, 10_000.0, 18_000.0] {
            let at = |l: &[flatfield_app::plot::PlotPoint]| {
                l.iter()
                    .min_by(|a, b| {
                        (a.x - f64::log10(hz))
                            .abs()
                            .total_cmp(&(b.x - f64::log10(hz)).abs())
                    })
                    .map_or(f64::NAN, |p| p.y)
            };
            let t = at(&sp.target_curve);
            println!(
                "{} {hz:>6.0} Hz: before {:+.1} after {:+.1} vs target, correction {:+.1} dB",
                sp.name,
                at(&sp.overall_measured) - t,
                at(&sp.predicted_curve) - t,
                at(&sp.correction)
            );
        }
        let title = format!("{} speaker", sp.name);
        assert!(h.query_by_label(&title).is_some(), "{title}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// On a phone-width window Review's header chips wrap whole onto new lines inside the
/// card: no chip and no card reaches past the window.
#[test]
fn review_chips_and_cards_fit_a_narrow_window() {
    let mut failures = Vec::new();
    for w in [420.0f32, 360.0] {
        let dir = temp(&format!("narrow-{w}"));
        let mut h = harness(Vec2::new(w, 860.0), false, &dir);
        review_session(&mut h, &dir);
        let page = h.state().page_content_rect().expect("page drawn");
        if page.right() > w + 0.5 {
            failures.push(format!("{w}: the page ends at {:.0}", page.right()));
        }
        let card = flatfield_app::theme::Tokens::dark().surface_card;
        let cards: Vec<egui::Rect> = h
            .output()
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Rect(r) if r.fill == card && r.rect.height() > 300.0 => Some(r.rect),
                _ => None,
            })
            .collect();
        assert!(!cards.is_empty(), "{w}: no speaker card found");
        for c in &cards {
            if c.right() > w + 0.5 {
                failures.push(format!("{w}: a card ends at {:.0}", c.right()));
            }
        }
        for name in ["Cuts ", "Lifts ", "Plays "] {
            let chips: Vec<egui::Rect> = h
                .query_all_by_label_contains(name)
                .map(|n| n.rect())
                .collect();
            assert!(!chips.is_empty(), "{w}: {name:?} chip");
            for chip in chips {
                // Inside its card, with the chip's own padding to spare.
                let right = cards[0].right().min(w) - 10.0;
                if chip.right() > right {
                    failures.push(format!(
                        "{w}: {name:?} chip ends at {:.0}, past {right:.0}",
                        chip.right()
                    ));
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The recorded session's speakers play low enough that no band is beyond help, so
/// its narrow-window test never covers a speaker with bass it cannot play. The
/// synthetic laptop speaker is one (its drive stops at 150 Hz): measured here, the
/// chip that says where it plays fits at phone width (360 px) and no numbered pin
/// descriptions are shown.
#[test]
fn unhelpable_speakers_chip_fits_at_phone_width() {
    let dir = temp("unhelpable");
    let mut h = harness(Vec2::new(360.0, 860.0), false, &dir);
    go_to_measure(&mut h);
    finish_measure(&mut h);
    click_button(&mut h, "Next: Review");
    assert_eq!(h.state().screen(), Screen::Review);
    step_until(&mut h, "Review's solve", |s| {
        !s.is_solving() && s.solved_review().is_some()
    });
    h.run_steps(3);
    let s = h.state().solved_review().unwrap().clone();
    // The synthetic speaker cannot play its lowest bands: the help stops above the
    // sweep's start, and no numbered reason description is rendered below the chart.
    for sp in &s.speaker_plots {
        println!("{}: plays from {:.0} Hz", sp.name, sp.lf_cutoff_hz);
        assert!(
            sp.lf_cutoff_hz > 20.0,
            "{}: no unhelpable band below {:.0} Hz",
            sp.name,
            sp.lf_cutoff_hz
        );
    }
    assert!(
        h.query_all_by_label_contains("can't play this low")
            .next()
            .is_none(),
        "numbered reason descriptions should not be rendered"
    );
    let page = h.state().page_content_rect().expect("page drawn");
    assert!(
        page.right() <= 360.5,
        "the page ends at {:.0}",
        page.right()
    );
    let card = flatfield_app::theme::Tokens::dark().surface_card;
    let cards: Vec<egui::Rect> = h
        .output()
        .shapes
        .iter()
        .filter_map(|s| match &s.shape {
            egui::Shape::Rect(r) if r.fill == card && r.rect.height() > 300.0 => Some(r.rect),
            _ => None,
        })
        .collect();
    assert!(!cards.is_empty(), "no speaker card found");
    let chips: Vec<egui::Rect> = h
        .query_all_by_label_contains("Plays ")
        .map(|n| n.rect())
        .collect();
    assert!(!chips.is_empty(), "no Plays chip shown");
    for chip in &chips {
        let right = cards[0].right().min(360.0) - 10.0;
        assert!(
            chip.right() <= right,
            "Plays chip ends at {:.0}, past {right:.0}",
            chip.right()
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Measure's live charts are Review's own chart: once the first solve lands, each
/// speaker's chart paints Review's layers (Before, Target, After, the Correction lane)
/// in Review's order, with Review's header number for that solve.
#[test]
fn measure_charts_are_reviews_chart() {
    let dir = temp("measure");
    let mut h = harness(Vec2::new(1280.0, 720.0), false, &dir);
    measure_until_corrected(&mut h);
    h.run_steps(2);
    let order = painted(&h.ctx, "measure:Left");
    let lines: Vec<&str> = order
        .iter()
        .copied()
        .filter(|l| {
            [
                "Grid",
                "Lane",
                "LatestSweep",
                "Before",
                "Target",
                "After",
                "Verified",
            ]
            .contains(l)
        })
        .collect();
    assert_eq!(
        lines,
        ["Grid", "Lane", "Before", "Target", "After"],
        "{order:?}"
    );
    let v = h.state().loop_view_of(0).unwrap();
    let s = v.solve.as_ref().expect("a solve");
    for sp in &s.speaker_plots {
        let words = flatfield_app::chart::miss_words(sp.miss_before_db, sp.miss_after_db);
        assert!(
            h.query_all_by_label(&words).next().is_some(),
            "{}: {words:?} not shown",
            sp.name
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// One number for one session on every screen: after measuring finishes, Measure's number
/// for each speaker is the one Review shows for the same measurements, and the
/// session list's number is Review's summary number.
#[test]
fn measure_review_and_session_list_show_one_number() {
    let dir = temp("one-number");
    let mut h = harness(Vec2::new(1280.0, 720.0), false, &dir);
    go_to_measure(&mut h);
    finish_measure(&mut h);
    step_until(&mut h, "Review's solve on Measure", |s| {
        !s.is_solving() && s.solved_review().is_some()
    });
    h.run_steps(2);
    let measure: Vec<String> = h
        .state()
        .solved_review()
        .expect("a solve")
        .speaker_plots
        .iter()
        .map(|p| flatfield_app::chart::miss_words(p.miss_before_db, p.miss_after_db))
        .collect();
    for words in &measure {
        assert!(
            h.query_all_by_label(words).next().is_some(),
            "Measure: {words:?} not shown"
        );
    }
    click_button(&mut h, "Next: Review");
    assert_eq!(h.state().screen(), Screen::Review);
    step_until(&mut h, "Review's solve", |s| {
        !s.is_solving() && s.solved_review().is_some()
    });
    h.run_steps(3);
    let s = h.state().solved_review().unwrap().clone();
    let review: Vec<String> = s
        .speaker_plots
        .iter()
        .map(|p| flatfield_app::chart::miss_words(p.miss_before_db, p.miss_after_db))
        .collect();
    println!(
        "Measure {measure:?}\nReview  {review:?}\nsummary {}",
        s.summary_sentence
    );
    assert_eq!(measure, review, "Measure and Review differ");
    for words in &review {
        assert!(
            h.query_all_by_label(words).next().is_some(),
            "Review: {words:?} not shown"
        );
    }
    let (before, after) = s.session_miss();
    assert!(
        s.summary_sentence
            .starts_with(&format!("On average {after:.1} dB from")),
        "{} (before {before:.1})",
        s.summary_sentence
    );
    // The session list: the same number.
    let recents = RecentSessions::at(dir.join("recent.json"));
    let listed = recents.list().unwrap().into_iter().find_map(|e| e.error_db);
    println!("session list {listed:?}, summary {after:.3}");
    assert_eq!(
        listed.map(|e| format!("{e:.1}")),
        Some(format!("{after:.1}"))
    );
    // Distinct numbers for this session across the screens (per speaker, and the
    // session's): Measure, Review's headers, the summary, the list.
    // At most one per speaker, whatever the screen.
    let mut seen: Vec<String> = measure.iter().chain(&review).cloned().collect();
    seen.sort();
    seen.dedup();
    println!(
        "distinct per-speaker numbers across Measure and Review: {}",
        seen.len()
    );
    assert!(seen.len() <= s.speaker_plots.len(), "{seen:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Measure spot 1 until a solve has set the target and the prediction.
fn measure_until_corrected(h: &mut Harness<'_, FlatfieldApp>) {
    go_to_measure(h);
    click_button(h, "Measure spot 1");
    step_until(h, "a solve during the spot", |s| {
        s.loop_view_of(0).is_some_and(|v| {
            v.rounds >= 2
                && v.solve.is_some()
                && v.charts
                    .iter()
                    .any(|c| c.limits.is_some() && c.predicted.is_some() && c.latest.is_some())
        })
    });
}

/// Offscreen wgpu renders (never a window): Review at 420x860 and 1280x720, Level and
/// Measure at 420x860, dark, under `target/chart-shots/`.
#[test]
#[ignore = "writes screenshots to target/chart-shots"]
fn chart_screenshots() {
    let out = std::env::var_os("FLATFIELD_SHOTS").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/chart-shots"),
        std::path::PathBuf::from,
    );
    std::fs::create_dir_all(&out).unwrap();
    for (w, hgt) in [(420.0f32, 860.0f32), (1280.0, 720.0)] {
        let dir = temp(&format!("shot-{w}"));
        let mut h = harness(Vec2::new(w, hgt), true, &dir);
        review_session(&mut h, &dir);
        let file = out.join(format!("review-{w}x{hgt}.png"));
        h.render().expect("render").save(&file).unwrap();
        println!("saved {}", file.display());
        let _ = std::fs::remove_dir_all(&dir);
    }
    // Level, with a reading in: the sentence on how much louder Measure may play.
    let dir = temp("shot-level");
    let mut h = harness(Vec2::new(420.0, 860.0), true, &dir);
    go_to_level(&mut h);
    click_button(&mut h, "Start test sound");
    step_until(&mut h, "a level reading", |s| {
        s.level_view()
            .and_then(|v| v.assessment.as_ref())
            .is_some_and(|a| a.reading_spl.is_some())
            || s.error_message().is_some()
    });
    assert_eq!(h.state().error_message(), None);
    println!("level sentence: {}", h.state().safe_level_sentence());
    let file = out.join("level-420x860.png");
    h.render().expect("render").save(&file).unwrap();
    println!("saved {}", file.display());
    drop(h);
    let _ = std::fs::remove_dir_all(&dir);
    // Measure mid-loop, in windows tall enough to show the whole page.
    for (w, hgt) in [(420.0f32, 1700.0f32), (1280.0, 1000.0)] {
        let dir = temp(&format!("shot-measure-{w}"));
        let mut h = harness(Vec2::new(w, hgt), true, &dir);
        measure_until_corrected(&mut h);
        h.run_steps(2);
        let file = out.join(format!("measure-{w}x{hgt}.png"));
        h.render().expect("render").save(&file).unwrap();
        println!("saved {}", file.display());
        drop(h);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// Review: under each speaker's chart, the accuracy gain beside its loudness cost, and
/// no numbered reason descriptions below the chart.
#[test]
fn review_shows_loudness_cost_and_no_gap_reasons() {
    let dir = temp("gaps");
    let mut h = harness(Vec2::new(1280.0, 720.0), false, &dir);
    review_session(&mut h, &dir);
    let s = h.state().solved_review().unwrap().clone();
    let labels: Vec<String> = h
        .query_all_by_label_contains(" ")
        .filter_map(|n| {
            let a = n.accesskit_node();
            a.value().or(a.label())
        })
        .collect();
    for sp in &s.speaker_plots {
        println!("{}: {}", sp.name, sp.loudness);
        assert!(
            sp.loudness.starts_with("Average distance from target: "),
            "{}",
            sp.loudness
        );
        assert!(sp.loudness.contains("dB quieter"), "{}", sp.loudness);
        assert!(labels.contains(&sp.loudness), "{} not shown", sp.loudness);
    }
    for forbidden in [
        "can't play this low",
        "too quiet to measure, left as it is",
        "the filters can't follow it closer",
        "distorts above +",
        "gets no louder above +",
    ] {
        assert!(
            labels.iter().all(|l| !l.contains(forbidden)),
            "gap description {forbidden:?} should not be rendered"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Home's session list shows how far from its target each session is; a session
/// saved before that number existed shows none.
#[test]
fn session_list_shows_each_sessions_error() {
    use flatfield_session::Session;
    use flatfield_session::model::{
        CaptureEntry, ChannelLayout, Manifest, ScenarioKind, SessionCapture, StimulusParams,
    };
    let dir = temp("list");
    let recents = RecentSessions::at(dir.join("recent.json"));
    let stim = StimulusParams::standard(
        flatfield_dsp::sweep::SweepParams::laptop(48_000.0),
        flatfield_dsp::timing::RefParams::default_at(48_000.0),
        1.0,
        -14.0,
        -10.0,
    );
    for (name, err) in [("Measured", Some(1.43)), ("Old", None)] {
        let mut m = Manifest::new(ScenarioKind::Laptop, ChannelLayout::stereo());
        m.error_db = err;
        let e = CaptureEntry::sweep(1, "Left", vec![0], 1, 48_000, stim);
        m.captures.push(e.clone());
        let path = dir.join(format!("{name}.flatfield"));
        let mut s = Session::new(m);
        s.captures.push(SessionCapture::new(e, vec![0.0; 64]));
        s.save(&path).unwrap();
        recents.record(&path, &s).unwrap();
    }
    let mut h = harness(
        Vec2::new(1280.0, 720.0),
        std::env::var_os("FLATFIELD_SHOTS").is_some(),
        &dir,
    );
    h.state_mut().set_screen(Screen::Home);
    capture(&mut h, "home-score");
    h.set_size(Vec2::new(1280.0, 720.0));
    h.run_steps(3);
    let labels: Vec<String> = h
        .query_all_by_label_contains("measured")
        .filter_map(|n| {
            let a = n.accesskit_node();
            a.value().or(a.label())
        })
        .collect();
    println!("{labels:?}");
    assert!(
        labels
            .iter()
            .any(|l| l.contains("· 1.4 dB from your target on average")),
        "{labels:?}"
    );
    assert_eq!(
        labels
            .iter()
            .filter(|l| l.contains("from your target"))
            .count(),
        1,
        "{labels:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn capture(h: &mut Harness<'_, FlatfieldApp>, name: &str) {
    let shots = std::env::var_os("FLATFIELD_SHOTS").map(PathBuf::from);

    for (w, height) in [(1280., 800.), (960., 600.), (390., 844.)] {
        h.set_size(Vec2::new(w, height));
        h.run_steps(4);
        if name == "export-saved" {
            assert!(h.query_by_label("Ready to save.").is_none());
            assert!(h.query_by_label("Done").is_some());
        }
        if let Some(d) = &shots {
            std::fs::create_dir_all(d).unwrap();
            h.render()
                .unwrap()
                .save(d.join(format!("{name}-{w}.png")))
                .unwrap();
        }
    }
}

#[test]
fn review_verdict_range_volume_and_mic_notes() {
    use flatfield_app::{chart::hz_edge, review::gain_change_words};
    use flatfield_session::Session;
    let save = |h: &mut Harness<'_, FlatfieldApp>, root: &Path| {
        let (s, out, ctx) = (
            h.state().solved_review().unwrap().clone(),
            root.join("out"),
            h.ctx.clone(),
        );
        h.state_mut().set_screen(Screen::Export);
        let es = h.state_mut().export_state_mut();
        es.set_parent_folder(&out);
        es.set_name("check");
        step_until(h, "export", |a| a.export_state().is_ready_for(&s));
        assert!(h.state_mut().export_state_mut().save_all(&ctx, &s));
        step_until(h, "save", |a| !a.export_state().is_saving());
        out.join("check/README.md")
    };
    let shots = std::env::var_os("FLATFIELD_SHOTS").is_some();
    let open = |path: &Path, tag: &str| {
        let dir = temp(tag);
        let copy = dir.join(path.file_name().unwrap());
        std::fs::copy(path, &copy).unwrap();
        let mut h = harness(Vec2::new(1280.0, 800.0), shots, &dir);
        h.state_mut().open_session(&copy);
        h.step();
        h.state_mut().set_screen(Screen::Review);
        step_until(&mut h, "solve", |a| a.solved_review().is_some());
        (h, dir)
    };
    let fix =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/old_session_2spot.flatfield");
    let mut paths = vec![fix.clone()];
    let sdir =
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share/flatfield/sessions"));
    for e in sdir
        .and_then(|d| std::fs::read_dir(d).ok())
        .into_iter()
        .flatten()
        .flatten()
    {
        if e.path().extension() == Some("flatfield".as_ref()) {
            paths.push(e.path());
        }
    }
    for (i, path) in paths.iter().enumerate() {
        let (mut h, dir) = open(path, &format!("rv{i}"));
        let s = h.state().solved_review().unwrap().clone();
        for sp in &s.speaker_plots {
            let (lo, hi) = sp.scored_range.unwrap();
            let (a, b) = (hz_edge(lo), hz_edge(hi));
            assert!(s.summary_sentence.contains(&a) && s.summary_sentence.contains(&b));
        }
        if i <= 1 {
            capture(&mut h, if i == 0 { "review" } else { "review-bass" });
        }
        assert!(!s.summary_sentence.contains("can't play"));
        if i == 0 {
            for sz in [(1280.0, 800.0), (960.0, 600.0), (390.0, 844.0)] {
                h.set_size(Vec2::from(sz));
                h.run_steps(3);
                let v = h.get_by_label_contains("On average ").rect();
                let spk = h.get_by_label("Left speaker").rect();
                assert!(v.top() < spk.top() && v.bottom() < sz.1);
            }
            let readme = save(&mut h, &dir);
            assert!(
                std::fs::read_to_string(readme)
                    .unwrap()
                    .contains(&s.summary_sentence)
            );
            capture(&mut h, "export-saved");
            for r in h.state().export_state().results() {
                let g = r.outcome.as_ref().unwrap().output_gain_db;
                match r.profile_id.as_str() {
                    "pipewire" | "equalizer-apo" | "camilladsp" => {
                        assert!((s.exported_gain_db - g).abs() <= 0.05);
                    }
                    "easyeffects" => assert!((s.exported_gain_restored_db - g).abs() <= 0.05),
                    _ => {}
                }
            }
            let w = gain_change_words(s.exported_gain_db, s.exported_gain_restored_db);
            assert!(s.speaker_plots.iter().all(|sp| sp.loudness.contains(&w)));
        } else {
            let cm = h.query_by_label_contains("The average now includes bass");
            assert!(cm.is_some());
        }
        drop(h);
        let _ = std::fs::remove_dir_all(dir);
    }
    for (tag, bi, needle) in [
        ("nocal", false, "no microphone calibration"),
        ("builtin", true, "built-in microphone"),
    ] {
        let (d, mut s) = (temp(tag), Session::open(&fix).unwrap().session);
        let f = d.join("m.flatfield");
        (s.calibration, s.manifest.calibration) = (None, None);
        if bi {
            let inp = s.manifest.devices.input.as_mut().unwrap();
            inp.plain_name = Some("Built-in microphone".into());
        }
        s.save(&f).unwrap();
        let (mut h, d2) = open(&f, &format!("{tag}2"));
        assert!(h.query_by_label_contains(needle).is_some());
        let md = std::fs::read_to_string(save(&mut h, &d2)).unwrap();
        assert!(md.contains(needle));
        drop(h);
        let _ = (std::fs::remove_dir_all(d2), std::fs::remove_dir_all(d));
    }
}

#[test]
fn volume_names_the_saved_files() {
    let words = flatfield_app::review::gain_change_words(-10.0, -7.9);
    assert_eq!(
        words,
        "EasyEffects 7.9 dB quieter · PipeWire, Equalizer APO and CamillaDSP 10.0 dB quieter"
    );
}
