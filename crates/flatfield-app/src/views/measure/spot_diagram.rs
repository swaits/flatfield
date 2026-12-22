//! The Measure screen's drawing: you, seen from above, facing the laptop
//! screen, with the listening spots at each ear and the middle of your head
//! to scale.
//!
//! Seen from above with the laptop at the top of the picture (in front of you),
//! the person's left ear is on the left, so the ears are lettered "L" and "R".

use crate::spots::{Ear, Spot};
use crate::theme::Tokens;
use egui::{
    Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2,
    epaint::RectShape, pos2, vec2,
};

/// Drawing width in design units (px at `k` = 1).
const W: f32 = 300.0;
/// Head radius and spot offsets, pixels per centimetre at `k` = 1.
const PX_PER_CM: f32 = 5.2;
const HEAD_R_CM: f32 = 8.4;
/// Smallest radius of a spot marker, so its number, tick or mic stays readable.
const MIN_NOW_R: f32 = 9.0;
const MIN_DOT_R: f32 = 7.0;

/// What the picture shows about each spot.
pub struct Marks<'a> {
    pub current: usize,
    pub done: &'a [bool],
    /// Spots can be clicked (not while measuring).
    pub clickable: bool,
}

/// Draw the block at the scale of a `width` px wide drawing; returns a clicked
/// spot. Words keep their size at every scale, so each has its own place beside
/// the drawing and none lands on another; where the scale is small the block is
/// wider than `width` to make that room.
pub fn draw(
    ui: &mut Ui,
    tokens: &Tokens,
    width: f32,
    spots: &[Spot],
    marks: &Marks,
) -> Option<usize> {
    let k = width / W;
    let muted = Stroke::new(1.5, tokens.text_muted);
    let small = FontId::proportional(12.0);
    let size_of = |ui: &Ui, text: &str| {
        ui.painter()
            .layout_no_wrap(text.to_string(), small.clone(), tokens.text)
            .size()
    };
    let (screen_word, keys_word, forward_word) = (
        size_of(ui, "Screen"),
        size_of(ui, "Keyboard"),
        size_of(ui, "forward"),
    );
    let text_h = screen_word.y;

    let now_r = (14.0 * k).max(MIN_NOW_R);
    let dot_r = (9.0 * k).max(MIN_DOT_R);
    // Big enough that the middle spot and an ear spot never touch.
    let r = (HEAD_R_CM * PX_PER_CM * k).max(now_r + dot_r + 3.0);
    let per_cm = r / HEAD_R_CM;
    let reach = |f: fn(&Spot) -> f32| spots.iter().map(f).fold(0.0f32, f32::max) * per_cm;
    let forward_reach = reach(|s| s.forward_cm);
    let back_reach = reach(|s| -s.forward_cm);
    let out_reach = reach(|s| s.out_cm);

    // Top to bottom: the screen edge farthest from you with its name beside it,
    // the keyboard nearest you, then your head.
    let screen_h = (6.0 * k).max(4.0);
    let screen_y = text_h / 2.0;
    let keys_top = screen_y + screen_h / 2.0 + 2.0;
    let keys_h = (28.0 * k).max(keys_word.y + 2.0);
    let keys_w = (170.0 * k).max(keys_word.x + 8.0);
    let nose = (9.0 * k).max(4.0);
    let head_y = keys_top + keys_h + 3.0 + (r + nose).max(forward_reach + now_r);
    let side = screen_word.x.max(forward_word.x) + 8.0;
    let block_w = width.max(keys_w + 2.0 * side);
    let block_h = head_y + r.max(back_reach + now_r).max(text_h / 2.0) + 2.0;
    // The order, in words under the head: the numbers do not run left to right.
    let order: Vec<String> = spots
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let at = match (s.ear, s.offset) {
                (Ear::Left, "") => "left",
                (Ear::Right, "") => "right",
                (Ear::Centre, _) => "middle",
                _ => "",
            };
            format!("{} {at}", i + 1)
        })
        .collect();
    // Old eight-spot sessions keep their numbers alone.
    let order = if spots.len() > 3 {
        String::new()
    } else {
        order.join(" · ")
    };
    let (block, _) = ui.allocate_exact_size(vec2(block_w, block_h + text_h + 4.0), Sense::hover());
    let p = ui.painter_at(block);
    p.text(
        block.center_bottom(),
        Align2::CENTER_BOTTOM,
        order,
        small.clone(),
        tokens.text_muted,
    );
    let origin = block.min;
    let mid = block.center().x;

    let keys = Rect::from_min_size(
        pos2(mid - keys_w / 2.0, origin.y + keys_top),
        vec2(keys_w, keys_h),
    );
    p.rect(
        keys,
        CornerRadius::same(4),
        tokens.surface_input,
        Stroke::new(1.0, tokens.border),
        StrokeKind::Inside,
    );
    p.text(
        keys.center(),
        Align2::CENTER_CENTER,
        "Keyboard",
        small.clone(),
        tokens.text_muted,
    );
    let screen = Rect::from_center_size(pos2(mid, origin.y + screen_y), vec2(keys_w, screen_h));
    p.rect_filled(screen, CornerRadius::same(3), tokens.text_muted);
    p.text(
        pos2(screen.right() + 6.0, screen.center().y),
        Align2::LEFT_CENTER,
        "Screen",
        small.clone(),
        tokens.text,
    );

    // "Forward" arrow in the top left corner, pointing up at the screen.
    let x = origin.x + forward_word.x / 2.0;
    let a1 = pos2(x, origin.y + 2.0);
    let a0 = a1 + vec2(0.0, (30.0 * k).max(14.0));
    p.line_segment([a0, a1], muted);
    p.line_segment([a1, a1 + vec2(-3.0, 5.0)], muted);
    p.line_segment([a1, a1 + vec2(3.0, 5.0)], muted);
    p.text(
        a0 + vec2(0.0, 2.0),
        Align2::CENTER_TOP,
        "forward",
        small.clone(),
        tokens.text_muted,
    );

    // Head: outline, nose toward the screen, an "L"/"R" beyond each ear's spots.
    let hc = pos2(mid, origin.y + head_y);
    p.circle(hc, r, tokens.surface_card, Stroke::new(1.5, tokens.text));
    let tip = [
        hc + vec2(-nose * 0.7, -(r - 1.0)),
        hc + vec2(0.0, -(r + nose)),
        hc + vec2(nose * 0.7, -(r - 1.0)),
    ];
    p.line_segment([tip[0], tip[1]], Stroke::new(1.5, tokens.text));
    p.line_segment([tip[1], tip[2]], Stroke::new(1.5, tokens.text));
    // Seen from above, facing the screen: the left ear is on the left.
    for (side, letter) in [(-1.0f32, "L"), (1.0, "R")] {
        p.text(
            hc + vec2(side * (r + out_reach + now_r + 9.0), 0.0),
            Align2::CENTER_CENTER,
            letter,
            FontId::proportional(13.0),
            tokens.text,
        );
    }

    // The spots, at their real places around each ear.
    let mut clicked = None;
    for (i, s) in spots.iter().enumerate() {
        let c = spot_pos(hc, r, s);
        let current = i == marks.current;
        let done = marks.done.get(i).copied().unwrap_or(false);
        let radius = if current { now_r } else { dot_r };
        let resp = ui.interact(
            Rect::from_center_size(c, Vec2::splat(2.0 * radius + 4.0)),
            ui.scope_id().with(("spot_dot", i)),
            if marks.clickable {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Spot {}", i + 1))
        });
        let hovered = resp.hovered();
        let clicked_now = resp.clicked();
        resp.on_hover_text(format!("Spot {}: {}", i + 1, s.describe()));
        if current {
            p.circle(c, radius, tokens.accent, Stroke::new(2.0, tokens.accent_on));
            paint_mic(&p, c, radius, tokens.accent_on);
        } else {
            let (fill, edge) = if done {
                (tokens.surface_input, tokens.ok)
            } else {
                (tokens.surface_card, tokens.text_muted)
            };
            let edge = if hovered && marks.clickable {
                tokens.accent
            } else {
                edge
            };
            p.circle(c, radius, fill, Stroke::new(1.5, edge));
            if done {
                paint_check(&p, c, radius / 9.0, tokens.ok);
            } else {
                p.text(
                    c,
                    Align2::CENTER_CENTER,
                    (i + 1).to_string(),
                    FontId::proportional(11.0),
                    tokens.text_muted,
                );
            }
        }
        if clicked_now {
            clicked = Some(i);
        }
    }

    clicked
}

