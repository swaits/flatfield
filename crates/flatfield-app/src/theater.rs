//! Physical equipment only. Soundbar processing and virtual channels are unknown.
use crate::setup::{counter, paint_gear};
use crate::theme::{Tokens, build_visuals};
use egui::{Align2, Button, FontId, Label, Rect, RichText, Sense, Ui, UiBuilder, vec2};

const GROUP: [(&str, &str); 2] = [
    ("Surrounds", "surround speaker"),
    ("Extra speakers", "extra speaker"),
];

#[derive(Clone, Default)]
struct Kit {
    fronts: bool,
    center: bool,
    surrounds: usize,
    heights: usize,
    wides: bool,
    subs: usize,
    groups: Vec<(String, usize)>,
}

pub(crate) struct Theater {
    bar: bool,
    kits: [Kit; 2],
    saved: Option<Kit>,
}

impl Default for Theater {
    fn default() -> Self {
        let speakers = Kit {
            fronts: true,
            center: true,
            surrounds: 2,
            subs: 1,
            ..Kit::default()
        };
        Self {
            bar: false,
            kits: [speakers, Kit::default()],
            saved: None,
        }
    }
}

impl Theater {
    pub(crate) fn draw(&mut self, ui: &mut Ui, t: &Tokens) {
        let w = ui.available_width();
        let size = vec2(w, if w < 510.0 { 330.0 } else { 290.0 });
        let (r, _) = ui.allocate_exact_size(size, Sense::hover());
        let ui = &mut ui.new_child(UiBuilder::new().max_rect(r));
        *ui.visuals_mut() = build_visuals(t);
        ui.spacing_mut().button_padding = vec2(3.0, 4.0);
        let top = r.with_max_y(r.top() + 36.0);
        let left = top.with_max_x(r.left() + (w * 0.52).min(206.0));
        let right = top.with_min_x(r.right() - (w * 0.28).min(106.0));
        let editing = self.saved.is_some();
        if editing {
            ui.place(left, Label::new(RichText::new("Speaker groups").strong()));
        } else {
            ui.painter().rect_filled(left, 9, t.bg);
            let (a, b) = left.shrink(2.0).split_left_right_at_fraction(0.5);
            for (slot, label, bar) in [(a, "Speakers", false), (b, "Soundbar", true)] {
                let active = bar == self.bar;
                let fill = if active { t.border } else { t.bg };
                let text = RichText::new(label).size(12.0).color(t.text);
                let button = Button::new(text).selected(active).fill(fill);
                if ui.place(slot, button).clicked() {
                    self.bar = bar;
                }
            }
        }
        let kit = &mut self.kits[self.bar as usize];
        let body = r.with_min_y(top.bottom() + 10.0);
        let mut action = ui.new_child(UiBuilder::new().max_rect(right));
        let valid = !editing || self.bar || kit.count() > 0;
        let button = if editing {
            Button::new(RichText::new("Done").color(t.accent_on)).fill(t.accent)
        } else {
            Button::new(RichText::new("Customize").size(12.0))
        };
        let response = action.add_enabled(valid, button.min_size(right.size()));
        if response.clicked() {
            self.saved = (!editing).then(|| kit.clone());
        } else if editing && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            *kit = self.saved.take().unwrap();
        }
        if self.saved.is_some() {
            kit.editor(ui, body, self.bar);
        } else {
            kit.inventory(ui, body, self.bar, t);
        }
        if !self.bar {
            let slot = top.with_min_x(left.right()).with_max_x(right.left());
            let text = RichText::new(kit.summary()).size((w / 22.0).min(17.0));
            ui.place(slot, Label::new(text.color(t.accent)));
        }
    }
}

impl Kit {
    fn extras(&self) -> usize {
        self.heights + 2 * self.wides as usize + self.groups.iter().map(|g| g.1).sum::<usize>()
    }

    fn count(&self) -> usize {
        2 * self.fronts as usize + self.center as usize + self.surrounds + self.extras()
    }

