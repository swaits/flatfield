//! The one frequency chart (`docs/charts.md`): every screen that draws a frequency
//! response draws it here, with one fixed set of layers painted in one fixed order
//! (context first, the answer last) on one log-frequency axis.
//!
//! Direction A: one response panel (Spread, Before, Target, After) with the
//! Correction lane under it on the same x mapping, direct labels at the line ends on
//! a wide card, a key row on a narrow one, and a hover/keyboard readout. The painted
//! shapes are built once per change of data, size or theme and replayed each frame.

use crate::plot::PlotPoint;
use crate::theme::{Tokens, heading_style};
use egui::text::{LayoutJob, TextFormat};
use egui::{
    Align2, Color32, CornerRadius, FontFamily, FontId, Frame, Id, Margin, Mesh, Pos2, Rect,
    Response, RichText, Sense, Shape, Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};
use std::sync::Arc;

/// Which screen's form of the chart.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Preset {
    Review,
    Verify,
    Mini,
}

/// One thing the chart can show. Insertion order never matters: layers are painted by
/// [`Layer::priority`].
#[derive(Clone, Copy, Debug)]
pub enum Layer<'a> {
    /// Region the correction may not boost (the speaker's low end).
    CantLift { below_hz: f64 },
    /// Above "Correct up to": broad changes only.
    BroadOnly { above_hz: f64 },
    /// Per-spot lowest..highest curve.
    Spread {
        min: &'a [PlotPoint],
        max: &'a [PlotPoint],
    },
    /// Measure only: the latest sweep.
    LatestSweep(&'a [PlotPoint]),
    /// What the speaker does now.
    Before(&'a [PlotPoint]),
    /// The house curve exactly as defined.
    Target(&'a [PlotPoint]),
    /// Predicted with the correction.
    After(&'a [PlotPoint]),
    /// Re-measured through the correction.
    Verified(&'a [PlotPoint]),
}

/// A line's look, shared by the chart and every key row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Line {
    Latest,
    Before,
    Target,
    After,
    Verified,
}

impl Layer<'_> {
    /// Painting priority (docs/charts.md §3): lower is painted first.
    #[must_use]
    pub fn priority(&self, preset: Preset) -> u8 {
        match self {
            Self::CantLift { .. } | Self::BroadOnly { .. } => 20,
            Self::Spread { .. } => 40,
            Self::LatestSweep(_) => 55,
            Self::Before(_) => 60,
            Self::Target(_) => 80,
            Self::After(_) if preset == Preset::Verify => 85,
            Self::Verified(_) if preset != Preset::Verify => 85,
            Self::After(_) | Self::Verified(_) => 90,
        }
    }

    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::CantLift { .. } => "CantLift",
            Self::BroadOnly { .. } => "BroadOnly",
            Self::Spread { .. } => "Spread",
            Self::LatestSweep(_) => "LatestSweep",
            Self::Before(_) => "Before",
            Self::Target(_) => "Target",
            Self::After(_) => "After",
            Self::Verified(_) => "Verified",
        }
    }

    fn line(&self) -> Option<(Line, &[PlotPoint])> {
        match *self {
            Self::LatestSweep(p) => Some((Line::Latest, p)),
            Self::Before(p) => Some((Line::Before, p)),
            Self::Target(p) => Some((Line::Target, p)),
            Self::After(p) => Some((Line::After, p)),
            Self::Verified(p) => Some((Line::Verified, p)),
            _ => None,
        }
    }
}

/// A line's stroke and whether it is dashed (docs/charts.md §5).
#[must_use]
pub fn line_stroke(tokens: &Tokens, line: Line) -> (Stroke, bool) {
    let s = |w, c| Stroke::new(w, c);
    match line {
        Line::Latest => (s(1.0, tokens.data_measured.gamma_multiply(0.6)), false),
        Line::Before => (s(1.6, tokens.data_measured), false),
        Line::Target => (s(1.6, tokens.data_target), true),
        Line::After => (s(2.6, tokens.accent_text), false),
        Line::Verified => (s(2.6, tokens.data_verified), false),
    }
}

/// A key row's line sample in `r`.
pub fn swatch(painter: &egui::Painter, r: Rect, tokens: &Tokens, line: Line) {
    let (stroke, dashed) = line_stroke(tokens, line);
    let seg = [r.left_center(), r.right_center()];
    if dashed {
        painter.extend(Shape::dashed_line(&seg, stroke, 5.0, 3.0));
    } else {
        painter.line_segment(seg, stroke);
    }
}

/// Review's summary over the chart (docs/charts.md §8).
#[derive(Clone, Copy, Debug)]
pub struct Header<'a> {
    pub title: &'a str,
    pub curve: &'a str,
    pub before_db: f64,
    pub after_db: f64,
    /// Corrected range the numbers cover, Hz.
    pub range: (f64, f64),
    /// Largest cut (dB, Hz).
    pub cut: (f64, f64),
    /// Largest boost (dB, Hz), when there is one.
    pub lift: Option<(f64, f64)>,
    pub cant_help_below: Option<f64>,
}

/// One frequency chart.
pub struct FrequencyChart<'a> {
    /// Unique per chart; also the key of [`painted`].
    pub id: &'a str,
    pub preset: Preset,
    /// The sweep's lower edge: nothing is drawn below it.
    pub f_lo: f64,
    pub layers: Vec<Layer<'a>>,
    /// The correction's filters (no preamp or trim): the Correction lane.
    pub correction: Option<&'a [PlotPoint]>,
    pub header: Option<Header<'a>>,
}

/// The chart's x mapping, for footers drawn under it (Measure's readiness strip).
#[derive(Clone, Copy, Debug)]
pub struct Geom {
    pub plot: Rect,
    x0: f64,
    x1: f64,
}