/// The close-mic bass step's drawing: the laptop seen from above (screen at the top,
/// keyboard, a speaker grille either side of it), the speaker being measured
/// highlighted with the mic drawn at it, the other one plain. Drawn `width` px wide
/// (at least wide enough for its words); its height depends on the width alone.
pub fn draw_close_mic(ui: &mut Ui, tokens: &Tokens, width: f32, left: bool) {
    let k = width / W;
    let small = FontId::proportional(12.0);
    let word = |text: &str| {
        ui.painter()
            .layout_no_wrap(text.to_string(), small.clone(), tokens.text)
            .size()
    };
    let (screen_word, keys_word, mic_word) = (
        word("Screen"),
        word("Keyboard"),
        word("Mic about 2 cm away"),
    );
    let text_h = screen_word.y;
    let keys_w = (150.0 * k).max(keys_word.x + 8.0);
    let keys_h = (52.0 * k).max(keys_word.y + 8.0);
    let grille_w = (34.0 * k).max(16.0);
    let deck_w = keys_w + 2.0 * (grille_w + 10.0);
    let mic_r = (12.0 * k).max(MIN_NOW_R);
    let block_w = width
        .max(deck_w + 2.0 * (screen_word.x + 8.0))
        .max(mic_word.x + 4.0);
    let screen_h = (6.0 * k).max(4.0);
    let deck_top = text_h + 4.0;
    let deck_h = keys_h + 16.0;
    let block_h = deck_top + deck_h + 2.0 * mic_r + 4.0 + text_h + 2.0;
    let (block, resp) = ui.allocate_exact_size(vec2(block_w, block_h), Sense::hover());
    let side_word = if left { "left" } else { "right" };
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Image,
            true,
            format!("Laptop from above: the mic about 2 cm from the {side_word} speaker"),
        )
    });
    let p = ui.painter_at(block);
    let mid = block.center().x;
    let o = block.min;

    // Screen edge at the top, with its name beside it.
    let screen = Rect::from_center_size(pos2(mid, o.y + text_h / 2.0), vec2(deck_w, screen_h));
    p.rect_filled(screen, CornerRadius::same(3), tokens.text_muted);
    p.text(
        pos2(screen.right() + 6.0, screen.center().y),
        Align2::LEFT_CENTER,
        "Screen",
        small.clone(),
        tokens.text,
    );
    // The deck: keyboard in the middle, a grille either side.
    let deck = Rect::from_min_size(
        pos2(mid - deck_w / 2.0, o.y + deck_top),
        vec2(deck_w, deck_h),
    );
    p.rect(
        deck,
        CornerRadius::same(6),
        tokens.surface_card,
        Stroke::new(1.5, tokens.text_muted),
        StrokeKind::Inside,
    );
    let keys = Rect::from_center_size(deck.center(), vec2(keys_w, keys_h));
    p.rect(
        keys,
        CornerRadius::same(4),
        tokens.surface_input,
        Stroke::new(1.0, tokens.border),
        StrokeKind::Inside,
    );
    p.text(
        keys.center(),
        Align2::CENTER_CENTER,
        "Keyboard",
        small.clone(),
        tokens.text_muted,
    );
    let mut mic_at = deck.center();
    for (is_left, sign) in [(true, -1.0f32), (false, 1.0)] {
        let c = pos2(
            mid + sign * (keys_w / 2.0 + 5.0 + grille_w / 2.0),
            deck.center().y,
        );
        let g = Rect::from_center_size(c, vec2(grille_w, keys_h));
        let on = is_left == left;
        let (fill, edge) = if on {
            (tokens.accent_tint, Stroke::new(2.0, tokens.accent))
        } else {
            (tokens.surface_card, Stroke::new(1.0, tokens.border))
        };
        p.rect(g, CornerRadius::same(4), fill, edge, StrokeKind::Inside);
        // Grille holes.
        let dot = if on { tokens.accent } else { tokens.text_muted };
        let step = (keys_h / 6.0).max(5.0);
        let mut y = g.top() + step;
        while y < g.bottom() - step / 2.0 {
            for dx in [-0.22f32, 0.22] {
                p.circle_filled(pos2(c.x + dx * grille_w, y), 1.3, dot);
            }
            y += step;
        }
        // The side's letter outside the deck, level with its grille.
        let (at, align) = if is_left {
            (pos2(deck.left() - 6.0, c.y), Align2::RIGHT_CENTER)
        } else {
            (pos2(deck.right() + 6.0, c.y), Align2::LEFT_CENTER)
        };
        p.text(
            at,
            align,
            if is_left { "L" } else { "R" },
            FontId::proportional(13.0),
            if on { tokens.text } else { tokens.text_muted },
        );
        if on {
            mic_at = pos2(c.x, deck.bottom() + mic_r + 4.0);
        }
    }
    // The mic just in front of the highlighted grille, pointing at it.
    p.line_segment(
        [mic_at - vec2(0.0, mic_r), mic_at - vec2(0.0, mic_r + 4.0)],
        Stroke::new(1.5, tokens.accent),
    );
    p.circle(
        mic_at,
        mic_r,
        tokens.accent,
        Stroke::new(2.0, tokens.accent_on),
    );
    paint_mic(&p, mic_at, mic_r, tokens.accent_on);
    let label_x = mic_at.x.clamp(
        block.left() + mic_word.x / 2.0,
        block.right() - mic_word.x / 2.0,
    );
    p.text(
        pos2(label_x, mic_at.y + mic_r + 2.0),
        Align2::CENTER_TOP,
        "Mic about 2 cm away",
        small,
        tokens.text,
    );
}

