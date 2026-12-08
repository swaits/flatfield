//! The one frequency chart (`docs/charts.md`): every screen that draws a frequency
//! response draws it here, painted in one fixed order (context first, the answer last)
//! on one log-frequency axis.
//!
//! One response panel (spread, Before, Target, After) with the Correction lane under
//! it on the same x mapping, direct labels at the line ends on a wide card, a key row
//! on a narrow one, and a hover/keyboard readout. The painted shapes are built once per
//! change of data, size or theme and replayed each frame.

use crate::plot::PlotPoint;
use crate::theme::{Tokens, heading_style};
use egui::text::{LayoutJob, TextFormat};
use egui::{
    Align2, Color32, CornerRadius, FontFamily, FontId, Frame, Id, Margin, Mesh, Pos2, Rect,
    Response, RichText, Sense, Shape, Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};
use std::sync::Arc;

/// A curve the chart can show, declared in painting order: context first, the answer
/// last (docs/charts.md §3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Line {
    /// Measure only: the latest sweep.
    Latest,
    /// What the speaker does now.
    Before,
    /// The house curve exactly as defined.
    Target,
    /// Re-measured through the correction.
    Verified,
    /// Predicted with the correction: the hero, drawn from the low end up.
    After,
}

impl Line {
    /// Its name in [`painted`], and in a chart's own key row.
    const fn names(self) -> (&'static str, &'static str) {
        match self {
            Self::Latest => ("LatestSweep", "Latest sweep"),
            Self::Before => ("Before", "Before"),
            Self::Target => ("Target", "Target"),
            Self::Verified => ("Verified", "Measured"),
            Self::After => ("After", "After"),
        }
    }
}

/// A line's stroke and whether it is dashed (docs/charts.md §5).
fn line_stroke(tokens: &Tokens, line: Line) -> (Stroke, bool) {
    let (w, c) = match line {
        Line::Latest => (1.0, tokens.data_measured.gamma_multiply(0.6)),
        Line::Before => (1.6, tokens.data_measured),
        Line::Target => (1.6, tokens.data_target),
        Line::After => (2.6, tokens.accent_text),
        Line::Verified => (2.6, tokens.data_verified),
    };
    (Stroke::new(w, c), line == Line::Target)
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
#[derive(Clone, Copy, Debug, PartialEq)]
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
    /// Where the speaker plays, Hz: its lowest and highest edge.
    pub plays: (f64, f64),
}

/// One frequency chart. Everything but the id and `f_lo` is optional.
#[derive(Debug, Default, PartialEq)]
pub struct FrequencyChart<'a> {
    /// Unique per chart; also the key of [`painted`].
    pub id: &'a str,
    /// Measure's small form: three ticks, no lane, band words or labels.
    pub mini: bool,
    /// The sweep's lower edge: nothing is drawn below it.
    pub f_lo: f64,
    /// Below this the correction may not boost (the speaker's low end), Hz.
    pub low_end: Option<f64>,
    /// Where the speaker plays (lowest, highest), Hz: lit, the rest dimmed as filtered
    /// out and not counted, both edges marked and named. After starts at its low edge.
    pub plays: Option<(f64, f64)>,
    /// Numbered pins (Hz), 1 up: one per note under the chart, in the notes' order.
    pub pins: &'a [f64],
    /// The most lift each band proved it takes (log10 Hz, dB): a dotted line in the
    /// Correction lane, with a dot where the correction presses against it.
    pub proven: &'a [PlotPoint],
    /// Above this ("Correct up to") only broad changes, Hz.
    pub broad_above: Option<f64>,
    /// Ranges (Hz) too quiet to measure: hatched, and no line is drawn there (their
    /// points are `NaN`).
    pub quiet: &'a [(f64, f64)],
    /// Per-spot lowest and highest curve.
    pub spread: Option<(&'a [PlotPoint], &'a [PlotPoint])>,
    /// The curves, in any order: [`Line`] decides what paints over what.
    pub lines: Vec<(Line, &'a [PlotPoint])>,
    /// The correction's filters (no preamp or trim): the Correction lane.
    pub correction: Option<&'a [PlotPoint]>,
    pub header: Option<Header<'a>>,
}

/// The chart's mapping from Hz and dB to points.
#[derive(Clone, Copy, Debug)]
pub struct Geom {
    pub plot: Rect,
    lane: Option<Rect>,
    x: (f64, f64),
    y: (f64, f64),
    /// The lane's scale: ±`lane_db`.
    lane_db: f64,
}

