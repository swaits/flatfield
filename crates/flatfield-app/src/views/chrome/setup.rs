//! The setup describes equipment and counts. Only mic placement needs a diagram.

use crate::theme::Tokens;
use egui::{Color32, FontId, Painter, Rect, Sense, Stroke, Ui, Vec2, pos2, vec2};
use std::ops::RangeInclusive;

/// Original setup illustrations, rasterized once at 3x and cached per egui context.
pub(crate) fn paint_gear(p: &Painter, rect: Rect, kind: &str) {
    let key = egui::Id::unique(("gear", kind));
    let texture = p
        .ctx()
        .data(|d| d.get_temp::<egui::TextureHandle>(key))
        .unwrap_or_else(|| {
            let bytes: &[u8] = match kind {
                "laptop" => include_bytes!("../../../assets/setup/laptop.png"),
                "pair" => include_bytes!("../../../assets/setup/pair.png"),
                "sub" => include_bytes!("../../../assets/setup/sub.png"),
                "satellite" => include_bytes!("../../../assets/setup/satellite.png"),
                "surround" => include_bytes!("../../../assets/setup/surround.png"),
                "center" => include_bytes!("../../../assets/setup/center.png"),
                "bar" => include_bytes!("../../../assets/setup/bar.png"),
                _ => unreachable!("unknown equipment graphic {kind}"),
            };
            let art = image::load_from_memory(bytes)
                .expect("embedded equipment art")
                .to_rgba8();
            let size = [art.width() as usize, art.height() as usize];
            let texture = p.ctx().load_texture(
                kind,
                egui::ColorImage::from_rgba_unmultiplied(size, &art),
                egui::TextureOptions::LINEAR,
            );
            p.ctx().data_mut(|d| d.insert_temp(key, texture.clone()));
            texture
        });
    let wh = texture.size_vec2();
    let scale = (rect.width() / wh.x).min(rect.height() / wh.y);
    p.image(
        texture.id(),
        Rect::from_center_size(rect.center(), wh * scale),
        Rect::from_min_max(egui::Pos2::ZERO, pos2(1., 1.)),
        Color32::WHITE,
    );
}

/// Labeled buttons and a directly editable count. The hit targets stay put at either limit.
pub(crate) fn counter(
    ui: &mut Ui,
    rect: Rect,
    name: &str,
    lbl_id: egui::Id,
    value: &mut usize,
    range: RangeInclusive<usize>,
) -> bool {
    let before = *value;
    let color = ui.visuals().text_color();
    let side = (rect.width() / 3.).min(40.);
    let p = ui.painter_at(rect);
    p.rect(
        rect,
        8,
        ui.visuals().extreme_bg_color,
        ui.visuals().widgets.noninteractive.bg_stroke,
        egui::StrokeKind::Inside,
    );
    for (add, x, word) in [
        (false, rect.left(), "Remove"),
        (true, rect.right() - side, "Add"),
    ] {
        let zone = Rect::from_min_size(pos2(x, rect.top()), vec2(side, rect.height()));
        let id = ui.make_persistent_id((word, name));
        let enabled = if add {
            *value < *range.end()
        } else {
            *value > *range.start()
        };
        let mut cell = ui.new_child(egui::UiBuilder::new().max_rect(zone));
        if !enabled {
            cell.disable();
        }
        let response = cell.interact(zone, id, Sense::click());
        response.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::Role::Button,
                response.enabled(),
                format!("{word} {name}"),
            )
        });
        if response.hovered() || response.has_focus() {
            p.rect_filled(zone.shrink(2.), 6, ui.visuals().widgets.hovered.bg_fill);
        }
        let stroke = Stroke::new(
            1.6,
            color.gamma_multiply(if response.enabled() { 1. } else { 0.35 }),
        );
        let c = zone.center();
        for d in [vec2(6., 0.), vec2(0., 6.)]
            .iter()
            .take(if add { 2 } else { 1 })
        {
            p.line_segment([c - *d, c + *d], stroke);
        }
        if enabled && response.clicked() {
            if add {
                *value += 1;
            } else {
                *value -= 1;
            }
        }
    }
    let field = rect.shrink2(vec2(side, 2.));
    ui.place(field, egui::DragValue::new(value).range(range).speed(0.1))
        .labelled_by(lbl_id);
    *value != before
}