impl Geom {
    #[must_use]
    pub fn x_of(&self, hz: f64) -> f32 {
        self.x_log(hz.log10())
    }
    fn x_log(&self, x: f64) -> f32 {
        let t = ((x - self.x0) / (self.x1 - self.x0)).clamp(0.0, 1.0);
        self.plot.left() + t as f32 * self.plot.width()
    }
    fn log_at(&self, px: f32) -> f64 {
        self.x0 + f64::from((px - self.plot.left()) / self.plot.width()) * (self.x1 - self.x0)
    }
}

const X_HI: f64 = 20_000.0;
/// Width (inside the card) from which the chart takes its wide form.
const WIDE_MIN: f32 = 560.0;
const LEFT_W: f32 = 36.0;
const LABEL_GUTTER: f32 = 118.0;
const LANE_GAP: f32 = 8.0;
const TICKS_H: f32 = 18.0;
const BANDS_H: f32 = 26.0;
const KEY_H: f32 = 22.0;

struct Dims {
    wide: bool,
    direct: bool,
    response: f32,
    lane: f32,
}

fn dims(width: f32, lane: bool) -> Dims {
    let wide = width >= WIDE_MIN;
    Dims {
        wide,
        direct: width - LEFT_W - LABEL_GUTTER >= 480.0,
        response: if wide { 236.0 } else { 200.0 },
        lane: f32::from(u8::from(lane)) * if wide { 78.0 } else { 64.0 },
    }
}

fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semibold".into()))
}

/// Layer names in the order the chart with `id` painted them last frame (tests).
#[must_use]
pub fn painted(ctx: &egui::Context, id: &str) -> Vec<&'static str> {
    ctx.data(|d| d.get_temp(Id::unique(("chart_painted", id))))
        .unwrap_or_default()
}

/// Signed number with a true minus: `+5`, `0`, `−10`.
fn signed(v: f64, decimals: usize) -> String {
    let s = format!("{v:+.decimals$}");
    if s[1..].chars().all(|c| matches!(c, '0' | '.')) {
        s[1..].to_string()
    } else {
        s.replace('-', "−")
    }
}

/// Frequency to two significant figures: `450 Hz`, `4.1 kHz`, `10 kHz`.
#[must_use]
pub fn hz_short(f: f64) -> String {
    let mag = 10f64.powf(f.log10().floor() - 1.0);
    let r = (f / mag).round() * mag;
    match r {
        r if r >= 10_000.0 => format!("{:.0} kHz", r / 1_000.0),
        r if r >= 1_000.0 => format!("{:.1} kHz", r / 1_000.0),
        r => format!("{r:.0} Hz"),
    }
}

fn tick_label(f: f64) -> String {
    if f >= 1_000.0 {
        format!("{}k", f / 1_000.0)
    } else {
        format!("{f}")
    }
}

/// Measure's one-line summary: `3.5 → 1.4 dB off`.
#[must_use]
pub fn mini_note(before: f64, after: f64) -> String {
    format!("{before:.1} → {after:.1} dB off")
}

/// The y range: every drawn value, padded 2 dB, rounded out to 5 dB, at least 20 dB.
#[must_use]
pub fn y_range(lo: f64, hi: f64) -> (f64, f64) {
    if !lo.is_finite() || !hi.is_finite() {
        return (-15.0, 5.0);
    }
    let (mut a, mut b) = (
        ((lo - 2.0) / 5.0).floor() * 5.0,
        ((hi + 2.0) / 5.0).ceil() * 5.0,
    );
    while b - a < 20.0 {
        if hi - a > b - lo { b += 5.0 } else { a -= 5.0 }
    }
    (a, b)
}

/// The value of `pts` at the point nearest `x` (log10 Hz).
fn at(pts: &[PlotPoint], x: f64) -> Option<f64> {
    let i = pts.partition_point(|p| p.x < x);
    [i.checked_sub(1), (i < pts.len()).then_some(i)]
        .into_iter()
        .flatten()
        .min_by(|&a, &b| (pts[a].x - x).abs().total_cmp(&(pts[b].x - x).abs()))
        .map(|k| pts[k].y)
}

/// Filled band between two polylines with the same x positions.
fn band(upper: &[Pos2], lower: &[Pos2], color: Color32) -> Shape {
    let mut m = Mesh::default();
    for (u, l) in upper.iter().zip(lower) {
        let i = m.vertices.len() as u32;
        m.colored_vertex(*u, color);
        m.colored_vertex(*l, color);
        if i >= 2 {
            m.add_triangle(i - 2, i - 1, i);
            m.add_triangle(i - 1, i, i + 1);
        }
    }
    Shape::mesh(m)
}

/// Shapes recorded once (relative to the chart's top-left), each with its clip.
struct Rec<'a> {
    p: &'a egui::Painter,
    clip: Option<Rect>,
    out: Vec<(Option<Rect>, Shape)>,
    texts: &'a mut Texts,
}

/// Laid-out text kept across rebuilds (egui's own cache drops what a frame did not
/// use): a new solve lays out only its new numbers.
type Texts = std::collections::HashMap<u64, Arc<egui::Galley>>;

impl Rec<'_> {
    fn add(&mut self, s: impl Into<Shape>) {
        self.out.push((self.clip, s.into()));
    }
    fn seg(&mut self, a: Pos2, b: Pos2, s: Stroke) {
        self.add(Shape::line_segment([a, b], s));
    }
    fn text(&mut self, at: Pos2, anchor: Align2, text: impl ToString, font: FontId, c: Color32) {
        use std::hash::{Hash, Hasher};
        let text = text.to_string();
        let mut h = std::hash::DefaultHasher::new();
        (&text, &font, c, self.p.pixels_per_point().to_bits()).hash(&mut h);
        let p = self.p;
        let g = Arc::clone(
            self.texts
                .entry(h.finish())
                .or_insert_with(|| p.layout_no_wrap(text, font, c)),
        );
        let r = anchor.anchor_size(at, g.size());
        self.add(Shape::galley(r.min, g, c));
    }
}