/// One row saying what the three kinds of spot in the drawing look like.
pub fn draw_legend(ui: &mut Ui, tokens: &Tokens) {
    let small = FontId::proportional(12.0);
    let (row, _) =
        ui.allocate_exact_size(vec2(ui.available_width().min(300.0), 20.0), Sense::hover());
    let p = ui.painter_at(row);
    let mut x = row.min.x;
    for (kind, label, gap) in [
        (Key::Now, "This spot", 100.0),
        (Key::Done, "Measured", 96.0),
        (Key::Todo, "Still to do", 0.0),
    ] {
        let c = pos2(x + 9.0, row.center().y);
        match kind {
            Key::Now => {
                p.circle_filled(c, 9.0, tokens.accent);
                paint_mic(&p, c, 9.0, tokens.accent_on);
            }
            Key::Done => {
                p.circle(c, 9.0, tokens.surface_input, Stroke::new(1.5, tokens.ok));
                paint_check(&p, c, 0.8, tokens.ok);
            }
            Key::Todo => {
                p.circle(
                    c,
                    9.0,
                    tokens.surface_card,
                    Stroke::new(1.5, tokens.text_muted),
                );
            }
        }
        p.text(
            pos2(x + 24.0, row.center().y),
            Align2::LEFT_CENTER,
            label,
            small.clone(),
            tokens.text,
        );
        x += gap;
    }
}