impl Geom {
    #[must_use]
    pub fn x_of(&self, hz: f64) -> f32 {
        self.x_log(hz.log10())
    }
    fn x_log(&self, x: f64) -> f32 {
        let t = ((x - self.x.0) / (self.x.1 - self.x.0)).clamp(0.0, 1.0);
        self.plot.left() + t as f32 * self.plot.width()
    }
    fn log_at(&self, px: f32) -> f64 {
        self.x.0 + f64::from((px - self.plot.left()) / self.plot.width()) * (self.x.1 - self.x.0)
    }
    fn y_of(&self, db: f64) -> f32 {
        let t = (db - self.y.0) / (self.y.1 - self.y.0);
        self.plot.bottom() - t as f32 * self.plot.height()
    }
    fn lane_y(&self, lane: Rect, db: f64) -> f32 {
        lane.center().y - (db / self.lane_db) as f32 * lane.height() / 2.0
    }
    fn translate(mut self, by: Vec2) -> Self {
        self.plot = self.plot.translate(by);
        self.lane = self.lane.map(|r| r.translate(by));
        self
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
/// The row over the plot that names the played range's edges.
const EDGE_H: f32 = 18.0;

struct Dims {
    wide: bool,
    direct: bool,
    response: f32,
    lane: f32,
}

fn dims(width: f32) -> Dims {
    let wide = width >= WIDE_MIN;
    let (response, lane) = if wide { (236.0, 78.0) } else { (200.0, 64.0) };
    Dims {
        wide,
        direct: width - LEFT_W - LABEL_GUTTER >= 480.0,
        response,
        lane,
    }
}

fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semibold".into()))
}

/// [`FrequencyChart::input_hash`] of what the chart with `id` last showed (tests: two
/// screens that show the same input give the same number).
#[must_use]
pub fn shown_input(ctx: &egui::Context, id: &str) -> Option<u64> {
    ctx.data(|d| d.get_temp(Id::unique(("chart_input", id))))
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

/// A played range's edge: `249 Hz`, `13.7 kHz`, `2 kHz`.
#[must_use]
pub fn hz_edge(f: f64) -> String {
    if f < 1_000.0 {
        return format!("{f:.0} Hz");
    }
    let k = format!("{:.1}", f / 1_000.0);
    format!("{} kHz", k.strip_suffix(".0").unwrap_or(&k))
}

/// Words the chart with `id` drew last time it was built (tests).
#[must_use]
pub fn drawn_words(ctx: &egui::Context, id: &str) -> Vec<String> {
    ctx.data(|d| d.get_temp(Id::unique(("chart_words", id))))
        .unwrap_or_default()
}

/// The Correction lane's label rects (chart-relative) last built (tests).
#[must_use]
pub fn lane_label_rects(ctx: &egui::Context, id: &str) -> Vec<(String, Rect)> {
    ctx.data(|d| d.get_temp(Id::unique(("chart_lane", id))))
        .unwrap_or_default()
}

/// Frequency to two significant figures: `450 Hz`, `4.1 kHz`, `10 kHz`.
fn hz_short(f: f64) -> String {
    let mag = 10f64.powf(f.log10().floor() - 1.0);
    match (f / mag).round() * mag {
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

/// How far a speaker is from its target, in the words every screen uses (Review's
/// header, Measure's, the summary and the session list): `3.9 dB from your target ·
/// was 5.6`. `after` and `before` are [`crate::review::SpeakerReviewPlot`]'s
/// `miss_after_db` and `miss_before_db` (or their RMS over the speakers, for a session).
#[must_use]
pub fn miss_words(before: f64, after: f64) -> String {
    format!("{after:.1} dB from your target · was {before:.1}")
}

/// The y range: every drawn value, padded 2 dB, rounded out to 5 dB, at least 20 dB.
fn y_range(lo: f64, hi: f64) -> (f64, f64) {
    if !lo.is_finite() || !hi.is_finite() {
        return (-15.0, 5.0);
    }
    let mut a = ((lo - 2.0) / 5.0).floor() * 5.0;
    let mut b = ((hi + 2.0) / 5.0).ceil() * 5.0;
    while b - a < 20.0 {
        if hi - a > b - lo { b += 5.0 } else { a -= 5.0 }
    }
    (a, b)
}

/// The index of the point of `pts` nearest `x` (log10 Hz).
fn nearest(pts: &[PlotPoint], x: f64) -> Option<usize> {
    let i = pts.partition_point(|p| p.x < x);
    [i.checked_sub(1), (i < pts.len()).then_some(i)]
        .into_iter()
        .flatten()
        .min_by(|&a, &b| (pts[a].x - x).abs().total_cmp(&(pts[b].x - x).abs()))
}

fn at(pts: &[PlotPoint], x: f64) -> Option<f64> {
    nearest(pts, x).map(|i| pts[i].y).filter(|y| y.is_finite())
}

/// The ranges (Hz, first to last point) where `pts` is `NaN`: too quiet to measure.
#[must_use]
pub fn quiet_ranges(pts: &[PlotPoint]) -> Vec<(f64, f64)> {
    let mut out: Vec<(f64, f64)> = Vec::new();
    let mut open: Option<(f64, f64)> = None;
    for q in pts {
        let hz = 10f64.powf(q.x);
        if q.y.is_nan() {
            open = Some(open.map_or((hz, hz), |(a, _)| (a, hz)));
        } else if let Some(r) = open.take() {
            out.push(r);
        }
    }
    out.extend(open);
    out
}

/// The finite stretches of a polyline: a `NaN` point (too quiet to measure) breaks it.
fn runs(pts: &[Pos2]) -> Vec<Vec<Pos2>> {
    pts.split(|q| !q.y.is_finite())
        .filter(|r| r.len() > 1)
        .map(<[Pos2]>::to_vec)
        .collect()
}

/// Filled band between two polylines with the same x positions.
fn band(upper: &[Pos2], lower: &[Pos2], color: Color32) -> Shape {
    let mut m = Mesh::default();
    let mut open = false;
    for (u, l) in upper.iter().zip(lower) {
        // Too quiet to measure: the band breaks there.
        if !(u.y.is_finite() && l.y.is_finite()) {
            open = false;
            continue;
        }
        let i = m.vertices.len() as u32;
        let joined = std::mem::replace(&mut open, true);
        m.colored_vertex(*u, color);
        m.colored_vertex(*l, color);
        if i >= 2 && joined {
            m.add_triangle(i - 2, i - 1, i);
            m.add_triangle(i - 1, i, i + 1);
        }
    }
    Shape::mesh(m)
}

/// Laid-out text kept across rebuilds (egui's own cache drops what a frame did not
/// use): a new solve lays out only its new numbers.
type Texts = std::collections::HashMap<u64, Arc<egui::Galley>>;

/// Shapes recorded once (relative to the chart's top-left), each with its clip.
struct Rec<'a> {
    p: &'a egui::Painter,
    clip: Option<Rect>,
    out: Vec<(Option<Rect>, Shape)>,
    texts: &'a mut Texts,
    words: Vec<String>,
    lane: Vec<(String, Rect)>,
}

impl Rec<'_> {
    fn add(&mut self, s: impl Into<Shape>) {
        self.out.push((self.clip, s.into()));
    }
    fn seg(&mut self, a: Pos2, b: Pos2, s: Stroke) {
        self.add(Shape::line_segment([a, b], s));
    }
    fn text(&mut self, at: Pos2, anchor: Align2, text: &str, font: FontId, c: Color32) -> Rect {
        use std::hash::{Hash, Hasher};
        let mut h = std::hash::DefaultHasher::new();
        (text, &font, c, self.p.pixels_per_point().to_bits()).hash(&mut h);
        let p = self.p;
        let g = self
            .texts
            .entry(h.finish())
            .or_insert_with(|| p.layout_no_wrap(text.to_string(), font, c));
        let r = anchor.anchor_size(at, g.size());
        let g = Arc::clone(g);
        self.words.push(text.to_string());
        self.add(Shape::galley(r.min, g, c));
        r
    }
    /// The size `text` takes in `font`, without drawing it.
    fn size(&self, text: &str, font: FontId) -> Vec2 {
        self.p
            .layout_no_wrap(text.to_string(), font, Color32::WHITE)
            .size()
    }
}

/// What a frame replays: the shapes and the mapping, for one data/size/theme key.
struct Built {
    key: u64,
    shapes: Vec<(Option<Rect>, Shape)>,
    names: Vec<&'static str>,
    words: Vec<String>,
    lane: Vec<(String, Rect)>,
    geom: Geom,
}

impl FrequencyChart<'_> {
    /// The part of a line that is drawn: from `f_lo` up, and After from the low end.
    fn drawn<'p>(&self, line: Line, pts: &'p [PlotPoint]) -> &'p [PlotPoint] {
        let lo = if line == Line::After {
            self.low().max(self.f_lo)
        } else {
            self.f_lo
        };
        &pts[pts.partition_point(|p| p.x < lo.log10() - 1e-9)..]
    }

    /// Where the correction starts: the low end, else the played range's low edge.
    fn low(&self) -> f64 {
        self.low_end.or(self.plays.map(|p| p.0)).unwrap_or(0.0)
    }

    /// The edge row's height: only a full chart with a played range has one.
    fn edge_h(&self) -> f32 {
        if self.plays.is_some() && !self.mini {
            EDGE_H
        } else {
            0.0
        }
    }

    fn line(&self, line: Line) -> Option<&[PlotPoint]> {
        self.lines.iter().find(|l| l.0 == line).map(|l| l.1)
    }

    /// Height of the whole chart at `width` (Review): depends on the width alone.
    #[must_use]
    pub fn height(&self, width: f32) -> f32 {
        let d = dims(width);
        let key = if d.direct { 0.0 } else { KEY_H };
        let lane = self.correction.map_or(0.0, |_| LANE_GAP + d.lane);
        key + self.edge_h() + d.response + lane + TICKS_H + BANDS_H
    }

    /// Review: the header, the key row (narrow), then the chart.
    pub fn show(&self, ui: &mut Ui, tokens: &Tokens) -> Response {
        let input = self.input_hash();
        ui.ctx()
            .data_mut(|d| d.insert_temp(Id::unique(("chart_input", self.id)), input));
        let width = ui.available_width();
        let d = dims(width);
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

    /// The key row: swatch and name per line, from the plot's left edge; when that
    /// would run past the card it starts at the card's edge with tighter gaps, so every
    /// name stays whole at phone width.
    fn key_row(&self, ui: &mut Ui, tokens: &Tokens) {
        let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), KEY_H), Sense::hover());
        let p = ui.painter();
        let font = FontId::proportional(12.0);
        let names: Vec<_> = self
            .lines
            .iter()
            .map(|&(line, _)| {
                let g = p.layout_no_wrap(line.names().1.to_string(), font.clone(), tokens.text);
                (line, g)
            })
            .collect();
        let need = |gap: f32| -> f32 {
            names
                .iter()
                .map(|(_, g)| 18.0 + 6.0 + g.size().x + gap)
                .sum::<f32>()
                - gap
        };
        let (mut x, gap) = if LEFT_W + need(16.0) <= row.width() {
            (row.left() + LEFT_W, 16.0)
        } else {
            (row.left(), 10.0)
        };
        for (line, g) in names {
            let sw = Rect::from_min_size(pos2(x, row.center().y - 5.0), vec2(18.0, 10.0));
            swatch(p, sw, tokens, line);
            let at = pos2(sw.right() + 6.0, row.center().y - g.size().y / 2.0);
            x = at.x + g.size().x + gap;
            p.galley(at, g, tokens.text);
        }
    }

    /// Every field but the id, hashed bit for bit (header words and numbers included):
    /// the chart's whole input, whatever screen shows it.
    #[must_use]
    pub fn input_hash(&self) -> u64 {
        fn words(tag: u64, p: &[PlotPoint]) -> impl Iterator<Item = u64> + '_ {
            [tag, p.len() as u64]
                .into_iter()
                .chain(p.iter().flat_map(|q| [q.x.to_bits(), q.y.to_bits()]))
        }
        fn opt(v: Option<f64>) -> [u64; 2] {
            [u64::from(v.is_some()), v.unwrap_or(0.0).to_bits()]
        }
        fn text(s: &str) -> impl Iterator<Item = u64> + '_ {
            [s.len() as u64].into_iter().chain(s.bytes().map(u64::from))
        }
        let spread = self.spread.into_iter().flat_map(|s| [(5, s.0), (6, s.1)]);
        let curves = (self.lines.iter().map(|&(l, p)| (l as u64, p)))
            .chain(spread)
            .chain(self.correction.map(|c| (7, c)))
            .flat_map(|(tag, p)| words(tag, p));
        let plays = self
            .plays
            .map_or([0, 0, 0], |(a, b)| [1, a.to_bits(), b.to_bits()]);
        let scalars = [
            [u64::from(self.mini), self.f_lo.to_bits()],
            opt(self.low_end),
            opt(self.broad_above),
        ];
        let marks = (plays.into_iter())
            .chain([self.pins.len() as u64])
            .chain(self.pins.iter().map(|f| f.to_bits()))
            .chain(words(8, self.proven));
        let quiet = [self.quiet.len() as u64].into_iter().chain(
            self.quiet
                .iter()
                .flat_map(|&(a, b)| [a.to_bits(), b.to_bits()]),
        );
        let header = self.header.iter().flat_map(|h| {
            let nums = [
                h.before_db,
                h.after_db,
                h.range.0,
                h.range.1,
                h.cut.0,
                h.cut.1,
            ]
            .map(f64::to_bits);
            let lift = h
                .lift
                .map_or([0, 0, 0], |(db, hz)| [1, db.to_bits(), hz.to_bits()]);
            text(h.title)
                .chain(text(h.curve))
                .chain(nums)
                .chain(lift)
                .chain([h.plays.0.to_bits(), h.plays.1.to_bits()])
        });
        curves
            .chain(scalars.into_iter().flatten())
            .chain(marks)
            .chain(quiet)
            .chain([u64::from(self.header.is_some())])
            .chain(header)
            .fold(0, |h: u64, v| {
                (h.rotate_left(5) ^ v).wrapping_mul(0x517c_c1b7_2722_0a95)
            })
    }

    /// Everything the built shapes depend on, hashed (Fx-style: a few ns per value).
    fn key(&self, tokens: &Tokens, size: Vec2, ppp: f32) -> u64 {
        fn words(tag: u64, p: &[PlotPoint]) -> impl Iterator<Item = u64> {
            [tag, p.len() as u64]
                .into_iter()
                .chain(p.iter().flat_map(|q| [q.x.to_bits(), q.y.to_bits()]))
        }
        let spread = self.spread.into_iter().flat_map(|s| [(5, s.0), (6, s.1)]);
        let curves = (self.lines.iter().map(|&(l, p)| (l as u64, p)))
            .chain(spread)
            .chain(self.correction.map(|c| (7, c)))
            .chain([(8, self.proven)])
            .flat_map(|(tag, p)| words(tag, p));
        let (pa, pb) = self.plays.unwrap_or((0.0, 0.0));
        let scalars = [
            f64::from(size.x),
            f64::from(size.y),
            f64::from(ppp),
            self.f_lo,
            self.low_end.unwrap_or(0.0),
            self.broad_above.unwrap_or(0.0),
            pa,
            pb,
        ];
        let pins = self.pins.iter().map(|f| f.to_bits());
        let quiet = self
            .quiet
            .iter()
            .flat_map(|&(a, b)| [a.to_bits(), b.to_bits()]);
        let flags = u64::from(tokens.dark_mode) << 1 | u64::from(self.mini);
        let curve = self.header.map_or("", |h| h.curve);
        curves
            .chain(scalars.map(f64::to_bits))
            .chain(pins)
            .chain(quiet)
            .chain(curve.bytes().map(u64::from))
            .chain([flags])
            .fold(0, |h: u64, v| {
                (h.rotate_left(5) ^ v).wrapping_mul(0x517c_c1b7_2722_0a95)
            })
    }

    /// Paint the chart into `rect` (axes included) and handle hover and keys.
    pub fn paint_in(&self, ui: &Ui, tokens: &Tokens, rect: Rect) -> (Geom, Response) {
        let ctx = ui.ctx();
        let resp = ui.interact(rect, Id::unique(("chart", self.id)), Sense::click());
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
        let g = built.geom.translate(delta);
        let mut names = built.names.clone();
        ctx.data_mut(|d| {
            d.insert_temp(Id::unique(("chart_words", self.id)), built.words.clone());
            d.insert_temp(Id::unique(("chart_lane", self.id)), built.lane.clone());
        });
        resp.widget_info(|| {
            let curves: Vec<&str> = self.lines.iter().map(|l| l.0.names().1).collect();
            let mut label = format!("Frequency chart: {}", curves.join(", "));
            if let Some((lo, hi)) = self.plays {
                let (lo, hi) = (hz_edge(lo), hz_edge(hi));
                label += &format!("; lowest it plays · {lo}; highest it plays · {hi}");
            }
            egui::WidgetInfo::labeled(egui::Role::Image, true, label)
        });
        if let Some(x) = self.crosshair(ui, &resp, &g) {
            names.push("Hover");
            let pinned = self.mini || !dims(rect.width()).wide;
            self.paint_hover(p, tokens, &g, x, pinned);
        }
        ctx.data_mut(|d| d.insert_temp(Id::unique(("chart_painted", self.id)), names));
        (g, resp)
    }

    /// The mapping for a chart of `size` at the origin: panels, and a y range over
    /// everything drawn.
    fn geom(&self, size: Vec2) -> Geom {
        let d = dims(size.x);
        let lane_h = match self.correction {
            Some(_) if !self.mini => LANE_GAP + d.lane,
            _ => 0.0,
        };
        let (left, right, bottom) = match (self.mini, d.direct) {
            (true, _) => (30.0, 6.0, 14.0),
            (false, direct) => (
                LEFT_W,
                if direct { LABEL_GUTTER } else { 8.0 },
                TICKS_H + BANDS_H + lane_h,
            ),
        };
        let top = self.edge_h();
        let plot = Rect::from_min_max(pos2(left, top), (size - vec2(right, bottom)).to_pos2());
        let lane = (lane_h > 0.0).then(|| {
            let at = pos2(left, plot.bottom() + LANE_GAP);
            Rect::from_min_size(at, vec2(plot.width(), d.lane))
        });
        let spread = self
            .spread
            .into_iter()
            .flat_map(|s| [(Line::Before, s.0), (Line::Before, s.1)]);
        let (lo, hi) = (self.lines.iter().copied().chain(spread))
            .flat_map(|(l, p)| self.drawn(l, p))
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), q| {
                (lo.min(q.y), hi.max(q.y))
            });
        // Lane scale: ±M, M = max(6, ⌈max |correction| / 3⌉·3).
        let big = self
            .drawn(Line::Before, self.correction.unwrap_or(&[]))
            .iter()
            .fold(0.0f64, |a, p| a.max(p.y.abs()));
        Geom {
            plot,
            lane,
            x: (self.f_lo.log10(), X_HI.log10()),
            y: y_range(lo, hi),
            lane_db: ((big / 3.0).ceil() * 3.0).max(6.0),
        }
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
        let g = self.geom(size);
        let mut r = Rec {
            p: painter,
            clip: None,
            out: Vec::new(),
            texts,
            words: Vec::new(),
            lane: Vec::new(),
        };
        let mut names = Vec::with_capacity(10);
        if g.plot.width() >= 10.0 && g.plot.height() >= 10.0 {
            self.regions(&mut r, tokens, &g, &mut names);
            names.push("Grid");
            r.clip = None;
            self.grid(&mut r, tokens, &g);
            if let Some(lane) = g.lane {
                names.push("Lane");
                self.lane(&mut r, tokens, &g, lane);
                if !self.proven.is_empty() {
                    names.push("ProvenLift");
                }
            }
            let target = self.curves(&mut r, tokens, &g, &mut names);
            self.range(&mut r, tokens, &g, &target, &mut names);
            if !self.mini {
                names.push("Labels");
                r.clip = None;
                self.labels(&mut r, tokens, &g, dims(size.x).direct);
            }
        }
        Built {
            key,
            shapes: r.out,
            names,
            words: r.words,
            lane: r.lane,
            geom: g,
        }
    }

    /// The context under everything: broad-only shade, the can't-lift hatch, then the
    /// too-quiet hatch (crossed the other way).
    fn regions(&self, r: &mut Rec<'_>, tokens: &Tokens, g: &Geom, names: &mut Vec<&'static str>) {
        let panels = || std::iter::once(g.plot).chain(g.lane);
        self.regions_quiet(r, tokens, g, names);
        if let Some(above) = self.broad_above {
            names.push("BroadOnly");
            for p in panels() {
                let reg = Rect::from_min_max(pos2(g.x_of(above), p.top()), p.max);
                r.add(Shape::rect_filled(reg, 0.0, tokens.data_region));
            }
        }
        if let Some(below) = self.low_end {
            names.push("CantLift");
            for p in panels() {
                let reg = Rect::from_min_max(p.min, pos2(g.x_of(below), p.bottom()));
                r.clip = Some(reg);
                r.add(Shape::rect_filled(reg, 0.0, tokens.data_region));
                let mut x = reg.left() - reg.height();
                while x < reg.right() {
                    let to = pos2(x + reg.height(), reg.top());
                    r.seg(
                        pos2(x, reg.bottom()),
                        to,
                        Stroke::new(2.5, tokens.data_hatch),
                    );
                    x += 7.0 * std::f32::consts::SQRT_2;
                }
            }
        }
    }

    /// The ranges too quiet to measure: shaded and hatched against the can't-lift
    /// direction, in the response panel only (the lane shows the correction, which is
    /// zero there).
    fn regions_quiet(
        &self,
        r: &mut Rec<'_>,
        tokens: &Tokens,
        g: &Geom,
        names: &mut Vec<&'static str>,
    ) {
        if self.quiet.is_empty() {
            return;
        }
        names.push("TooQuiet");
        let p = g.plot;
        for &(a, b) in self.quiet {
            // Half a grid step either side, so a single quiet point still shows.
            let step = 2f64.powf(1.0 / 96.0);
            let (xa, xb) = (
                g.x_of(a / step).max(p.left()),
                g.x_of(b * step).min(p.right()),
            );
            if xb <= xa {
                continue;
            }
            let reg = Rect::from_min_max(pos2(xa, p.top()), pos2(xb, p.bottom()));
            r.clip = Some(reg);
            r.add(Shape::rect_filled(reg, 0.0, tokens.data_region));
            let mut x = reg.left();
            while x < reg.right() + reg.height() {
                r.seg(
                    pos2(x, reg.bottom()),
                    pos2(x - reg.height(), reg.top()),
                    Stroke::new(1.5, tokens.data_hatch),
                );
                x += 5.0 * std::f32::consts::SQRT_2;
            }
        }
        r.clip = None;
    }

    /// The spread band, then every line in [`Line`] order, After over a casing. Returns
    /// the house curve's dashes, so the played range's dimming can leave it whole.
    fn curves(
        &self,
        r: &mut Rec<'_>,
        tokens: &Tokens,
        g: &Geom,
        names: &mut Vec<&'static str>,
    ) -> Vec<Shape> {
        let mut target = Vec::new();
        let to = |line, s: &[PlotPoint]| -> Vec<Pos2> {
            let drawn = self.drawn(line, s).iter();
            drawn.map(|q| pos2(g.x_log(q.x), g.y_of(q.y))).collect()
        };
        r.clip = Some(g.plot);
        if let Some((min, max)) = self.spread {
            names.push("Spread");
            let (max, min) = (to(Line::Before, max), to(Line::Before, min));
            r.add(band(&max, &min, tokens.data_spread));
        }
        let mut order = self.lines.clone();
        order.sort_by_key(|l| l.0);
        for (line, pts) in order {
            names.push(line.names().0);
            let (mut stroke, dashed) = line_stroke(tokens, line);
            if line == Line::Verified {
                stroke.width = 1.6;
            }
            for mut pts in runs(&to(line, pts)) {
                if dashed {
                    // One dash shape per path segment: points ≥ 4 px apart, so a dash
                    // is never cut into specks.
                    let last = pts.last().copied();
                    pts.dedup_by(|b, a| b.x - a.x < 4.0);
                    pts.extend(last.filter(|l| pts.last() != Some(l)));
                    for s in Shape::dashed_line(&pts, stroke, 7.0, 4.0) {
                        if line == Line::Target {
                            target.push(s.clone());
                        }
                        r.add(s);
                    }
                } else {
                    pts.dedup();
                    if line == Line::After {
                        let casing = Stroke::new(5.6, tokens.surface_card);
                        r.add(Shape::line(pts.clone(), casing));
                    }
                    r.add(Shape::line(pts, stroke));
                }
            }
        }
        target
    }

    /// The played range over the curves: outside it dimmed (filtered out, not counted)
    /// with the house curve left whole, both edges marked through both panels, and the
    /// numbered pins on the bands held short.
    fn range(
        &self,
        r: &mut Rec<'_>,
        tokens: &Tokens,
        g: &Geom,
        target: &[Shape],
        names: &mut Vec<&'static str>,
    ) {
        let Some((lo, hi)) = self.plays.filter(|_| !self.mini) else {
            return;
        };
        names.push("Range");
        let plot = g.plot;
        let (xa, xb) = (g.x_of(lo), g.x_of(hi));
        let dim = tokens.surface_card.gamma_multiply(0.72);
        let mut outside = Vec::new();
        for p in std::iter::once(plot).chain(g.lane) {
            if xa > p.left() + 0.5 {
                outside.push(Rect::from_min_max(p.min, pos2(xa, p.bottom())));
            }
            if xb < p.right() - 0.5 {
                outside.push(Rect::from_min_max(pos2(xb, p.top()), p.max));
            }
        }
        r.clip = None;
        for o in &outside {
            r.add(Shape::rect_filled(*o, 0.0, dim));
        }
        for o in outside.iter().filter(|o| o.bottom() <= plot.bottom() + 0.5) {
            r.clip = Some(*o);
            for s in target {
                r.add(s.clone());
            }
        }
        r.clip = None;
        let bottom = g.lane.map_or(plot.bottom(), |l| l.bottom());
        let edge = Stroke::new(1.2, tokens.accent_text.gamma_multiply(0.75));
        for x in [xa, xb] {
            r.seg(pos2(x, plot.top() - EDGE_H + 4.0), pos2(x, bottom), edge);
        }
        if self.pins.is_empty() {
            return;
        }
        names.push("Pins");
        let ink = Stroke::new(1.2, tokens.text);
        let after = self.line(Line::After).map(|a| self.drawn(Line::After, a));
        // A pin's head never overlaps the one before it: it steps right, on a leader.
        let mut last_head = f32::NEG_INFINITY;
        for (i, &hz) in self.pins.iter().enumerate() {
            let x = g.x_of(hz);
            let lx = hz.log10();
            let a = after
                .filter(|a| a.first().is_some_and(|q| q.x <= lx + 1e-9))
                .and_then(|a| at(a, lx));
            let t = self.line(Line::Target).and_then(|t| at(t, lx)).or(a);
            let y = |db: f64| g.y_of(db).clamp(plot.top() + 18.0, plot.bottom() - 2.0);
            let yt = t.map_or(plot.top() + 18.0, y);
            if let Some(ya) = a.map(y) {
                r.seg(pos2(x, yt), pos2(x, ya), ink);
            }
            r.seg(pos2(x - 3.0, yt), pos2(x + 3.0, yt), ink);
            let c = pos2(x.max(last_head + 16.0), yt - 11.0);
            last_head = c.x;
            if c.x > x + 0.5 {
                r.seg(pos2(x, yt), c, ink);
            }
            r.add(Shape::circle_filled(c, 7.0, tokens.text));
            let n = (i + 1).to_string();
            r.text(
                c,
                Align2::CENTER_CENTER,
                &n,
                semibold(9.5),
                tokens.surface_card,
            );
        }
    }

    fn lane(&self, r: &mut Rec<'_>, tokens: &Tokens, g: &Geom, lane: Rect) {
        let pts: Vec<Pos2> = self
            .drawn(Line::Before, self.correction.unwrap_or(&[]))
            .iter()
            .map(|q| pos2(g.x_log(q.x), g.lane_y(lane, q.y)))
            .collect();
        let zero: Vec<Pos2> = pts.iter().map(|q| pos2(q.x, lane.center().y)).collect();
        r.clip = Some(lane);
        r.add(band(&pts, &zero, tokens.data_lane));
        r.add(Shape::line(pts, Stroke::new(1.6, tokens.accent_text)));
        if !self.proven.is_empty() {
            // Over the lane's top it runs along the top: more than the lane shows.
            let y = |db: f64| g.lane_y(lane, db).max(lane.top() + 1.0);
            let line: Vec<Pos2> = self
                .proven
                .iter()
                .map(|q| pos2(g.x_log(q.x), y(q.y)))
                .collect();
            let stroke = Stroke::new(1.2, tokens.text.gamma_multiply(0.7));
            r.add(Shape::dashed_line(&line, stroke, 2.0, 2.0));
            let ring = Stroke::new(1.5, tokens.surface_card);
            let corr = self.correction.unwrap_or(&[]);
            for q in self.proven.iter().filter(|q| q.y > 0.0) {
                if let Some(c) = at(corr, q.x).filter(|c| *c >= q.y - 0.25) {
                    let at = pos2(g.x_log(q.x), y(c));
                    r.add(egui::epaint::CircleShape {
                        center: at,
                        radius: 3.0,
                        fill: tokens.accent_text,
                        stroke: ring,
                    });
                }
            }
        }
        r.clip = None;
    }

    /// Grid lines, tick and dB labels, and the band words under the ticks.
    fn grid(&self, r: &mut Rec<'_>, tokens: &Tokens, g: &Geom) {
        let grid = Stroke::new(1.0, tokens.data_grid);
        let font = FontId::monospace(if self.mini { 10.0 } else { 11.0 });
        let muted = tokens.text_muted;
        let (plot, lane) = (g.plot, g.lane);
        let all = [20.0, 50.0, 100.0, 200.0, 500.0, 1e3, 2e3, 5e3, 1e4, 2e4_f64];
        let ticks: &[f64] = match plot.width() {
            w if self.mini || w < 300.0 => &[100.0, 1e3, 1e4],
            w if w < 520.0 => &all[2..9],
            _ => &all,
        };
        let bottom = lane.map_or(plot.bottom(), |l| l.bottom());
        for &f in ticks.iter().filter(|&&f| f >= self.f_lo - 1e-6) {
            let x = g.x_of(f);
            for p in std::iter::once(plot).chain(lane) {
                r.seg(pos2(x, p.top()), pos2(x, p.bottom()), grid);
            }
            let at = pos2(x, bottom + 3.0);
            r.text(at, Align2::CENTER_TOP, &tick_label(f), font.clone(), muted);
        }
        // A horizontal line at `yy`, and its dB number left of it.
        let mut level = |p: Rect, yy: f32, stroke: Stroke, db: Option<f64>| {
            r.seg(pos2(p.left(), yy), pos2(p.right(), yy), stroke);
            if let Some(db) = db {
                let at = pos2(p.left() - 6.0, yy);
                r.text(
                    at,
                    Align2::RIGHT_CENTER,
                    &signed(db, 0),
                    font.clone(),
                    muted,
                );
            }
        };
        // Grid step: the smallest of 3/5/10 dB leaving ≥ 24 px between labels.
        let (y0, y1) = g.y;
        let px_db = plot.height() / (y1 - y0) as f32;
        let step = [3.0, 5.0, 10.0]
            .into_iter()
            .find(|s| *s as f32 * px_db >= 24.0)
            .unwrap_or(20.0);
        let mut db = (y0 / step).ceil() * step;
        while db <= y1 + 1e-9 {
            let yy = g.y_of(db);
            let room = yy - plot.top() >= 6.0 && plot.bottom() - yy >= 6.0;
            level(plot, yy, grid, room.then_some(db));
            db += step;
        }
        if let Some(l) = lane {
            let zero = Stroke::new(1.0, tokens.border);
            for v in [g.lane_db / 2.0, 0.0, -g.lane_db / 2.0] {
                level(
                    l,
                    g.lane_y(l, v),
                    if v == 0.0 { zero } else { grid },
                    Some(v),
                );
            }
        }
        if self.mini {
            return;
        }
        // Band words under the ticks, each over a bar spanning its range.
        let top = bottom + TICKS_H + 2.0;
        let bands = [
            (self.f_lo, 250.0, "bass"),
            (250.0, 4e3, "mids"),
            (4e3, X_HI, "treble"),
        ];
        for (lo, hi, word) in bands {
            let (a, b) = (g.x_of(lo) + 2.0, g.x_of(hi) - 2.0);
            if b - a >= 20.0 {
                r.seg(pos2(a, top), pos2(b, top), Stroke::new(2.0, tokens.border));
                let at = pos2((a + b) / 2.0, top + 4.0);
                r.text(
                    at,
                    Align2::CENTER_TOP,
                    word,
                    FontId::proportional(11.0),
                    muted,
                );
            }
        }
    }

    /// Region words, the lane's words and extremes, and the labels at the line ends.
    fn labels(&self, r: &mut Rec<'_>, tokens: &Tokens, g: &Geom, direct: bool) {
        let small = FontId::proportional(11.0);
        let muted = tokens.text_muted;
        let plot = g.plot;
        // The widest quiet range is named in place (others are the same hatch).
        if let Some(&(a, b)) = self
            .quiet
            .iter()
            .max_by(|x, y| (x.1 / x.0).total_cmp(&(y.1 / y.0)))
        {
            let (xa, xb) = (g.x_of(a).max(plot.left()), g.x_of(b).min(plot.right()));
            let words = match xb - xa {
                w if w >= 120.0 => "Too quiet to measure",
                w if w >= 64.0 => "Too quiet\nto measure",
                w if w >= 40.0 => "Too\nquiet",
                _ => "",
            };
            if !words.is_empty() {
                let at = pos2(xa + 6.0, plot.bottom() - 5.0);
                r.text(at, Align2::LEFT_BOTTOM, words, small.clone(), muted);
            }
        }
        if let Some(below) = self.low_end {
            let words = match g.x_of(below) - plot.left() {
                w if w >= 150.0 => {
                    let f = hz_short(below);
                    format!("Can't be lifted below {f}\nspeaker too weak here")
                }
                w if w >= 70.0 => "Can't lift".to_string(),
                _ => String::new(),
            };
            let at = plot.left_top() + vec2(6.0, 5.0);
            r.text(at, Align2::LEFT_TOP, &words, small.clone(), muted);
        }
        if let Some(above) = self.broad_above {
            let words = match plot.right() - g.x_of(above) {
                w if w >= 110.0 => {
                    let f = tick_label((above / 100.0).round() * 100.0);
                    format!("Broad only above {f}")
                }
                w if w >= 46.0 => "Broad only".to_string(),
                _ => String::new(),
            };
            let at = plot.right_top() + vec2(-6.0, 5.0);
            r.text(at, Align2::RIGHT_TOP, &words, small.clone(), muted);
        }
        if let (Some(c), Some(lane)) = (self.correction, g.lane) {
            // The largest boost and cut inside the corrected range, labelled in place.
            let top = self.plays.map_or(X_HI, |p| p.1);
            let (lo, hi) = (
                self.low().max(self.f_lo).log10(),
                self.broad_above.unwrap_or(top).log10(),
            );
            let inside = || c.iter().filter(|q| q.x >= lo - 1e-9 && q.x <= hi + 1e-9);
            let boost = inside()
                .max_by(|a, b| a.y.total_cmp(&b.y))
                .filter(|q| q.y >= 0.5);
            let cut = inside()
                .min_by(|a, b| a.y.total_cmp(&b.y))
                .filter(|q| q.y <= -0.5);
            let mut at = lane.left_top() + vec2(6.0, 3.0);
            let mut taken: Vec<Rect> = Vec::new();
            let name = (Align2::LEFT_CENTER, "Correction", tokens.accent_text);
            if direct {
                let right = pos2(lane.right() + 8.0, lane.center().y);
                let rr = r.text(right, name.0, name.1, semibold(13.0), name.2);
                r.lane.push((name.1.to_string(), rr));
            } else {
                let lr = r.text(at, Align2::LEFT_TOP, name.1, semibold(11.0), name.2);
                r.lane.push((name.1.to_string(), lr));
                taken.push(lr);
                at.x = lr.right() + 6.0;
            }
            let br = r.text(at, Align2::LEFT_TOP, "boost ↑", small.clone(), muted);
            r.lane.push(("boost ↑".to_string(), br));
            taken.push(br);
            let at = lane.left_bottom() + vec2(6.0, -3.0);
            let cr = r.text(at, Align2::LEFT_BOTTOM, "cut ↓", small, muted);
            r.lane.push(("cut ↓".to_string(), cr));
            taken.push(cr);
            // The top labels' block: a value label goes below it (or above the
            // bottom label), never on it, however narrow the lane is.
            let top_bottom = taken
                .iter()
                .filter(|t| t.center().y < lane.center().y)
                .map(|t| t.bottom())
                .fold(lane.top(), f32::max);
            let top_right = taken
                .iter()
                .filter(|t| t.center().y < lane.center().y)
                .map(|t| t.right())
                .fold(lane.left(), f32::max);
            let bot_top = taken
                .iter()
                .filter(|t| t.center().y >= lane.center().y)
                .map(|t| t.top())
                .fold(lane.bottom(), f32::min);
            for q in boost.into_iter().chain(cut) {
                let yy = g
                    .lane_y(lane, q.y)
                    .clamp(lane.top() + 7.0, lane.bottom() - 7.0);
                let words = format!("{} dB", signed(q.y, 1));
                let font = FontId::monospace(11.0);
                let sz = r.size(&words, font.clone());
                let px = g.x_log(q.x);
                let ys = [
                    yy,
                    top_bottom + 2.0 + sz.y / 2.0,
                    bot_top - 2.0 - sz.y / 2.0,
                    lane.center().y,
                ];
                let xs = [
                    px + 6.0,
                    top_right + 6.0,
                    lane.left() + 6.0,
                    px - 6.0 - sz.x,
                ];
                let inside = |rc: Rect| {
                    rc.left() >= lane.left() + 1.0
                        && rc.right() <= lane.right() - 1.0
                        && rc.top() >= lane.top() + 1.0
                        && rc.bottom() <= lane.bottom() - 1.0
                };
                let free = |rc: Rect| !taken.iter().any(|t| t.expand(1.0).intersects(rc));
                let mut chosen = None;
                'pick: for &y in &ys {
                    // Keep the whole label in the lane, even at its top/bottom.
                    let y = y.clamp(
                        lane.top() + 1.0 + sz.y / 2.0,
                        lane.bottom() - 1.0 - sz.y / 2.0,
                    );
                    for &x in &xs {
                        let rc = Align2::LEFT_CENTER.anchor_size(pos2(x, y), sz);
                        if inside(rc) && free(rc) {
                            chosen = Some(pos2(x, y));
                            break 'pick;
                        }
                    }
                }
                let at = chosen.unwrap_or_else(|| {
                    // No clear spot: below the top block at the peak, clamped in.
                    let y = (top_bottom + 2.0 + sz.y / 2.0).clamp(
                        lane.top() + 1.0 + sz.y / 2.0,
                        lane.bottom() - 1.0 - sz.y / 2.0,
                    );
                    let x = (px + 6.0)
                        .min(lane.right() - 1.0 - sz.x)
                        .max(lane.left() + 1.0);
                    pos2(x, y)
                });
                let rr = r.text(at, Align2::LEFT_CENTER, &words, font, tokens.text);
                r.lane.push((words, rr));
                taken.push(rr);
            }
        }
        self.edge_labels(r, tokens, g);
        if direct {
            self.end_labels(r, tokens, g);
        }
    }

    /// The played range's edges named over the plot ("lowest it plays · 249 Hz"; just
    /// the numbers when the words would meet), and the dimmed sides named at the bottom.
    fn edge_labels(&self, r: &mut Rec<'_>, tokens: &Tokens, g: &Geom) {
        let Some((lo, hi)) = self.plays else {
            return;
        };
        let plot = g.plot;
        let (xa, xb) = (g.x_of(lo), g.x_of(hi));
        let font = FontId::proportional(11.0);
        let (a, b) = (hz_edge(lo), hz_edge(hi));
        let long = (
            format!("lowest it plays · {a}"),
            format!("highest it plays · {b}"),
        );
        let fits = |(l, h): &(String, String)| {
            let (wl, wh) = (r.size(l, font.clone()).x, r.size(h, font.clone()).x);
            xa + 5.0 + wl + 12.0 <= xb - 5.0 - wh
        };
        let (l, h) = if fits(&long) { long } else { (a, b) };
        let y = plot.top() - 3.0;
        r.text(
            pos2(xa + 5.0, y),
            Align2::LEFT_BOTTOM,
            &l,
            font.clone(),
            tokens.text,
        );
        r.text(
            pos2(xb - 5.0, y),
            Align2::RIGHT_BOTTOM,
            &h,
            font,
            tokens.text,
        );
        let small = FontId::proportional(11.0);
        let y = plot.bottom() - 5.0;
        let sides = [
            (
                (plot.left(), xa),
                ["can't play · filtered out", "filtered out"],
            ),
            ((xb, plot.right()), ["filtered out", "filtered"]),
        ];
        for ((a, b), words) in sides {
            if let Some(w) = words
                .into_iter()
                .find(|w| r.size(w, small.clone()).x + 12.0 <= b - a)
            {
                let at = pos2((a + b) / 2.0, y);
                r.text(
                    at,
                    Align2::CENTER_BOTTOM,
                    w,
                    small.clone(),
                    tokens.text_muted,
                );
            }
        }
    }

    /// Direct labels at the line ends, de-collided by one line height.
    fn end_labels(&self, r: &mut Rec<'_>, tokens: &Tokens, g: &Geom) {
        let plot = g.plot;
        let curve = self.header.map_or("", |h| h.curve);
        let regular = FontId::proportional(13.0);
        let mut labels: Vec<(f32, String, Color32, FontId)> = Vec::new();
        for &(line, pts) in &self.lines {
            let (text, color, font) = match line {
                Line::After => (
                    "After correction".into(),
                    tokens.accent_text,
                    semibold(13.0),
                ),
                Line::Target if curve.is_empty() => ("Target".into(), tokens.text, regular.clone()),
                Line::Target => (format!("Target · {curve}"), tokens.text, regular.clone()),
                Line::Before => ("Before".into(), tokens.data_measured, regular.clone()),
                Line::Verified => ("Measured".into(), tokens.data_verified, semibold(13.0)),
                Line::Latest => continue,
            };
            if let Some(last) = self.drawn(line, pts).last() {
                let y = g.y_of(last.y).clamp(plot.top() + 7.0, plot.bottom() - 7.0);
                labels.push((y, text, color, font));
            }
        }
        labels.sort_by(|a, b| a.0.total_cmp(&b.0));
        for i in 1..labels.len() {
            labels[i].0 = labels[i].0.max(labels[i - 1].0 + 16.0);
        }
        let over = labels
            .last()
            .map_or(0.0, |l| (l.0 - (plot.bottom() - 7.0)).max(0.0));
        for (y, text, color, font) in labels {
            let at = pos2(plot.right() + 8.0, y - over);
            r.text(at, Align2::LEFT_CENTER, &text, font, color);
        }
    }

    /// The crosshair's frequency (log10 Hz) from the pointer, or the keys while focused,
    /// snapped to the nearest grid frequency of After (else the first line).
    fn crosshair(&self, ui: &Ui, resp: &Response, g: &Geom) -> Option<f64> {
        let key = Id::unique(("chart_cross", self.id));
        let ctx = ui.ctx();
        let area = g.lane.map_or(g.plot, |r| g.plot.union(r));
        let hover = resp.hover_pos().filter(|p| area.contains(*p));
        let focused = resp.has_focus();
        let mut x = match hover {
            Some(p) => Some(g.log_at(p.x)),
            None => ctx.data(|d| d.get_temp::<f64>(key)).filter(|_| focused),
        };
        if focused {
            let filter = egui::EventFilter {
                horizontal_arrows: true,
                escape: true,
                ..Default::default()
            };
            ctx.memory_mut(|m| m.set_focus_lock_filter(resp.id, filter));
            let step = 2f64.log10() / 6.0;
            ui.input(|i| {
                for (k, by) in [(egui::Key::ArrowRight, step), (egui::Key::ArrowLeft, -step)] {
                    if i.key_pressed(k) {
                        x = Some(x.unwrap_or(3.0) + by);
                    }
                }
                if i.key_pressed(egui::Key::Escape) {
                    x = None;
                }
            });
        }
        let x = x.map(|v| v.clamp(g.x.0, g.x.1));
        ctx.data_mut(|d| match x {
            Some(v) => {
                d.insert_temp(key, v);
            }
            None => d.remove::<f64>(key),
        });
        let grid = self
            .line(Line::After)
            .or_else(|| self.lines.first().map(|l| l.1))?;
        nearest(grid, x?).map(|i| grid[i].x)
    }

    /// The crosshair, a dot on After and the readout card at `x`.
    fn paint_hover(&self, p: &egui::Painter, tokens: &Tokens, g: &Geom, x: f64, pinned: bool) {
        let plot = g.plot;
        let px = g.x_log(x);
        let bottom = g.lane.map_or(plot.bottom(), |r| r.bottom());
        let hair = Stroke::new(1.0, tokens.text_muted);
        p.line_segment([pos2(px, plot.top()), pos2(px, bottom)], hair);
        let target = self.line(Line::Target).and_then(|t| at(t, x));
        let value = |line, pts| {
            let shown = self
                .drawn(line, pts)
                .first()
                .is_some_and(|q| q.x <= x + 1e-9);
            at(pts, x).filter(|_| shown)
        };
        if let Some(v) = self
            .line(Line::After)
            .and_then(|pts| value(Line::After, pts))
        {
            let ring = Stroke::new(1.5, tokens.surface_card);
            p.circle(pos2(px, g.y_of(v)), 3.5, tokens.accent_text, ring);
        }
        let db = |v: f64| format!("{} dB", signed(v, 1));
        let mut rows: Vec<(Color32, &str, String)> = Vec::new();
        for &(line, pts) in &self.lines {
            if matches!(line, Line::Target | Line::Latest) {
                continue;
            }
            if let Some(v) = value(line, pts) {
                let words = target.map_or(db(v), |t| format!("{} vs target", db(v - t)));
                rows.push((line_stroke(tokens, line).0.color, line.names().1, words));
            }
        }
        if let Some(c) = self.correction.and_then(|c| at(c, x)) {
            rows.push((tokens.accent_text, "Correction", db(c)));
        }
        let lay = |s: &str, f: FontId| p.layout_no_wrap(s.to_string(), f, tokens.text);
        let title = lay(&hz_short(10f64.powf(x)), semibold(12.0));
        let lines: Vec<_> = rows
            .iter()
            .map(|(c, n, v)| {
                let name = lay(n, FontId::proportional(12.0));
                (*c, name, lay(v, FontId::monospace(12.0)))
            })
            .collect();
        let name_w = lines.iter().map(|l| l.1.size().x).fold(0.0, f32::max);
        let value_w = lines.iter().map(|l| l.2.size().x).fold(0.0, f32::max);
        let w = (name_w + value_w + 26.0).max(title.size().x) + 20.0;
        let h = 10.0 + 18.0 * (1 + lines.len()) as f32;
        let beside = if px + 10.0 + w > plot.right() {
            px - 10.0 - w
        } else {
            px + 10.0
        };
        let corner = if pinned {
            plot.left_top() + vec2(4.0, 4.0)
        } else {
            pos2(beside.max(plot.left()), plot.center().y - h / 2.0)
        };
        let card = Rect::from_min_size(corner, vec2(w, h));
        let edge = Stroke::new(1.0, tokens.border);
        p.rect(card, 6.0, tokens.bg, edge, StrokeKind::Inside);
        p.galley(card.min + vec2(10.0, 6.0), title, tokens.text);
        for (k, (c, n, v)) in lines.into_iter().enumerate() {
            let y = card.top() + 15.0 + 18.0 * (k + 1) as f32;
            p.circle_filled(pos2(card.left() + 13.0, y), 3.0, c);
            let at = pos2(card.left() + 22.0, y - n.size().y / 2.0);
            p.galley(at, n, tokens.text);
            let at = pos2(card.right() - 10.0 - v.size().x, y - v.size().y / 2.0);
            p.galley(at, v, tokens.text);
        }
    }
}

