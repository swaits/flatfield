//! The chart's header numbers and chips, and the speaker cards that hold a chart.

use super::*;

impl Header<'_> {
    fn numbers(&self, tokens: &Tokens, wide: bool) -> LayoutJob {
        let size = if wide { 26.0 } else { 22.0 };
        let mut job = LayoutJob::default();
        if !self.before_db.is_finite() || !self.after_db.is_finite() {
            let fmt = TextFormat::simple(FontId::proportional(size * 0.7), tokens.text_muted);
            job.append("Not enough was measured", 0.0, fmt);
            return job;
        }
        // The words of [`miss_words`], the number large: "3.9 dB from target on average · was 5.6".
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
        if !(self.before_db.is_finite() && self.after_db.is_finite()) {
            return String::new();
        }
        let (a, b) = (hz_edge(self.range.0), hz_edge(self.range.1));
        format!("counted where it plays: {a} – {b}")
    }

    /// Each chip's text and whether it is tinted (else outlined).
    fn chips(&self, tokens: &Tokens) -> impl Iterator<Item = (LayoutJob, bool)> {
        let scored = self.before_db.is_finite() && self.after_db.is_finite();
        let at = |(db, f): (f64, f64)| format!(" {} dB at {}", signed(db, 1), hz_short(f));
        let lift = self.lift.filter(|_| scored).filter(|l| l.0 >= 0.05);
        let (a, b) = (hz_edge(self.plays.0), hz_edge(self.plays.1));
        let words = [
            (scored && self.cut.0 <= -0.05).then(|| ("Cuts", at(self.cut), true)),
            lift.map(|l| ("Lifts", at(l), true)),
            scored.then(|| ("Plays", format!(" {a} – {b}"), false)),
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
pub(crate) fn header(ui: &mut Ui, tokens: &Tokens, h: &Header<'_>, wide: bool) {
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
pub(crate) fn chip(ui: &mut Ui, tokens: &Tokens, job: LayoutJob, tinted: bool) {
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
/// §12): Review's chart of `sp` for `curve` ([`crate::review::speaker_chart`]) and its
/// loudness line. `id` replaces the chart's own (`review:<name>`) so each screen keeps
/// its own [`painted`] record.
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
        crate::views::chrome::card_frame(tokens, pad).show(&mut card, |ui| {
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
                        RichText::new("The chart appears after the first pass.")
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
/// wide numbers and the loudness line) in Review's frame, laid out once per width and kept.
pub(crate) fn card_height(ui: &mut Ui, tokens: &Tokens, width: f32, pad: i8) -> f32 {
    let key = Id::unique(("measure-card-h", width.round() as i32, pad));
    if let Some(h) = ui.data(|d| d.get_temp::<f32>(key)) {
        return h;
    }
    let line = vec![PlotPoint::new(1.7, 0.0), PlotPoint::new(4.3, 0.0)];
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
        scored_range: Some((4_440.0, 18_800.0)),
        own_scored_range: Some((4_440.0, 18_800.0)),
        loudness: crate::review::loudness_line(
            88.8,
            88.8,
            &crate::review::gain_change_words(-88.8, -77.7),
        ),
        proven: vec![PlotPoint::new(3.7, 6.0), PlotPoint::new(4.2, 6.0)],
    };
    let mut sizing = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(Rect::from_min_size(Pos2::ZERO, vec2(width, 10_000.0)))
            .sizing_pass()
            .invisible(),
    );
    crate::views::chrome::card_frame(tokens, pad).show(&mut sizing, |ui| {
        ui.set_width(ui.available_width());
        speaker_card(ui, tokens, &sp, "Harman room", None);
    });
    let h = sizing.min_rect().height().ceil();
    ui.data_mut(|d| d.insert_temp(key, h));
    h
}
