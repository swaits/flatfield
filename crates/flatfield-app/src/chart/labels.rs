//! The chart's words: line labels, edge and end labels, and the hover readout.

use super::*;

impl FrequencyChart<'_> {
    /// Region words, the lane's words and extremes, and the labels at the line ends.
    pub(super) fn labels(&self, r: &mut Rec<'_>, tokens: &Tokens, g: &Geom, direct: bool) {
        let small = FontId::proportional(11.0);
        let muted = tokens.text_muted;
        let plot = g.plot;
        // The widest quiet range inside the played range is named in place (outside it,
        // `edge_labels` already names the dimmed sides; others keep the same hatch).
        let quiet_in_range = self.quiet.iter().filter_map(|&(a, b)| {
            let (a, b) = match self.plays {
                Some((lo, hi)) => (a.max(lo), b.min(hi)),
                None => (a, b),
            };
            (b > a).then_some((a, b))
        });
        if let Some((a, b)) = quiet_in_range.max_by(|x, y| (x.1 / x.0).total_cmp(&(y.1 / y.0))) {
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
    pub(super) fn edge_labels(&self, r: &mut Rec<'_>, tokens: &Tokens, g: &Geom) {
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
    pub(super) fn end_labels(&self, r: &mut Rec<'_>, tokens: &Tokens, g: &Geom) {
        let plot = g.plot;
        let curve = self.header.map_or("", |h| h.curve);
        let regular = FontId::proportional(13.0);
        let mut labels: Vec<(f32, String, Color32, FontId)> = Vec::new();
        for &(line, pts) in &self.lines {
            let (text, color, font) = match line {
                Line::After => (
                    "After (predicted)".into(),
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
    pub(super) fn crosshair(&self, ui: &Ui, resp: &Response, g: &Geom) -> Option<f64> {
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
    pub(super) fn paint_hover(
        &self,
        p: &egui::Painter,
        tokens: &Tokens,
        g: &Geom,
        x: f64,
        pinned: bool,
    ) {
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