impl Header<'_> {
    fn numbers(&self, tokens: &Tokens, wide: bool) -> LayoutJob {
        // The words of [`miss_words`], the number large: "3.9 dB from your target · was 5.6".
        let size = if wide { 26.0 } else { 22.0 };
        let mut job = LayoutJob::default();
        let (was, now) = (tokens.text_muted, tokens.accent_text);
        let words = miss_words(self.before_db, self.after_db);
        let num = format!("{:.1}", self.after_db);
        let rest = words.strip_prefix(&num).unwrap_or(&words);
        let unit_end = rest.find(" from").unwrap_or(0);
        for (text, font, color) in [
            (num.as_str(), FontId::monospace(size), now),
            (&rest[..unit_end], FontId::monospace(size * 0.7), now),
            (&rest[unit_end..], FontId::proportional(size * 0.6), was),
        ] {
            job.append(text, 0.0, TextFormat::simple(font, color));
        }
        job
    }

    fn covers(&self) -> String {
        format!("Target: {} curve", self.curve)
    }

    /// Where the score is counted: "counted where it plays: 249 Hz – 13.7 kHz".
    fn counted(&self) -> String {
        let (a, b) = (hz_edge(self.range.0), hz_edge(self.range.1));
        format!("counted where it plays: {a} – {b}")
    }

    /// Each chip's text and whether it is tinted (else outlined).
    fn chips(&self, tokens: &Tokens) -> impl Iterator<Item = (LayoutJob, bool)> {
        let at = |(db, f): (f64, f64)| format!(" {} dB at {}", signed(db, 1), hz_short(f));
        let lift = self.lift.filter(|l| l.0 >= 0.05);
        let (a, b) = (hz_edge(self.plays.0), hz_edge(self.plays.1));
        let words = [
            (self.cut.0 <= -0.05).then(|| ("Cuts", at(self.cut), true)),
            lift.map(|l| ("Lifts", at(l), true)),
            Some(("Plays", format!(" {a} – {b}"), false)),
        ];
        let (bold, mono) = (semibold(12.0), FontId::monospace(12.0));
        let color = tokens.text;
        words
            .into_iter()
            .flatten()
            .map(move |(name, rest, tinted)| {
                let mut job = LayoutJob::default();
                job.append(name, 0.0, TextFormat::simple(bold.clone(), color));
                job.append(&rest, 0.0, TextFormat::simple(mono.clone(), color));
                (job, tinted)
            })
    }

    /// Lay the header's text out ahead (the solve thread does), so the frame that
    /// first shows it finds its glyphs already drawn into the font atlas. Does nothing
    /// on a context without the app's fonts.
    pub(crate) fn prewarm(&self, ctx: &egui::Context) {
        let family = semibold(12.0).family;
        if ctx.cumulative_pass_nr() == 0
            || !ctx.fonts(|f| f.definitions().families.contains_key(&family))
        {
            return;
        }
        let tokens = Tokens::dark(); // colour does not change a glyph
        let line =
            |s: String| LayoutJob::simple_singleline(s, FontId::proportional(12.0), tokens.text);
        let jobs = [
            self.numbers(&tokens, true),
            self.numbers(&tokens, false),
            line(self.covers()),
            line(self.counted()),
        ];
        for job in jobs.into_iter().chain(self.chips(&tokens).map(|c| c.0)) {
            ctx.fonts_mut(|f| f.layout_job(job));
        }
    }
}

