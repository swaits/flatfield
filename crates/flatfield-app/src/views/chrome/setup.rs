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
    ui.place(field, egui::DragValue::new(value).range(range).speed(0.1));
    *value != before
}

fn description(ui: &Ui, area: Rect, title: &str, words: &str, t: &Tokens) {
    let p = ui.painter_at(area);
    let label = p.layout(
        title.to_owned(),
        FontId::proportional(15.),
        t.text,
        area.width(),
    );
    let hint = p.layout(
        words.to_owned(),
        FontId::proportional(13.),
        t.text_muted,
        area.width(),
    );
    let top = area.center().y - (label.size().y + hint.size().y + 3.) / 2.;
    let y = top + label.size().y + 3.;
    p.galley(pos2(area.left(), top), label, t.text);
    p.galley(pos2(area.left(), y), hint, t.text_muted);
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
    let field = Rect::from_center_size(pos2(area.right() - w / 2., area.center().y), vec2(w, 38.));
    let mut label = area;
    label.max.x = field.left() - 8.;
    description(ui, label, title, hint, t);
    counter(
        ui,
        field,
        if seat { "seat" } else { "subwoofer" },
        value,
        usize::from(seat)..=999,
    )
}

/// Laptop and Stereo both use two playback channels even when bass is managed downstream.
pub(crate) fn equipment(ui: &mut Ui, laptop: bool, subs: &mut usize) {
    let t = Tokens::dark();
    let narrow = ui.available_width() < 440.;
    let (panel, _) = ui.allocate_exact_size(
        vec2(ui.available_width(), if narrow { 218. } else { 190. }),
        Sense::hover(),
    );
    let p = ui.painter_at(panel);
    p.rect(
        panel,
        10,
        t.surface_rail,
        Stroke::new(1., t.border),
        egui::StrokeKind::Inside,
    );
    let inner = panel.shrink(if narrow { 10. } else { 16. });
    let (top, sub) = inner.split_top_bottom_at_y(inner.bottom() - if narrow { 76. } else { 62. });
    let icon_width = (top.width() * 0.38).min(200.);
    let (pic, mut label) = top.split_left_right_at_x(top.left() + icon_width);
    paint_gear(&p, pic.shrink(4.), if laptop { "laptop" } else { "pair" });
    label.min.x += if narrow { 6. } else { 20. };
    let mut ink = t;
    ink.text_muted = Color32::from_rgb(194, 192, 200);
    if laptop {
        description(
            ui,
            label,
            "Built-in speakers",
            "Keep your screen at its usual angle.",
            &ink,
        );
    } else {
        description(
            ui,
            label,
            "Left and right",
            "On a desk or in a room. Keep your usual crossover settings.",
            &ink,
        );
    }
    p.hline(inner.x_range(), sub.top(), Stroke::new(1., t.border));
    if laptop {
        description(
            ui,
            sub,
            "One listener",
            "Use your usual sitting position.",
            &ink,
        );
    } else {
        let mut area = sub.translate(vec2(0., 4.));
        if area.width() > 300. {
            let (art, rest) = area.split_left_right_at_x(area.left() + 56.);
            paint_gear(&p, art, "sub");
            area = rest;
            area.min.x += 8.;
        }
        let words = match *subs {
            0 => "Count subs anywhere in the room.",
            1 => "Leave it on in its usual spot.",
            _ => "Leave them on in their usual spots.",
        };
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(area));
        *child.visuals_mut() = egui::Visuals::dark();
        row(&mut child, area, &ink, "Subwoofers", words, subs, false);
    }
}

pub(crate) fn listening(ui: &mut Ui, t: &Tokens, seats: &mut usize, laptop: bool) -> bool {
    let narrow = ui.available_width() < 440.;
    let mut changed = false;
    if !laptop {
        let (area, _) = ui.allocate_exact_size(
            vec2(ui.available_width(), if narrow { 72. } else { 55. }),
            Sense::hover(),
        );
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
    let (area, _) = ui.allocate_exact_size(
        vec2(ui.available_width(), if narrow { 85. } else { 67. }),
        Sense::hover(),
    );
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
