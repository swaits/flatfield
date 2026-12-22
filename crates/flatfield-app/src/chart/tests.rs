use super::*;

fn line(f: impl Fn(f64) -> f64) -> Vec<PlotPoint> {
    flatfield_dsp::response::log_grid(50.0, 20_000.0, 24)
        .into_iter()
        .map(|hz| PlotPoint::new(hz.log10(), f(hz)))
        .collect()
}

fn chart<'a>(lines: Vec<(Line, &'a [PlotPoint])>) -> FrequencyChart<'a> {
    FrequencyChart {
        id: "t",
        f_lo: 50.0,
        lines,
        ..FrequencyChart::default()
    }
}

/// Paint `c` at width `w`; the context and the geometry.
fn paint(c: &FrequencyChart<'_>, w: f32) -> (egui::Context, Geom) {
    let ctx = egui::Context::default();
    let mut geom = None;
    ctx.run_ui(egui::RawInput::default(), |ui| {
        let r = Rect::from_min_size(pos2(0.0, 0.0), vec2(w, c.height(w)));
        geom = Some(c.paint_in(ui, &Tokens::dark(), r).0);
    })
    .textures_delta
    .clear();
    (ctx, geom.unwrap())
}

/// Lines given in reverse order paint in the spec's order (§3, check 1).
#[test]
fn layers_paint_in_priority_order_whatever_the_insertion_order() {
    let (b, t, a, corr) = (line(|_| -3.0), line(|_| 0.0), line(|_| -1.0), line(|_| 1.0));
    let c = FrequencyChart {
        low_end: Some(300.0),
        broad_above: Some(10_000.0),
        spread: Some((&b, &a)),
        correction: Some(&corr),
        ..chart(vec![
            (Line::After, &a),
            (Line::Target, &t),
            (Line::Before, &b),
        ])
    };
    let want = [
        "BroadOnly",
        "CantLift",
        "Grid",
        "Lane",
        "Spread",
        "Before",
        "Target",
        "After",
        "Labels",
    ];
    assert_eq!(painted(&paint(&c, 900.0).0, "t"), want);
}

/// The hero is not drawn below the low end; Before is (check 3); the y range holds
/// every drawn value, at least 20 dB (check 4).
#[test]
fn hero_starts_at_the_low_end_and_range_holds_every_drawn_value() {
    let b = line(|f| if f < 300.0 { -30.0 } else { 0.0 });
    let a = line(|f| if f < 300.0 { 40.0 } else { 1.0 });
    let c = FrequencyChart {
        low_end: Some(300.0),
        ..chart(vec![(Line::Before, &b), (Line::After, &a)])
    };
    let drawn = c.drawn(Line::After, &a);
    assert!(drawn.iter().all(|p| p.x >= 300f64.log10() - 1e-9));
    assert_eq!(c.drawn(Line::Before, &b).len(), b.len());
    assert_eq!(c.geom(vec2(900.0, 300.0)).y, (-35.0, 5.0));
    assert_eq!(y_range(-1.0, 1.0).1 - y_range(-1.0, 1.0).0, 20.0);
    let (lo, hi) = y_range(-12.3, 4.1);
    assert!(lo <= -14.3 && hi >= 6.1 && (lo / 5.0).fract() == 0.0);
}

/// The lane and the response panel share their left and right edges (check 5).
#[test]
fn lane_shares_the_response_panels_x_mapping() {
    let (b, corr) = (line(|_| 0.0), line(|f| (f / 1000.0).log2()));
    for w in [364.0, 620.0, 960.0] {
        let c = FrequencyChart {
            correction: Some(&corr),
            ..chart(vec![(Line::Before, &b)])
        };
        let g = paint(&c, w).1;
        let lane = g.lane.unwrap();
        assert!(lane.height() >= 56.0);
        assert_eq!((lane.left(), lane.right()), (g.plot.left(), g.plot.right()));
        assert_eq!(
            (g.x_of(50.0), g.x_of(20_000.0)),
            (g.plot.left(), g.plot.right())
        );
    }
}

/// The played range: dimmed outside, edges named with the given numbers, no numbered
/// pins, and the proven-lift line with a dot where the correction reaches it.
#[test]
fn played_range_edges_and_proven_lift_without_pins() {
    let (b, t, corr) = (line(|_| -3.0), line(|_| 0.0), line(|_| 3.0));
    let proven = [PlotPoint::new(2.5, 6.0), PlotPoint::new(3.0, 3.0)];
    let c = FrequencyChart {
        plays: Some((249.0, 13_665.0)),
        proven: &proven,
        correction: Some(&corr),
        ..chart(vec![(Line::Before, &b), (Line::Target, &t)])
    };
    let (ctx, g) = paint(&c, 1200.0);
    let layers = painted(&ctx, "t");
    for want in ["ProvenLift", "Range"] {
        assert!(layers.contains(&want), "{layers:?}");
    }
    assert!(!layers.contains(&"Pins"), "no numbered pins: {layers:?}");
    let words = drawn_words(&ctx, "t");
    for want in ["lowest it plays · 249 Hz", "highest it plays · 13.7 kHz"] {
        assert!(words.iter().any(|w| w == want), "{want}: {words:?}");
    }
    for pin in ["1", "2", "3", "4"] {
        assert!(
            !words.iter().any(|w| w == pin),
            "pin {pin} drawn: {words:?}"
        );
    }
    assert!(g.plot.top() >= EDGE_H);
    assert_eq!(hz_edge(2_000.0), "2 kHz");
    // Narrow: the numbers alone, same height for the width.
    let (ctx, _) = paint(&c, 300.0);
    let words = drawn_words(&ctx, "t");
    assert!(words.iter().any(|w| w == "249 Hz"), "{words:?}");
}

#[test]
fn words_and_numbers() {
    assert_eq!(signed(-10.0, 0), "−10");
    assert_eq!(signed(0.0, 0), "0");
    assert_eq!(signed(-0.01, 1), "0.0");
    assert_eq!(signed(5.8, 1), "+5.8");
    assert_eq!(hz_short(452.0), "450 Hz");
    assert_eq!(hz_short(4_130.0), "4.1 kHz");
    assert_eq!(hz_short(10_000.0), "10 kHz");
    assert_eq!(
        miss_words(5.64, 3.86),
        "3.9 dB from target on average · was 5.6"
    );
}