fn measure_description(ui: &Ui, width: f32, title: &str, words: &str, t: &Tokens) -> f32 {
    let body_sz = egui::TextStyle::Body.resolve(ui.style()).size + 1.0;
    let small_sz = egui::TextStyle::Small.resolve(ui.style()).size + 1.0;
    let label = ui.painter().layout(
        title.to_owned(),
        FontId::proportional(body_sz),
        t.text,
        width.max(40.0),
    );
    let hint = ui.painter().layout(
        words.to_owned(),
        FontId::proportional(small_sz),
        t.text_muted,
        width.max(40.0),
    );
    label.size().y + hint.size().y + 3.0
}

fn description(ui: &mut Ui, area: Rect, title: &str, words: &str, t: &Tokens) -> egui::Id {
    let body_sz = egui::TextStyle::Body.resolve(ui.style()).size + 1.0;
    let small_sz = egui::TextStyle::Small.resolve(ui.style()).size + 1.0;
    let p = ui.painter_at(area);
    let label = p.layout(
        title.to_owned(),
        FontId::proportional(body_sz),
        t.text,
        area.width().max(40.0),
    );
    let hint = p.layout(
        words.to_owned(),
        FontId::proportional(small_sz),
        t.text_muted,
        area.width().max(40.0),
    );
    let top = area.center().y - (label.size().y + hint.size().y + 3.) / 2.;
    let y = top + label.size().y + 3.;
    let lbl_rect = Rect::from_min_size(pos2(area.left(), top), label.size());
    let resp = ui.interact(
        lbl_rect,
        ui.make_persistent_id(("setup_desc", title)),
        Sense::hover(),
    );
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, title));
    p.galley(pos2(area.left(), top), label, t.text);
    p.galley(pos2(area.left(), y), hint, t.text_muted);
    resp.id
}

fn row(
    ui: &mut Ui,
    area: Rect,
    t: &Tokens,
    title: &str,
    hint: &str,
    value: &mut usize,
    seat: bool,
) -> bool {
    let w = if area.width() < 380. { 102. } else { 132. };
    let h = 38.0_f32.max(ui.text_style_height(&egui::TextStyle::Body) + 14.0);
    let field = Rect::from_center_size(pos2(area.right() - w / 2., area.center().y), vec2(w, h));
    let mut label = area;
    label.max.x = field.left() - 8.;
    let lbl_id = description(ui, label, title, hint, t);
    counter(
        ui,
        field,
        if seat { "seat" } else { "subwoofer" },
        lbl_id,
        value,
        usize::from(seat)..=999,
    )
}

/// Laptop and Stereo both use two playback channels even when bass is managed downstream.
pub(crate) fn equipment(ui: &mut Ui, t: &Tokens, laptop: bool, subs: &mut usize) {
    let avail = ui.available_width();
    let narrow = avail < 440.;
    let pad = if narrow { 10. } else { 16. };
    let inner_w = (avail - 2.0 * pad).max(80.0);
    let icon_width = (inner_w * 0.38).min(200.);
    let label_gap = if narrow { 6. } else { 20. };
    let top_text_w = (inner_w - icon_width - label_gap).max(80.0);
    let (top_title, top_hint) = if laptop {
        ("Built-in speakers", "Keep your screen at its usual angle.")
    } else {
        (
            "Left and right",
            "On a desk or in a room. Keep your usual crossover settings.",
        )
    };
    let top_h = (if narrow { 114.0_f32 } else { 96.0_f32 })
        .max(measure_description(ui, top_text_w, top_title, top_hint, t) + 12.);
    let counter_w = if inner_w < 380. { 102. } else { 132. };
    let sub_words = match *subs {
        0 => "Count subs anywhere in the room.",
        1 => "Leave it on in its usual spot.",
        _ => "Leave them on in their usual spots.",
    };
    let sub_text_w = if laptop {
        inner_w
    } else {
        (inner_w - if inner_w > 300. { 64. } else { 0. } - counter_w - 8.).max(80.0)
    };
    let (sub_title, sub_hint) = if laptop {
        ("One listener", "Use your usual sitting position.")
    } else {
        ("Subwoofers", sub_words)
    };
    let sub_h = (if narrow { 76.0_f32 } else { 62.0_f32 })
        .max(measure_description(ui, sub_text_w, sub_title, sub_hint, t) + 14.);
    let total_h = (if narrow { 218.0_f32 } else { 190.0_f32 }).max(top_h + sub_h + 2.0 * pad + 10.);
    let (panel, _) = ui.allocate_exact_size(vec2(avail, total_h), Sense::hover());
    let p = ui.painter_at(panel);
    p.rect(
        panel,
        10,
        t.surface_rail,
        Stroke::new(1., t.border),
        egui::StrokeKind::Inside,
    );
    let inner = panel.shrink(pad);
    let (top, sub) = inner.split_top_bottom_at_y(inner.bottom() - sub_h);
    let (pic, mut label) = top.split_left_right_at_x(top.left() + icon_width);
    paint_gear(&p, pic.shrink(4.), if laptop { "laptop" } else { "pair" });
    label.min.x += label_gap;
    description(ui, label, top_title, top_hint, t);
    p.hline(inner.x_range(), sub.top(), Stroke::new(1., t.border));
    if laptop {
        description(ui, sub, sub_title, sub_hint, t);
    } else {
        let mut area = sub.translate(vec2(0., 4.));
        if area.width() > 300. {
            let (art, rest) = area.split_left_right_at_x(area.left() + 56.);
            paint_gear(&p, art, "sub");
            area = rest;
            area.min.x += 8.;
        }
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(area));
        row(&mut child, area, t, "Subwoofers", sub_words, subs, false);
    }
}