/// What a frame replays: the shapes and the mapping, for one data/size/theme key.
struct Built {
    key: u64,
    shapes: Vec<(Option<Rect>, Shape)>,
    names: Vec<&'static str>,
    geom: Geom,
    lane: Option<Rect>,
    y: (f64, f64),
}

impl FrequencyChart<'_> {
    fn hero(&self) -> Option<&[PlotPoint]> {
        self.layers.iter().find_map(|l| match (l, self.preset) {
            (Layer::Verified(p), Preset::Verify)
            | (Layer::After(p), Preset::Review | Preset::Mini) => Some(*p),
            _ => None,
        })
    }

    fn cant_lift(&self) -> Option<f64> {
        self.layers.iter().find_map(|l| match l {
            Layer::CantLift { below_hz } => Some(*below_hz),
            _ => None,
        })
    }

    fn broad_only(&self) -> Option<f64> {
        self.layers.iter().find_map(|l| match l {
            Layer::BroadOnly { above_hz } => Some(*above_hz),
            _ => None,
        })
    }

    fn is_hero(&self, pts: &[PlotPoint]) -> bool {
        self.hero().is_some_and(|h| std::ptr::eq(h, pts))
    }

    /// The part of a line that is drawn: from `f_lo` up, and the hero from the low end.
    fn drawn<'p>(&self, pts: &'p [PlotPoint]) -> &'p [PlotPoint] {
        let lo = if self.is_hero(pts) {
            self.cant_lift().unwrap_or(0.0).max(self.f_lo)
        } else {
            self.f_lo
        };
        &pts[pts.partition_point(|p| p.x < lo.log10() - 1e-9)..]
    }

    /// Height of the whole chart at `width` (Review, Verify): depends on the width alone.
    #[must_use]
    pub fn height(&self, width: f32) -> f32 {
        let d = dims(width, self.correction.is_some());
        let key = if d.direct { 0.0 } else { KEY_H };
        let lane = if d.lane > 0.0 { LANE_GAP + d.lane } else { 0.0 };
        key + d.response + lane + TICKS_H + BANDS_H
    }

    /// Review and Verify: the header, the key row (narrow), then the chart.
    pub fn show(&self, ui: &mut Ui, tokens: &Tokens) -> Response {
        let width = ui.available_width();
        let d = dims(width, self.correction.is_some());
        if let Some(h) = &self.header {
            header(ui, tokens, h, d.wide);
            ui.add_space(12.0);
        }
        let mut h = self.height(width);
        if !d.direct {
            self.key_row(ui, tokens);
            h -= KEY_H;
        }
        let (rect, _) = ui.allocate_exact_size(vec2(width, h), Sense::hover());
        self.paint_in(ui, tokens, rect).1
    }

    fn key_row(&self, ui: &mut Ui, tokens: &Tokens) {
        let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), KEY_H), Sense::hover());
        let mut x = row.left() + LEFT_W;
        for (line, _) in self.layers.iter().filter_map(Layer::line) {
            let name = match line {
                Line::Before => "Before",
                Line::Target => "Target",
                Line::After => "After",
                Line::Verified => "Measured",
                Line::Latest => "Latest sweep",
            };
            let sw = Rect::from_min_size(pos2(x, row.center().y - 5.0), vec2(18.0, 10.0));
            swatch(ui.painter(), sw, tokens, line);
            let g =
                ui.painter()
                    .layout_no_wrap(name.into(), FontId::proportional(12.0), tokens.text);
            x = sw.right() + 6.0 + g.size().x + 16.0;
            ui.painter().galley(
                pos2(sw.right() + 6.0, row.center().y - g.size().y / 2.0),
                g,
                tokens.text,
            );
        }
    }

    /// Everything the built shapes depend on, hashed (Fx-style: a few ns per value).
    fn key(&self, tokens: &Tokens, size: Vec2, ppp: f32) -> u64 {
        let mut h = 0u64;
        let mut mix = |v: u64| h = (h.rotate_left(5) ^ v).wrapping_mul(0x517c_c1b7_2722_0a95);
        let pts = |mix: &mut dyn FnMut(u64), p: &[PlotPoint]| {
            mix(p.len() as u64);
            p.iter().for_each(|q| {
                mix(q.x.to_bits());
                mix(q.y.to_bits());
            });
        };
        for l in &self.layers {
            mix(u64::from(l.priority(self.preset)) << 8 | l.name().len() as u64);
            match l {
                Layer::CantLift { below_hz: f } | Layer::BroadOnly { above_hz: f } => {
                    mix(f.to_bits())
                }
                Layer::Spread { min, max } => {
                    pts(&mut mix, min);
                    pts(&mut mix, max);
                }
                other => pts(&mut mix, other.line().map_or(&[], |(_, p)| p)),
            }
        }
        pts(&mut mix, self.correction.unwrap_or(&[]));
        for v in [
            f64::from(size.x),
            f64::from(size.y),
            f64::from(ppp),
            self.f_lo,
        ] {
            mix(v.to_bits());
        }
        mix(u64::from(tokens.dark_mode) << 2 | self.preset as u64);
        mix(self.header.map_or(0, |h| h.curve.len() as u64));
        h
    }

    /// Paint the chart into `rect` (axes included) and handle hover and keys.
    pub fn paint_in(&self, ui: &Ui, tokens: &Tokens, rect: Rect) -> (Geom, Response) {
        let ctx = ui.ctx();
        let resp = ui.interact(rect, Id::unique(("chart", self.id)), Sense::click());
        resp.widget_info(|| {
            let names: Vec<&str> = self.layers.iter().map(Layer::name).collect();
            egui::WidgetInfo::labeled(
                egui::Role::Image,
                true,
                format!("Frequency chart: {}", names.join(", ")),
            )
        });
        let slot = Id::unique(("chart_built", self.id));
        let key = self.key(tokens, rect.size(), ctx.pixels_per_point());
        // At most one chart is rebuilt per frame; another shows its last shapes for
        // that one frame, so a solve landing never pays for every chart at once.
        let (pass, turn) = (ctx.cumulative_pass_nr(), Id::unique("chart_built_pass"));
        let old = ctx.data(|d| d.get_temp::<Arc<Built>>(slot));
        let built = match old {
            Some(b) if b.key == key => b,
            Some(b) if ctx.data(|d| d.get_temp::<u64>(turn)) == Some(pass) => {
                ctx.request_repaint();
                b
            }
            _ => {
                let texts: Arc<std::sync::Mutex<Texts>> = ctx
                    .data_mut(|d| Arc::clone(d.get_temp_mut_or_default(Id::unique("chart_texts"))));
                let mut texts = texts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if texts.len() > 1_000 {
                    texts.clear();
                }
                let b = Arc::new(self.build(ui.painter(), tokens, rect.size(), key, &mut texts));
                ctx.data_mut(|d| {
                    d.insert_temp(slot, Arc::clone(&b));
                    d.insert_temp(turn, pass);
                });
                b
            }
        };
        let delta = rect.min.to_vec2();
        let p = ui.painter();
        for (clip, s) in &built.shapes {
            let mut s = s.clone();
            s.translate(delta);
            match clip {
                Some(c) => p
                    .with_clip_rect(c.translate(delta).intersect(p.clip_rect()))
                    .add(s),
                None => p.add(s),
            };
        }
        let g = Geom {
            plot: built.geom.plot.translate(delta),
            ..built.geom
        };
        let lane = built.lane.map(|r| r.translate(delta));
        let mut names = built.names.clone();
        if let Some(x) = self.crosshair(ui, &resp, &g, lane) {
            names.push("Hover");
            let pinned = self.preset == Preset::Mini || !dims(rect.width(), false).wide;
            self.paint_hover(p, tokens, &g, built.y, lane, x, pinned);
        }
        ctx.data_mut(|d| d.insert_temp(Id::unique(("chart_painted", self.id)), names));
        (g, resp)
    }

    /// Record every static shape for a chart of `size` at the origin.
    fn build(
        &self,
        painter: &egui::Painter,
        tokens: &Tokens,
        size: Vec2,
        key: u64,
        texts: &mut Texts,
    ) -> Built {
        let mini = self.preset == Preset::Mini;
        let d = dims(size.x, self.correction.is_some());
        let right = if mini {
            6.0
        } else if d.direct {
            LABEL_GUTTER
        } else {
            8.0
        };
        let lane_h = if mini || d.lane == 0.0 {
            0.0
        } else {
            LANE_GAP + d.lane
        };
        let bottom = if mini {
            14.0
        } else {
            TICKS_H + BANDS_H + lane_h
        };
        let left = if mini { 30.0 } else { LEFT_W };
        let plot = Rect::from_min_max(pos2(left, 0.0), (size - vec2(right, bottom)).to_pos2());
        let lane = (lane_h > 0.0).then(|| {
            Rect::from_min_size(
                pos2(plot.left(), plot.bottom() + LANE_GAP),
                vec2(plot.width(), d.lane),
            )
        });
        let g = Geom {
            plot,
            x0: self.f_lo.log10(),
            x1: X_HI.log10(),
        };
        let mut r = Rec {
            p: painter,
            clip: None,
            out: Vec::new(),
            texts,
        };
        if plot.width() < 10.0 || plot.height() < 10.0 {
            return Built {
                key,
                shapes: Vec::new(),
                names: Vec::new(),
                geom: g,
                lane,
                y: (-15.0, 5.0),
            };
        }
        // Y range over everything drawn.
        let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
        for l in &self.layers {
            let sets = match l {
                Layer::Spread { min, max } => [Some(*min), Some(*max)],
                other => [other.line().map(|(_, p)| p), None],
            };
            for q in sets.into_iter().flatten().flat_map(|p| self.drawn(p)) {
                (lo, hi) = (lo.min(q.y), hi.max(q.y));
            }
        }
        let (y0, y1) = y_range(lo, hi);
        let y = |db: f64| plot.bottom() - ((db - y0) / (y1 - y0)) as f32 * plot.height();
        let to = |s: &[PlotPoint]| -> Vec<Pos2> {
            self.drawn(s)
                .iter()
                .map(|q| pos2(g.x_log(q.x), y(q.y)))
                .collect()
        };

        let mut order: Vec<(u8, &str, usize)> = self
            .layers
            .iter()
            .enumerate()
            .map(|(i, l)| (l.priority(self.preset), l.name(), i))
            .collect();
        order.push((30, "Grid", usize::MAX)); // grid, axes, lane
        order.sort_unstable();
        let mut names = Vec::with_capacity(order.len() + 2);
        let panels: Vec<Rect> = std::iter::once(plot).chain(lane).collect();
        for (_, name, i) in order {
            names.push(name);
            r.clip = Some(plot);
            match self.layers.get(i) {
                None => {
                    r.clip = None;
                    self.grid(&mut r, tokens, &g, (y0, y1), &y, lane);
                    if let Some(lr) = lane {
                        names.push("Lane");
                        self.lane(&mut r, tokens, &g, lr);
                    }
                }
                Some(Layer::CantLift { below_hz }) => {
                    for p in &panels {
                        let reg = Rect::from_min_max(p.min, pos2(g.x_of(*below_hz), p.bottom()));
                        r.clip = Some(reg);
                        r.add(Shape::rect_filled(reg, 0.0, tokens.data_region));
                        let mut x = reg.left() - reg.height();
                        while x < reg.right() {
                            r.seg(
                                pos2(x, reg.bottom()),
                                pos2(x + reg.height(), reg.top()),
                                Stroke::new(2.5, tokens.data_hatch),
                            );
                            x += 7.0 * std::f32::consts::SQRT_2;
                        }
                    }
                }
                Some(Layer::BroadOnly { above_hz }) => {
                    r.clip = None;
                    for p in &panels {
                        let reg = Rect::from_min_max(pos2(g.x_of(*above_hz), p.top()), p.max);
                        r.add(Shape::rect_filled(reg, 0.0, tokens.data_region));
                    }
                }
                Some(Layer::Spread { min, max }) => {
                    r.add(band(&to(max), &to(min), tokens.data_spread))
                }
                Some(l) => {
                    let (line, pts) = l.line().expect("a line layer");
                    let (mut stroke, dashed) = line_stroke(tokens, line);
                    let hero = self.is_hero(pts);
                    if !hero && matches!(line, Line::After | Line::Verified) {
                        stroke.width = 1.6;
                    }
                    let mut pts = to(pts);
                    if dashed {
                        // One dash shape per path segment: points ≥ 4 px apart, so a dash
                        // is never cut into specks.
                        let last = pts.last().copied();
                        pts.dedup_by(|b, a| b.x - a.x < 4.0);
                        pts.extend(last.filter(|l| pts.last() != Some(l)));
                        Shape::dashed_line(&pts, stroke, 7.0, 4.0)
                            .into_iter()
                            .for_each(|s| r.add(s));
                    } else {
                        pts.dedup();
                        if hero {
                            r.add(Shape::line(
                                pts.clone(),
                                Stroke::new(5.6, tokens.surface_card),
                            ));
                        }
                        r.add(Shape::line(pts, stroke));
                    }
                }
            }
        }
        if !mini {
            names.push("Labels");
            r.clip = None;
            self.labels(&mut r, tokens, &g, &y, lane, d.direct);
        }
        Built {
            key,
            shapes: r.out,
            names,
            geom: g,
            lane,
            y: (y0, y1),
        }
    }

    /// Lane scale: ±M, M = max(6, ⌈max |correction| / 3⌉·3).
    fn lane_m(&self) -> f64 {
        let big = self
            .correction
            .unwrap_or(&[])
            .iter()
            .filter(|p| p.x >= self.f_lo.log10())
            .fold(0.0f64, |a, p| a.max(p.y.abs()));
        ((big / 3.0).ceil() * 3.0).max(6.0)
    }

    fn lane(&self, r: &mut Rec<'_>, tokens: &Tokens, g: &Geom, lr: Rect) {
        let m = self.lane_m();
        let c = self.correction.unwrap_or(&[]);
        let pts: Vec<Pos2> = self
            .drawn(c)
            .iter()
            .map(|q| {
                pos2(
                    g.x_log(q.x),
                    lr.center().y - (q.y / m) as f32 * lr.height() / 2.0,
                )
            })
            .collect();
        let zero: Vec<Pos2> = pts.iter().map(|q| pos2(q.x, lr.center().y)).collect();
        r.clip = Some(lr);
        r.add(band(&pts, &zero, tokens.data_lane));
        r.add(Shape::line(pts, Stroke::new(1.6, tokens.accent_text)));
        r.clip = None;
    }

    fn grid(
        &self,
        r: &mut Rec<'_>,
        tokens: &Tokens,
        g: &Geom,
        (y0, y1): (f64, f64),
        y: &dyn Fn(f64) -> f32,
        lane: Option<Rect>,
    ) {
        let mini = self.preset == Preset::Mini;
        let grid = Stroke::new(1.0, tokens.data_grid);
        let font = FontId::monospace(if mini { 10.0 } else { 11.0 });
        let plot = g.plot;
        let ticks: &[f64] = match plot.width() {
            _ if mini => &[100.0, 1_000.0, 10_000.0],
            w if w < 300.0 => &[100.0, 1_000.0, 10_000.0],
            w if w < 520.0 => &[100.0, 200.0, 500.0, 1_000.0, 2_000.0, 5_000.0, 10_000.0],
            _ => &[
                20.0, 50.0, 100.0, 200.0, 500.0, 1_000.0, 2_000.0, 5_000.0, 10_000.0, 20_000.0,
            ],
        };
        let bottom = lane.map_or(plot.bottom(), |l| l.bottom());
        for &f in ticks.iter().filter(|&&f| f >= self.f_lo - 1e-6) {
            let x = g.x_of(f);
            for p in std::iter::once(plot).chain(lane) {
                r.seg(pos2(x, p.top()), pos2(x, p.bottom()), grid);
            }
            r.text(
                pos2(x, bottom + 3.0),
                Align2::CENTER_TOP,
                tick_label(f),
                font.clone(),
                tokens.text_muted,
            );
        }
        // Grid step: the smallest of 3/5/10 dB leaving ≥ 24 px between labels.
        let px_db = plot.height() / (y1 - y0) as f32;
        let step = [3.0, 5.0, 10.0, 20.0]
            .into_iter()
            .find(|s| *s as f32 * px_db >= 24.0)
            .unwrap_or(20.0);
        let mut db = (y0 / step).ceil() * step;
        while db <= y1 + 1e-9 {
            let yy = y(db);
            r.seg(pos2(plot.left(), yy), pos2(plot.right(), yy), grid);
            if yy - plot.top() >= 6.0 && plot.bottom() - yy >= 6.0 {
                r.text(
                    pos2(plot.left() - 6.0, yy),
                    Align2::RIGHT_CENTER,
                    signed(db, 0),
                    font.clone(),
                    tokens.text_muted,
                );
            }
            db += step;
        }
        if let Some(l) = lane {
            let m = self.lane_m();
            for v in [m / 2.0, 0.0, -m / 2.0] {
                let yy = l.center().y - (v / m) as f32 * l.height() / 2.0;
                r.seg(
                    pos2(l.left(), yy),
                    pos2(l.right(), yy),
                    if v == 0.0 {
                        Stroke::new(1.0, tokens.border)
                    } else {
                        grid
                    },
                );
                r.text(
                    pos2(l.left() - 6.0, yy),
                    Align2::RIGHT_CENTER,
                    signed(v, 0),
                    font.clone(),
                    tokens.text_muted,
                );
            }
        }
        if !mini {
            // Band words under the ticks, each over a bar spanning its range.
            let top = bottom + TICKS_H + 2.0;
            for (lo, hi, word) in [
                (self.f_lo, 250.0, "bass"),
                (250.0, 4_000.0, "mids"),
                (4_000.0, X_HI, "treble"),
            ] {
                let (a, b) = (g.x_of(lo) + 2.0, g.x_of(hi) - 2.0);
                if b - a >= 20.0 {
                    r.seg(pos2(a, top), pos2(b, top), Stroke::new(2.0, tokens.border));
                    r.text(
                        pos2((a + b) / 2.0, top + 4.0),
                        Align2::CENTER_TOP,
                        word,
                        FontId::proportional(11.0),
                        tokens.text_muted,
                    );
                }
            }
        }
    }

    fn labels(
        &self,
        r: &mut Rec<'_>,
        tokens: &Tokens,
        g: &Geom,
        y: &dyn Fn(f64) -> f32,
        lane: Option<Rect>,
        direct: bool,
    ) {
        let small = FontId::proportional(11.0);
        let plot = g.plot;
        if let Some(below) = self.cant_lift() {
            let words = match g.x_of(below) - plot.left() {
                w if w >= 150.0 => format!(
                    "Can't be lifted below {}\nspeaker too weak here",
                    hz_short(below)
                ),
                w if w >= 70.0 => "Can't lift".to_string(),
                _ => String::new(),
            };
            r.text(
                plot.left_top() + vec2(6.0, 5.0),
                Align2::LEFT_TOP,
                words,
                small.clone(),
                tokens.text_muted,
            );
        }
        if let Some(above) = self.broad_only() {
            let words = match plot.right() - g.x_of(above) {
                w if w >= 110.0 => format!(
                    "Broad only above {}",
                    tick_label((above / 100.0).round() * 100.0)
                ),
                w if w >= 46.0 => "Broad only".to_string(),
                _ => String::new(),
            };
            r.text(
                plot.right_top() + vec2(-6.0, 5.0),
                Align2::RIGHT_TOP,
                words,
                small.clone(),
                tokens.text_muted,
            );
        }
        if let (Some(c), Some(lr)) = (self.correction, lane) {
            // The largest boost and cut inside the corrected range, labelled in place.
            let (lo, hi) = (
                self.cant_lift().unwrap_or(0.0).max(self.f_lo).log10(),
                self.broad_only().unwrap_or(X_HI).log10(),
            );
            let inside: Vec<PlotPoint> = c
                .iter()
                .copied()
                .filter(|q| q.x >= lo - 1e-9 && q.x <= hi + 1e-9)
                .collect();
            let m = self.lane_m();
            let ext = [
                inside
                    .iter()
                    .max_by(|a, b| a.y.total_cmp(&b.y))
                    .filter(|q| q.y >= 0.5),
                inside
                    .iter()
                    .min_by(|a, b| a.y.total_cmp(&b.y))
                    .filter(|q| q.y <= -0.5),
            ];
            for q in ext.into_iter().flatten() {
                let yy = (lr.center().y - (q.y / m) as f32 * lr.height() / 2.0)
                    .clamp(lr.top() + 7.0, lr.bottom() - 7.0);
                r.text(
                    pos2(g.x_log(q.x) + 6.0, yy),
                    Align2::LEFT_CENTER,
                    format!("{} dB", signed(q.y, 1)),
                    FontId::monospace(11.0),
                    tokens.text,
                );
            }
            let mut job = LayoutJob::default();
            if !direct {
                job.append(
                    "Correction  ",
                    0.0,
                    TextFormat::simple(semibold(11.0), tokens.accent_text),
                );
            }
            job.append(
                "boost ↑",
                0.0,
                TextFormat::simple(small.clone(), tokens.text_muted),
            );
            let gal = r.p.layout_job(job);
            r.add(Shape::galley(
                lr.left_top() + vec2(6.0, 3.0),
                gal,
                tokens.text_muted,
            ));
            r.text(
                lr.left_bottom() + vec2(6.0, -3.0),
                Align2::LEFT_BOTTOM,
                "cut ↓",
                small,
                tokens.text_muted,
            );
            if direct {
                r.text(
                    pos2(lr.right() + 8.0, lr.center().y),
                    Align2::LEFT_CENTER,
                    "Correction",
                    semibold(13.0),
                    tokens.accent_text,
                );
            }
        }
        if !direct {
            return;
        }
        // Direct labels at the line ends, de-collided by one line height.
        let curve = self.header.map_or("", |h| h.curve);
        let mut labels: Vec<(f32, String, Color32, bool)> = Vec::new();
        for l in &self.layers {
            let Some((line, pts)) = l.line() else {
                continue;
            };
            let Some(last) = self.drawn(pts).last() else {
                continue;
            };
            let (text, color, bold) = match line {
                Line::After => ("After correction".to_string(), tokens.accent_text, true),
                Line::Target if curve.is_empty() => ("Target".to_string(), tokens.text, false),
                Line::Target => (format!("Target · {curve}"), tokens.text, false),
                Line::Before => ("Before".to_string(), tokens.data_measured, false),
                Line::Verified => ("Measured".to_string(), tokens.data_verified, true),
                Line::Latest => continue,
            };
            labels.push((
                y(last.y).clamp(plot.top() + 7.0, plot.bottom() - 7.0),
                text,
                color,
                bold,
            ));
        }
        labels.sort_by(|a, b| a.0.total_cmp(&b.0));
        for i in 1..labels.len() {
            labels[i].0 = labels[i].0.max(labels[i - 1].0 + 16.0);
        }
        let over = labels
            .last()
            .map_or(0.0, |l| (l.0 - (plot.bottom() - 7.0)).max(0.0));
        for (yy, text, color, bold) in labels {
            let font = if bold {
                semibold(13.0)
            } else {
                FontId::proportional(13.0)
            };
            r.text(
                pos2(plot.right() + 8.0, yy - over),
                Align2::LEFT_CENTER,
                text,
                font,
                color,
            );
        }
    }

    /// The crosshair's frequency (log10 Hz) from the pointer, or the keys while focused,
    /// snapped to the nearest grid frequency of the reference line.
    fn crosshair(&self, ui: &Ui, resp: &Response, g: &Geom, lane: Option<Rect>) -> Option<f64> {
        let key = Id::unique(("chart_cross", self.id));
        let ctx = ui.ctx();
        let mut x: Option<f64> = ctx.data(|d| d.get_temp(key));
        let area = lane.map_or(g.plot, |r| g.plot.union(r));
        if let Some(pos) = resp.hover_pos().filter(|p| area.contains(*p)) {
            x = Some(g.log_at(pos.x));
        } else if !resp.has_focus() {
            x = None;
        }
        if resp.has_focus() {
            let filter = egui::EventFilter {
                horizontal_arrows: true,
                escape: true,
                ..Default::default()
            };
            ctx.memory_mut(|m| m.set_focus_lock_filter(resp.id, filter));
            let step = 2f64.log10() / 6.0;
            ui.input(|i| {
                let start = x.unwrap_or(3.0);
                if i.key_pressed(egui::Key::ArrowRight) {
                    x = Some(start + step);
                }
                if i.key_pressed(egui::Key::ArrowLeft) {
                    x = Some(start - step);
                }
                if i.key_pressed(egui::Key::Escape) {
                    x = None;
                }
            });
        }
        let x = x.map(|v| v.clamp(g.x0, g.x1));
        ctx.data_mut(|d| match x {
            Some(v) => {
                d.insert_temp(key, v);
            }
            None => d.remove::<f64>(key),
        });
        let refl = self
            .hero()
            .or_else(|| self.layers.iter().find_map(|l| l.line().map(|(_, p)| p)))?;
        let x = x?;
        let i = refl.partition_point(|p| p.x < x);
        let near = [i.checked_sub(1), (i < refl.len()).then_some(i)];
        near.into_iter()
            .flatten()
            .map(|k| refl[k].x)
            .min_by(|a, b| (a - x).abs().total_cmp(&(b - x).abs()))
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_hover(
        &self,
        p: &egui::Painter,
        tokens: &Tokens,
        g: &Geom,
        (y0, y1): (f64, f64),
        lane: Option<Rect>,
        x: f64,
        pinned: bool,
    ) {
        let plot = g.plot;
        let y = |db: f64| plot.bottom() - ((db - y0) / (y1 - y0)) as f32 * plot.height();
        let px = g.x_log(x);
        p.line_segment(
            [
                pos2(px, plot.top()),
                pos2(px, lane.map_or(plot.bottom(), |r| r.bottom())),
            ],
            Stroke::new(1.0, tokens.text_muted),
        );
        let target = self.layers.iter().find_map(|l| match l {
            Layer::Target(t) => at(t, x),
            _ => None,
        });
        let shown = |pts: &[PlotPoint]| self.drawn(pts).first().is_some_and(|q| q.x <= x + 1e-9);
        if let Some(v) = self.hero().filter(|h| shown(h)).and_then(|h| at(h, x)) {
            p.circle(
                pos2(px, y(v)),
                3.5,
                tokens.accent_text,
                Stroke::new(1.5, tokens.surface_card),
            );
        }
        let vs = |v: f64| {
            target.map_or(format!("{} dB", signed(v, 1)), |t| {
                format!("{} dB vs target", signed(v - t, 1))
            })
        };
        let mut rows: Vec<(Color32, &str, String)> = Vec::new();
        for (line, pts) in self.layers.iter().filter_map(Layer::line) {
            let Some(v) = at(pts, x).filter(|_| shown(pts)) else {
                continue;
            };
            match line {
                Line::Before => rows.push((tokens.data_measured, "Before", vs(v))),
                Line::After => rows.push((tokens.accent_text, "After", vs(v))),
                Line::Verified => rows.push((tokens.data_verified, "Measured", vs(v))),
                Line::Target | Line::Latest => {}
            }
        }
        if let Some(c) = self.correction.and_then(|c| at(c, x)) {
            rows.push((
                tokens.accent_text,
                "Correction",
                format!("{} dB", signed(c, 1)),
            ));
        }
        let title = p.layout_no_wrap(hz_short(10f64.powf(x)), semibold(12.0), tokens.text);
        let lay = |s: &str, f: FontId| p.layout_no_wrap(s.to_string(), f, tokens.text);
        let lines: Vec<_> = rows
            .iter()
            .map(|(c, n, v)| {
                (
                    *c,
                    lay(n, FontId::proportional(12.0)),
                    lay(v, FontId::monospace(12.0)),
                )
            })
            .collect();
        let name_w = lines.iter().map(|l| l.1.size().x).fold(0.0, f32::max);
        let val_w = lines.iter().map(|l| l.2.size().x).fold(0.0, f32::max);
        let w = (name_w + val_w + 26.0).max(title.size().x) + 20.0;
        let h = 10.0 + 18.0 * (1 + lines.len()) as f32;
        let left = if px + 10.0 + w > plot.right() {
            px - 10.0 - w
        } else {
            px + 10.0
        };
        let card = if pinned {
            Rect::from_min_size(plot.left_top() + vec2(4.0, 4.0), vec2(w, h))
        } else {
            Rect::from_min_size(
                pos2(left.max(plot.left()), plot.center().y - h / 2.0),
                vec2(w, h),
            )
        };
        p.rect(
            card,
            6.0,
            tokens.bg,
            Stroke::new(1.0, tokens.border),
            StrokeKind::Inside,
        );
        p.galley(card.min + vec2(10.0, 6.0), title, tokens.text);
        for (k, (c, n, v)) in lines.into_iter().enumerate() {
            let row_y = card.top() + 15.0 + 18.0 * (k + 1) as f32;
            p.circle_filled(pos2(card.left() + 13.0, row_y), 3.0, c);
            p.galley(
                pos2(card.left() + 22.0, row_y - n.size().y / 2.0),
                n,
                tokens.text,
            );
            p.galley(
                pos2(card.right() - 10.0 - v.size().x, row_y - v.size().y / 2.0),
                v,
                tokens.text,
            );
        }
    }
}