/// Title, what the numbers cover, the before → after numbers and the chips (§8).
fn header(ui: &mut Ui, tokens: &Tokens, h: &Header<'_>, wide: bool) {
    let numbers = |ui: &mut Ui| {
        ui.label(h.numbers(tokens, wide));
        ui.label(
            RichText::new(h.counted())
                .size(12.0)
                .color(tokens.text_muted),
        );
    };
    let titles = |ui: &mut Ui| {
        let title = RichText::new(h.title).text_style(heading_style());
        ui.label(title.color(tokens.text));
        ui.label(
            RichText::new(h.covers())
                .size(12.0)
                .color(tokens.text_muted),
        );
    };
    if wide {
        ui.horizontal(|ui| {
            ui.vertical(titles);
            ui.with_layout(egui::Layout::top_down(egui::Align::Max), numbers);
        });
    } else {
        ui.vertical(titles);
        numbers(ui);
    }
    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
        for (job, tinted) in h.chips(tokens) {
            chip(ui, tokens, job, tinted);
        }
    });
}

/// One chip of the header; a row of them wraps by whole chips.
fn chip(ui: &mut Ui, tokens: &Tokens, job: LayoutJob, tinted: bool) {
    // The frame adds its margin and stroke; the room is what is left on this row
    // (`available_width` is the whole row in a wrapping layout).
    let w = ui.painter().layout_job(job.clone()).size().x + 22.0;
    if w > ui.available_size_before_wrap().x && ui.cursor().min.x > ui.max_rect().left() {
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
}

/// One speaker's card content, the same on Measure + tune and Review (`docs/charts.md`
/// §12): Review's chart of `sp` for `curve` ([`crate::review::speaker_chart`]), its
/// loudness line and its notes. `id` replaces the chart's own (`review:<name>`) so each
/// screen keeps its own [`painted`] record.
pub(crate) fn speaker_card(
    ui: &mut Ui,
    tokens: &Tokens,
    sp: &crate::review::SpeakerReviewPlot,
    curve: &str,
    id: Option<&str>,
) {
    let mut chart = crate::review::speaker_chart(sp, curve);
    if let Some(id) = id {
        chart.id = id;
    }
    chart.show(ui, tokens);
    if !sp.loudness.is_empty() {
        ui.add_space(crate::theme::SPACE_SM);
        ui.label(
            RichText::new(&sp.loudness)
                .text_style(egui::TextStyle::Small)
                .color(tokens.text),
        );
    }
    // A card's fixed height is sized for at most four notes (`card_height`); Review
    // lists at most four (`MAX_GAPS` in review.rs) and no card shows more.
    debug_assert!(sp.gaps.len() <= 4, "speaker card notes: {}", sp.gaps.len());
    // Numbered as the chart's pins.
    for (i, g) in sp.gaps.iter().take(4).enumerate() {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let (r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
            let p = ui.painter();
            p.circle_filled(r.center(), 7.0, tokens.text);
            let n = (i + 1).to_string();
            p.text(
                r.center(),
                Align2::CENTER_CENTER,
                n,
                semibold(9.5),
                tokens.surface_card,
            );
            let words = RichText::new(g)
                .text_style(egui::TextStyle::Small)
                .color(tokens.text_muted);
            ui.add(egui::Label::new(words).wrap());
        });
    }
}