pub(crate) fn listening(ui: &mut Ui, t: &Tokens, seats: &mut usize, laptop: bool) -> bool {
    let avail = ui.available_width();
    let narrow = avail < 440.;
    let mut changed = false;
    if !laptop {
        let counter_w = if avail < 380. { 102. } else { 132. };
        let seat_h = (if narrow { 72.0_f32 } else { 55.0_f32 }).max(
            measure_description(
                ui,
                (avail - counter_w - 8.).max(80.0),
                "Seats to tune",
                "Count the places you want to tune. Any layout works.",
                t,
            ) + 12.,
        );
        let (area, _) = ui.allocate_exact_size(vec2(avail, seat_h), Sense::hover());
        changed = row(
            ui,
            area,
            t,
            "Seats to tune",
            "Count the places you want to tune. Any layout works.",
            seats,
            true,
        );
    }
    let solo = laptop || *seats == 1;
    let title = if solo {
        "3 mic positions at one seat".into()
    } else {
        format!("{} mic positions, one per seat", *seats)
    };
    let hint = if laptop {
        "At ear height — left ear, right ear, center."
    } else if solo {
        "At ear height — left ear, center, right ear."
    } else {
        "At ear height, centered on each seat. Any order."
    };
    let head_w = if narrow { 66. } else { 96. };
    let card_h = (if narrow { 85.0_f32 } else { 67.0_f32 })
        .max(measure_description(ui, (avail - head_w - 12.).max(80.0), &title, hint, t) + 16.);
    let (area, _) = ui.allocate_exact_size(vec2(avail, card_h), Sense::hover());
    let p = ui.painter_at(area);
    p.rect(
        area,
        8,
        t.surface_card,
        Stroke::new(1., t.border),
        egui::StrokeKind::Inside,
    );
    let (mut words, head) =
        area.split_left_right_at_x(area.right() - if narrow { 66. } else { 96. });
    words.min.x += 12.;
    description(ui, words, &title, hint, t);
    draw_head(&p, head.center(), if narrow { 16. } else { 21. }, t);
    for dx in if solo { &[-1., 0., 1.][..] } else { &[0.][..] } {
        let at = head.center() + vec2(dx * if narrow { 18. } else { 23. }, 0.);
        p.circle_filled(at, 4., t.accent_text);
    }
    changed
}

pub(crate) fn draw_head(p: &Painter, c: egui::Pos2, r: f32, t: &Tokens) {
    let stroke = Stroke::new(1.5, t.text_muted);
    for side in [-1., 1.] {
        p.circle_stroke(c + Vec2::X * (r * side), r * 0.24, stroke);
    }
    p.circle(c, r, t.surface_card, stroke);
    p.line(
        vec![
            c + vec2(-5., -r + 1.),
            c - vec2(0., r + 4.),
            c + vec2(5., -r + 1.),
        ],
        stroke,
    );
}