enum Key {
    Now,
    Done,
    Todo,
}

/// Where a spot sits: around its ear, forward toward the screen (up); the
/// centre-of-head spot is the middle of the head.
fn spot_pos(head: Pos2, head_r: f32, s: &Spot) -> Pos2 {
    let per_cm = head_r / HEAD_R_CM;
    match s.ear {
        Ear::Centre => head,
        Ear::Left | Ear::Right => {
            let side = if s.ear == Ear::Left { -1.0 } else { 1.0 };
            pos2(
                head.x + side * (head_r + s.out_cm * per_cm),
                head.y - s.forward_cm * per_cm,
            )
        }
    }
}

fn paint_check(p: &egui::Painter, c: Pos2, k: f32, color: Color32) {
    let s = Stroke::new(2.0, color);
    let m = c + vec2(-1.5 * k, 4.0 * k);
    p.line_segment([c + vec2(-4.5 * k, 0.5 * k), m], s);
    p.line_segment([m, c + vec2(5.0 * k, -4.0 * k)], s);
}

/// A microphone in a marker of radius `r`: a wide capsule head, the U-shaped holder
/// around its lower half, a short stem and a flat foot. The holder is what keeps it
/// from reading as "!" at the smallest size.
fn paint_mic(p: &egui::Painter, c: Pos2, r: f32, color: Color32) {
    let s = Stroke::new((0.14 * r).max(1.4), color);
    let at = |x: f32, y: f32| c + vec2(x * r, y * r);
    let capsule = Rect::from_min_max(at(-0.27, -0.72), at(0.27, 0.14));
    p.add(
        RectShape::filled(capsule, CornerRadius::same((0.27 * r).ceil() as u8), color)
            .with_round_to_pixels(false),
    );
    // Holder: two short arms joined by a half circle under the capsule.
    let (half, mid, arm) = (0.52, -0.13, -0.27);
    let mut cradle = vec![at(-half, arm)];
    cradle.extend((0..=12).map(|i| {
        let (sin, cos) = (std::f32::consts::PI * (1.0 - i as f32 / 12.0)).sin_cos();
        at(half * cos, mid + half * sin)
    }));
    cradle.push(at(half, arm));
    p.line(cradle, s);
    p.line_segment([at(0.0, mid + half), at(0.0, 0.70)], s);
    p.line_segment([at(-0.36, 0.70), at(0.36, 0.70)], s);
}