    fn summary(&self) -> String {
        let base = self.fronts && self.groups.is_empty() && self.subs < 10;
        let surrounds = matches!(self.surrounds, 0 | 2 | 4) || self.center && self.surrounds == 3;
        let layout = surrounds && (!self.wides || self.surrounds == 4);
        if !base || !layout || !matches!(self.heights, 0 | 2 | 4 | 6 | 8) {
            return "Custom".into();
        }
        let label = format!("{}.{}", self.count() - self.heights, self.subs);
        match self.heights {
            0 => label,
            h => format!("{label}.{h}"),
        }
    }

    fn inventory(&mut self, ui: &mut Ui, r: Rect, bar: bool, t: &Tokens) {
        let (products, footer) = r.split_top_bottom_at_y(r.bottom() - 112.0);
        let stacked = r.width() < 510.0 && !bar;
        let (first, last) = if stacked {
            let (a, b) = products.split_top_bottom_at_fraction(0.5);
            (a.with_max_y(a.bottom() - 3.0), b.with_min_y(b.top() + 3.0))
        } else {
            halves(products)
        };
        if bar {
            piece(ui, first, t, "bar", "Soundbar", None);
        } else {
            let (front, center) = halves(first);
            let add = (!self.fronts).then_some(false);
            self.fronts |= piece(ui, front, t, "pair", "Front pair", add);
            let toggle = (!self.center || self.count() > 1).then_some(self.center);
            if piece(ui, center, t, "center", "Center", toggle) {
                self.center = !self.center;
            }
        }
        let (name, noun) = GROUP[bar as usize];
        let min = usize::from(!bar && self.count() == self.surrounds);
        let (art, controls) = if stacked {
            last.split_left_right_at_fraction(0.5)
        } else {
            last.split_top_bottom_at_y(last.bottom() - 46.0)
        };
        ui.painter().rect_filled(last, 8, t.surface_input);
        let mut p = ui.painter().clone();
        let font = FontId::proportional(13.0);
        let pos = art.center_bottom() - vec2(0.0, 14.0);
        p.text(pos, Align2::CENTER_CENTER, name, font.clone(), t.text);
        let mut area = art.shrink(6.0).with_max_y(art.bottom() - 24.0);
        let n = self.surrounds;
        if matches!(n, 3 | 4) {
            let (pair, rest) = halves(area);
            paint_gear(&p, pair, "surround");
            area = rest;
        }
        p.multiply_opacity(if n == 0 { 0.35 } else { 1.0 });
        let pair = matches!(n, 0 | 2 | 4);
        paint_gear(&p, area, if pair { "surround" } else { "satellite" });
        let stepper = Rect::from_center_size(controls.center(), vec2(110.0, 36.0));
        counter(ui, stepper, noun, &mut self.surrounds, min..=999);
        let (hint, bass) = footer.split_top_bottom_at_y(r.bottom() - 66.0);
        let note = if self.extras() > 0 {
            format!("Additional speakers in Customize · {}", self.extras())
        } else if bar {
            "Count only speakers outside the bar. Skip built-in and virtual channels.".into()
        } else {
            "Count each surround speaker separately. A pair counts as two.".into()
        };
        ui.place(hint, Label::new(RichText::new(note).size(12.0)).wrap());
        let p = ui.painter();
        p.hline(bass.x_range(), bass.top(), (1.0, t.border));
        let icon = bass.with_max_x(bass.left() + 52.0);
        paint_gear(p, icon, "sub");
        let title = if bar { "Separate subs" } else { "Subwoofers" };
        let pos = icon.right_center() + vec2(4.0, 0.0);
        p.text(pos, Align2::LEFT_CENTER, title, font, t.text);
        let stepper = Align2::RIGHT_CENTER.align_size_within_rect(vec2(110.0, 38.0), bass);
        counter(ui, stepper, "subwoofer", &mut self.subs, 0..=999);
    }