/// Title, what the numbers cover, the before → after numbers and the chips (§8).
fn header(ui: &mut Ui, tokens: &Tokens, h: &Header<'_>, wide: bool) {
    let numbers = |ui: &mut Ui| {
        let size = if wide { 26.0 } else { 22.0 };
        let mut job = LayoutJob::default();
        let fmt = |s: f32, c: Color32| TextFormat::simple(FontId::monospace(s), c);
        job.append(
            &format!("{:.1}", h.before_db),
            0.0,
            fmt(size, tokens.text_muted),
        );
        job.append(" dB → ", 0.0, fmt(size * 0.7, tokens.text_muted));
        job.append(
            &format!("{:.1}", h.after_db),
            0.0,
            fmt(size, tokens.accent_text),
        );
        job.append(" dB", 0.0, fmt(size * 0.7, tokens.accent_text));
        ui.label(job);
    };
    let titles = |ui: &mut Ui| {
        ui.label(
            RichText::new(h.title)
                .text_style(heading_style())
                .color(tokens.text),
        );
        let (a, b) = (hz_short(h.range.0), hz_short(h.range.1));
        let words = format!("Target: {} curve · average miss from {a} to {b}", h.curve);
        ui.label(RichText::new(words).size(12.0).color(tokens.text_muted));
    };
    if wide {
        ui.horizontal(|ui| {
            ui.vertical(titles);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), numbers);
        });
    } else {
        ui.vertical(titles);
        numbers(ui);
    }
    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
        let chip = |ui: &mut Ui, name: &str, rest: String, tinted: bool| {
            let mut job = LayoutJob::default();
            job.append(name, 0.0, TextFormat::simple(semibold(12.0), tokens.text));
            job.append(
                &rest,
                0.0,
                TextFormat::simple(FontId::monospace(12.0), tokens.text),
            );
            // Wrap by whole chip.
            let w = ui.painter().layout_job(job.clone()).size().x + 20.0;
            if w > ui.available_width() && ui.cursor().min.x > ui.max_rect().left() {
                ui.end_row();
            }
            let f = Frame::new()
                .inner_margin(Margin::symmetric(10, 4))
                .corner_radius(CornerRadius::same(6));
            let f = if tinted {
                f.fill(tokens.accent_tint)
            } else {
                f.stroke(Stroke::new(1.0, tokens.border))
            };
            f.show(ui, |ui| ui.add(egui::Label::new(job).extend()));
        };
        if h.cut.0 <= -0.05 {
            chip(
                ui,
                "Cuts",
                format!(" {} dB at {}", signed(h.cut.0, 1), hz_short(h.cut.1)),
                true,
            );
        }
        if let Some((db, f)) = h.lift.filter(|l| l.0 >= 0.05) {
            chip(
                ui,
                "Lifts",
                format!(" {} dB at {}", signed(db, 1), hz_short(f)),
                true,
            );
        }
        if let Some(f) = h.cant_help_below {
            chip(
                ui,
                "Can't help",
                format!(" bass below {}", hz_short(f)),
                false,
            );
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(f: impl Fn(f64) -> f64) -> Vec<PlotPoint> {
        flatfield_dsp::response::log_grid(50.0, 20_000.0, 24)
            .into_iter()
            .map(|hz| PlotPoint::new(hz.log10(), f(hz)))
            .collect()
    }

    fn chart<'a>(layers: Vec<Layer<'a>>, corr: Option<&'a [PlotPoint]>) -> FrequencyChart<'a> {
        FrequencyChart {
            id: "t",
            preset: Preset::Review,
            f_lo: 50.0,
            layers,
            correction: corr,
            header: None,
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

    /// Layers inserted in reverse priority paint in the spec's order (§3, check 1).
    #[test]
    fn layers_paint_in_priority_order_whatever_the_insertion_order() {
        let (b, t, a, corr) = (line(|_| -3.0), line(|_| 0.0), line(|_| -1.0), line(|_| 1.0));
        let c = chart(
            vec![
                Layer::After(&a),
                Layer::Target(&t),
                Layer::Before(&b),
                Layer::Spread { min: &b, max: &a },
                Layer::BroadOnly { above_hz: 10_000.0 },
                Layer::CantLift { below_hz: 300.0 },
            ],
            Some(&corr),
        );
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
        let c = chart(
            vec![
                Layer::CantLift { below_hz: 300.0 },
                Layer::Before(&b),
                Layer::After(&a),
            ],
            None,
        );
        assert!(c.drawn(&a).iter().all(|p| p.x >= 300f64.log10() - 1e-9));
        assert_eq!(c.drawn(&b).len(), b.len());
        assert_eq!(y_range(-30.0, 1.0), (-35.0, 5.0));
        assert_eq!(y_range(-1.0, 1.0).1 - y_range(-1.0, 1.0).0, 20.0);
        let (lo, hi) = y_range(-12.3, 4.1);
        assert!(lo <= -14.3 && hi >= 6.1 && (lo / 5.0).fract() == 0.0);
    }

    /// The lane and the response panel share their left and right edges (check 5).
    #[test]
    fn lane_shares_the_response_panels_x_mapping() {
        let (b, corr) = (line(|_| 0.0), line(|f| (f / 1000.0).log2()));
        for w in [364.0, 620.0, 960.0] {
            let c = chart(vec![Layer::Before(&b)], Some(&corr));
            let g = paint(&c, w).1;
            assert!(dims(w, true).lane >= 56.0);
            assert_eq!(
                (g.x_of(50.0), g.x_of(20_000.0)),
                (g.plot.left(), g.plot.right())
            );
        }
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
        assert_eq!(mini_note(3.46, 1.44), "3.5 → 1.4 dB off");
    }
}