/// The head is the only coordinate system needed. A seat index selects a recording,
/// without suggesting the physical arrangement of a sofa or room.
pub(crate) fn stereo(
    ui: &mut Ui,
    t: &Tokens,
    width: f32,
    seats: usize,
    marks: &Marks<'_>,
) -> Option<usize> {
    let mut picked = None;
    let h = if width < 150. { 78. } else { 105. };
    let (area, _) = ui.allocate_exact_size(vec2(width, h), Sense::hover());
    let p = ui.painter_at(area);
    let mut c = area.center();
    if seats > 1 {
        c.y -= 18.;
    }
    let radius = if seats == 1 {
        (width * 0.26).min(42.)
    } else {
        (h - 45.) * 0.45
    };
    crate::views::chrome::setup::draw_head(&p, c, radius, t);
    if seats == 1 {
        for (i, x) in [-1., 0., 1.].iter().enumerate() {
            let pos = c + vec2(x * (radius + 3.), 0.);
            let button = Rect::from_center_size(pos, vec2(28., 28.));
            let active = marks.current == i;
            let done = marks.done.get(i).copied().unwrap_or(false);
            let color = if active {
                t.accent
            } else if done {
                t.ok
            } else {
                t.surface_input
            };
            p.circle(pos, 13., color, Stroke::new(1., t.text_muted));
            p.text(
                pos,
                Align2::CENTER_CENTER,
                i + 1,
                FontId::proportional(14.),
                if active || done { t.accent_on } else { t.text },
            );
            if marks.clickable {
                let r = ui.interact(button, ui.make_persistent_id(("ear", i)), Sense::click());
                r.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Spot {}", i + 1))
                });
                if r.clicked() {
                    picked = Some(i);
                }
            }
        }
    } else {
        p.circle_filled(c, 5., t.accent);
        let field = Rect::from_min_size(pos2(area.left(), area.bottom() - 32.), vec2(width, 32.));
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(field));
        if !marks.clickable {
            child.disable();
        }
        egui::ComboBox::from_id_salt("seat-selector")
            .width(width)
            .truncate()
            .selected_text(format!("Seat {} of {seats}", marks.current + 1))
            .show_ui(&mut child, |ui| {
                for (i, &done) in marks.done.iter().enumerate() {
                    let label = format!("Seat {}{}", i + 1, if done { " ✓" } else { "" });
                    if ui.selectable_label(i == marks.current, label).clicked() {
                        picked = Some(i);
                    }
                }
            })
            .response
            .widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::ComboBox, marks.clickable, "Listening seat")
            });
    }
    picked
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spots::{LAPTOP_SPOTS, LEGACY_LAPTOP_SPOTS};
    use egui::Shape;

    /// The old 8-spot drawing (reopened sessions) keeps its labels and markers
    /// apart too, at all three drawing sizes and with any spot lit.
    #[test]
    fn saved_eight_spot_drawing_never_overlaps() {
        for width in [130.0, 170.0, 240.0] {
            for current in 0..LEGACY_LAPTOP_SPOTS.len() {
                // The app's fonts, which take effect on the frame after they are set.
                let mut fonts = false;
                let mut h = egui_kittest::Harness::builder()
                    .with_size(vec2(600.0, 400.0))
                    .build_ui(move |ui| {
                        if !std::mem::replace(&mut fonts, true) {
                            crate::theme::install_fonts(ui.ctx());
                            return;
                        }
                        let marks = Marks {
                            current,
                            done: &[false; 8],
                            clickable: true,
                        };
                        draw(ui, &Tokens::dark(), width, &LEGACY_LAPTOP_SPOTS, &marks);
                    });
                h.run_steps(2);
                let mut words = Vec::new();
                let mut circles = Vec::new();
                for s in &h.output().shapes {
                    match &s.shape {
                        // An empty text (a control named only for screen readers) covers nothing.
                        Shape::Text(t) if t.galley.text().is_empty() => {}
                        Shape::Text(t) => words.push((
                            t.galley.text().to_string(),
                            t.galley.mesh_bounds.translate(t.pos.to_vec2()),
                        )),
                        Shape::Circle(c) => circles.push((c.center, c.radius)),
                        _ => {}
                    }
                }
                circles.sort_by(|a, b| b.1.total_cmp(&a.1));
                let markers = &circles[1..];
                assert_eq!(markers.len(), 8);
                let at = format!("width {width}, spot {}", current + 1);
                for (i, (w, r)) in words.iter().enumerate() {
                    for (v, q) in &words[i + 1..] {
                        assert!(!r.intersects(*q), "{at}: {w:?} overlaps {v:?}");
                    }
                    for &(c, radius) in markers {
                        let own = c.distance(r.center()) < 2.0;
                        assert!(
                            own || r.clamp(c).distance(c) >= radius,
                            "{at}: {w:?} {r:?} overlaps the marker at {c:?}"
                        );
                    }
                }
                for (i, a) in markers.iter().enumerate() {
                    for b in &markers[i + 1..] {
                        assert!(a.0.distance(b.0) >= a.1 + b.1, "{at}: {a:?} on {b:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn left_of_picture_is_listener_left() {
        let head = pos2(150.0, 132.0);
        let r = HEAD_R_CM * PX_PER_CM;
        let left = spot_pos(head, r, &LAPTOP_SPOTS[0]);
        let right = spot_pos(head, r, &LAPTOP_SPOTS[1]);
        let centre = spot_pos(head, r, &LAPTOP_SPOTS[2]);
        assert!(
            left.x < right.x,
            "left-ear spot x={left_x} must be left of right-ear spot x={right_x}",
            left_x = left.x,
            right_x = right.x
        );
        assert!(
            left.x < centre.x && centre.x < right.x,
            "centre spot x={centre_x} must be between the ears",
            centre_x = centre.x
        );
        assert_eq!(centre, head, "the centre spot is the middle of the head");
    }
}