    fn editor(&mut self, ui: &mut Ui, r: Rect, bar: bool) {
        let (rows, footer) = r.split_top_bottom_at_y(r.bottom() - 48.0);
        let footer = footer.shrink2(vec2(0.0, 5.0));
        let (add, total) = footer.split_left_right_at_x(r.left() + 102.0);
        let added = ui.place(add, Button::new("+ Add group")).clicked();
        if added {
            self.groups.push((String::new(), 1));
        }
        let panel = &mut ui.new_child(UiBuilder::new().max_rect(rows));
        panel.spacing_mut().item_spacing = vec2(5.0, 5.0);
        let scroll = egui::ScrollArea::vertical().id_salt(("groups", bar));
        scroll.show(panel, |ui| {
            if !bar {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut self.fronts, RichText::new("Front pair").small());
                    ui.checkbox(&mut self.center, RichText::new("Center").small());
                    ui.checkbox(&mut self.wides, RichText::new("Front wides").small());
                });
            }
            let row = |ui: &mut Ui| ui.allocate_space(vec2(ui.available_width() - 10.0, 36.0)).1;
            let mut quantity = |(title, name): (&str, &str), value: &mut usize| {
                let line = row(ui);
                let (text, step) = line.split_left_right_at_x(line.right() - 110.0);
                ui.place(text, Label::new(title));
                counter(ui, step, name, value, 0..=999);
            };
            quantity(GROUP[bar as usize], &mut self.surrounds);
            if !bar {
                quantity(("Height speakers", "height speaker"), &mut self.heights);
            }
            quantity(("Subwoofers", "subwoofer"), &mut self.subs);
            let len = self.groups.len();
            let mut remove = None;
            for (i, (name, n)) in self.groups.iter_mut().enumerate() {
                let line = row(ui);
                let (field, rest) = line.split_left_right_at_x(line.right() - 144.0);
                let (step, delete) = rest.split_left_right_at_x(rest.left() + 110.0);
                let editor = egui::TextEdit::singleline(name)
                    .hint_text("Group name")
                    .char_limit(26);
                let response = ui.place(field.with_max_x(field.right() - 4.0), editor);
                if added && i + 1 == len {
                    response.request_focus();
                    response.scroll_to_me(None);
                }
                counter(ui, step, &format!("group {} speaker", i + 1), n, 1..=999);
                let remove_btn = ui.place(delete, Button::new("×"));
                if remove_btn.on_hover_text("Remove group").clicked() {
                    remove = Some(i);
                }
            }
            if let Some(i) = remove {
                self.groups.remove(i);
            }
        });
        let n = self.count();
        let label = if bar { "Extras" } else { "Speakers" };
        let summary = if !bar && n == 0 {
            "Choose at least one speaker.".into()
        } else {
            format!("{label} {n} · Subs {}", self.subs)
        };
        ui.place(total, Label::new(RichText::new(summary).size(12.0)));
    }
}

fn halves(r: Rect) -> (Rect, Rect) {
    let (a, b) = r.split_left_right_at_fraction(0.5);
    (a.with_max_x(a.right() - 3.0), b.with_min_x(b.left() + 3.0))
}

fn piece(ui: &mut Ui, r: Rect, t: &Tokens, kind: &str, title: &str, toggle: Option<bool>) -> bool {
    let on = toggle == Some(true);
    let fill = if on { t.accent_tint } else { t.surface_input };
    let edge = if on { t.accent } else { t.border };
    let p = ui.painter();
    p.rect(r, 8, fill, (1.0, edge), egui::StrokeKind::Inside);
    let mut art = p.clone();
    art.multiply_opacity(if toggle == Some(false) { 0.4 } else { 1.0 });
    paint_gear(&art, r.shrink(6.0).with_max_y(r.bottom() - 24.0), kind);
    let pos = r.center_bottom() - vec2(0.0, 14.0);
    let font = FontId::proportional(13.0);
    p.text(pos, Align2::CENTER_CENTER, title, font.clone(), t.text);
    let Some(on) = toggle else { return false };
    let response = ui.interact(r, ui.scope_id().with(kind), Sense::click());
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, on, title));
    let mark = r.right_top() + vec2(-15.0, 15.0);
    let lit = on || response.hovered() || response.has_focus();
    p.circle_filled(mark, 10.0, if lit { t.accent } else { t.border });
    let symbol = if on { "✓" } else { "+" };
    let ink = if lit { t.accent_on } else { t.text };
    p.text(mark, Align2::CENTER_CENTER, symbol, font, ink);
    response.clicked()
}