/// Measure + tune's charts: [`speaker_card`] for each speaker in `labels` from `solve`
/// (the solve Review shows, or the loop's live one while measuring), stacked full width
/// as on Review, in cards framed as Review's. Every card has one height for the width
/// (the tallest the card can be: every chip, wide numbers, every note), and before the
/// first solve an empty card of that height says when the chart comes, so nothing moves
/// as rounds land. Returns the rect the cards fill.
pub fn speaker_cards(
    ui: &mut Ui,
    tokens: &Tokens,
    solve: Option<&crate::review::SolvedReview>,
    labels: &[String],
    pad: i8,
    gap: f32,
) -> Rect {
    let speakers: Vec<&String> = labels
        .iter()
        .filter(|l| *l != flatfield_audio::spot::TOGETHER_LABEL)
        .collect();
    let n = speakers.len().max(1);
    let width = ui.available_width();
    let card_h = card_height(ui, tokens, width, pad);
    let size = vec2(width, card_h * n as f32 + gap * (n - 1) as f32);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let curve = solve.map(|s| s.curve().name());
    for (i, label) in speakers.iter().enumerate() {
        let r = Rect::from_min_size(
            rect.min + vec2(0.0, i as f32 * (card_h + gap)),
            vec2(width, card_h),
        );
        let plot = solve.and_then(|s| s.speaker_plots.iter().find(|p| &&p.name == label));
        let mut card = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(r)
                .id_salt(("measure-card", label.as_str()))
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        card.set_clip_rect(r.intersect(ui.clip_rect()));
        crate::app::card_frame(tokens, pad).show(&mut card, |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(card_h - 2.0 * f32::from(pad) - 2.0);
            match (plot, curve) {
                (Some(sp), Some(curve)) => {
                    let id = format!("measure:{}", sp.name);
                    speaker_card(ui, tokens, sp, curve, Some(&id));
                }
                _ => {
                    ui.label(
                        RichText::new(crate::review::speaker_title(label))
                            .text_style(heading_style())
                            .color(tokens.text),
                    );
                    ui.label(
                        RichText::new("The chart appears after the first round.")
                            .text_style(egui::TextStyle::Small)
                            .color(tokens.text_muted),
                    );
                }
            }
        });
    }
    rect
}

/// A Measure card's height at `width`: [`speaker_card`] at its tallest (every chip,
/// wide numbers, the loudness line and the most notes, long ones) in Review's frame,
/// laid out once per width and kept.
fn card_height(ui: &mut Ui, tokens: &Tokens, width: f32, pad: i8) -> f32 {
    let key = Id::unique(("measure-card-h", width.round() as i32, pad));
    if let Some(h) = ui.data(|d| d.get_temp::<f32>(key)) {
        return h;
    }
    let line = vec![PlotPoint::new(1.7, 0.0), PlotPoint::new(4.3, 0.0)];
    let gap = "8.8 kHz–18.8 kHz: 88.8 dB louder than the curve — \
               boost held at +8 dB until a measurement proves more"
        .to_string();
    let sp = crate::review::SpeakerReviewPlot {
        name: "Right".into(),
        title: "Right speaker".into(),
        chart_id: "measure:sizing".into(),
        spot_curves: Vec::new(),
        overall_measured: line.clone(),
        target_curve: line.clone(),
        predicted_curve: line.clone(),
        spread_min: Vec::new(),
        spread_max: Vec::new(),
        quiet: Vec::new(),
        correction: vec![
            PlotPoint::new(3.7, -18.8),
            PlotPoint::new(4.0, 18.8),
            PlotPoint::new(4.3, 0.0),
        ],
        lf_cutoff_hz: 4_440.0,
        upper_limit_hz: 18_800.0,
        high_edge_hz: 18_800.0,
        error_before_db: 88.8,
        error_after_db: 88.8,
        miss_before_db: 88.8,
        miss_after_db: 88.8,
        loudness: "Closer to the curve: 88.8 → 88.8 dB · 88.8 dB quieter".into(),
        // Review lists at most four notes per speaker (`MAX_GAPS` in review.rs).
        gaps: vec![gap; 4],
        pins: vec![5_000.0, 8_000.0, 10_000.0, 16_000.0],
        proven: vec![PlotPoint::new(3.7, 6.0), PlotPoint::new(4.2, 6.0)],
    };
    let mut sizing = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(Rect::from_min_size(Pos2::ZERO, vec2(width, 10_000.0)))
            .sizing_pass()
            .invisible(),
    );
    crate::app::card_frame(tokens, pad).show(&mut sizing, |ui| {
        ui.set_width(ui.available_width());
        speaker_card(ui, tokens, &sp, "Harman room", None);
    });
    let h = sizing.min_rect().height().ceil();
    ui.data_mut(|d| d.insert_temp(key, h));
    h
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

    /// The played range: dimmed outside, edges named with the given numbers, pins, and
    /// the proven-lift line with a dot where the correction reaches it.
    #[test]
    fn played_range_edges_pins_and_proven_lift() {
        let (b, t, corr) = (line(|_| -3.0), line(|_| 0.0), line(|_| 3.0));
        let proven = [PlotPoint::new(2.5, 6.0), PlotPoint::new(3.0, 3.0)];
        let pins = [1_000.0, 4_000.0];
        let c = FrequencyChart {
            plays: Some((249.0, 13_665.0)),
            pins: &pins,
            proven: &proven,
            correction: Some(&corr),
            ..chart(vec![(Line::Before, &b), (Line::Target, &t)])
        };
        let (ctx, g) = paint(&c, 1200.0);
        let layers = painted(&ctx, "t");
        for want in ["ProvenLift", "Range", "Pins"] {
            assert!(layers.contains(&want), "{layers:?}");
        }
        let words = drawn_words(&ctx, "t");
        for want in [
            "lowest it plays · 249 Hz",
            "highest it plays · 13.7 kHz",
            "1",
            "2",
        ] {
            assert!(words.iter().any(|w| w == want), "{want}: {words:?}");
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
        assert_eq!(miss_words(5.64, 3.86), "3.9 dB from your target · was 5.6");
    }
}
