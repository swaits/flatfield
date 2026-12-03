//! The Measure screen's drawing: you, seen from above, facing the laptop
//! screen, with the listening spots at each ear and the middle of your head
//! to scale.
//!
//! Seen from above with the laptop at the top of the picture (in front of you),
//! the person's left ear is on the left, so the ears are lettered "L" and "R".

use crate::spots::{Ear, Spot};
use crate::theme::Tokens;
use egui::{
    Align2, Color32, CornerRadius, FontId, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2, pos2,
    vec2,
};

/// Centre of the head, in design units.
fn head_center() -> Pos2 {
    pos2(150.0, 132.0)
}

/// Y of the laptop screen strip centre, in design units (screen y grows downward).
fn laptop_y() -> f32 {
    26.0
}

/// Drawing size in design units (px at `k` = 1).
const W: f32 = 300.0;
const H: f32 = 196.0;
/// Pixels per centimetre.
const PX_PER_CM: f32 = 5.2;
const HEAD_R_CM: f32 = 8.4;
/// Size of the drawing for a width.
#[must_use]
pub fn block_size(width: f32) -> Vec2 {
    vec2(width, H * width / W)
}

/// What the picture shows about each spot.
pub struct Marks<'a> {
    pub current: usize,
    pub done: &'a [bool],
    /// Spots can be clicked (not while measuring).
    pub clickable: bool,
}

/// Draw the block; returns a clicked spot.
pub fn draw(
    ui: &mut Ui,
    tokens: &Tokens,
    width: f32,
    spots: &[Spot],
    marks: &Marks,
) -> Option<usize> {
    let (block, _) = ui.allocate_exact_size(block_size(width), Sense::hover());
    let k = width / W;
    let origin = block.min;
    let at = |x: f32, y: f32| origin + vec2(x * k, y * k);
    let p = ui.painter_at(block);
    let muted = Stroke::new(1.5, tokens.text_muted);
    let small = FontId::proportional(12.0);

    // Laptop at the top: the screen edge farthest from you, then the keyboard nearest you.
    let keys = Rect::from_min_max(at(65.0, 32.0), at(235.0, 60.0));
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
    let screen = Rect::from_min_max(at(65.0, laptop_y() - 3.0), at(235.0, laptop_y() + 3.0));
    p.rect_filled(screen, CornerRadius::same(3), tokens.text_muted);
    p.text(
        at(150.0, 4.0),
        Align2::CENTER_TOP,
        "Screen",
        small.clone(),
        tokens.text,
    );

    // "Forward" arrow along the left edge, pointing up at the screen.
    let (a0, a1) = (at(14.0, 120.0), at(14.0, 76.0));
    p.line_segment([a0, a1], muted);
    p.line_segment([a1, a1 + vec2(-4.0 * k, 6.0 * k)], muted);
    p.line_segment([a1, a1 + vec2(4.0 * k, 6.0 * k)], muted);
    p.text(
        at(4.0, 124.0),
        Align2::LEFT_TOP,
        "forward",
        small.clone(),
        tokens.text_muted,
    );

    // Head: outline, nose toward the screen, an "L"/"R" at each ear.
    let hc = at(head_center().x, head_center().y);
    let r = HEAD_R_CM * PX_PER_CM * k;
    p.circle(hc, r, tokens.surface_card, Stroke::new(1.5, tokens.text));
    let nose = [
        hc + vec2(-6.0 * k, -(r - 1.0)),
        hc + vec2(0.0, -(r + 9.0 * k)),
        hc + vec2(6.0 * k, -(r - 1.0)),
    ];
    p.line_segment([nose[0], nose[1]], Stroke::new(1.5, tokens.text));
    p.line_segment([nose[1], nose[2]], Stroke::new(1.5, tokens.text));
    // Seen from above, facing the screen: the left ear is on the left.
    for (side, letter) in [(-1.0f32, "L"), (1.0, "R")] {
        p.text(
            hc + vec2(side * (r - 22.0 * k), 0.0),
            Align2::CENTER_CENTER,
            letter,
            FontId::proportional(13.0),
            tokens.text,
        );
    }

    // The spots, at their real places around each ear.
    let mut clicked = None;
    for (i, s) in spots.iter().enumerate() {
        let c = spot_pos(hc, r, k, s);
        let current = i == marks.current;
        let done = marks.done.get(i).copied().unwrap_or(false);
        let radius = if current { 14.0 * k } else { 9.0 * k };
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
            paint_mic(&p, c, k, tokens.accent_on);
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
                paint_check(&p, c, k, tokens.ok);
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

/// One row saying what the three kinds of spot in the drawing look like.
pub fn draw_legend(ui: &mut Ui, tokens: &Tokens) {
    let small = FontId::proportional(12.0);
    let (row, _) = ui.allocate_exact_size(vec2(300.0, 20.0), Sense::hover());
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
                paint_mic(&p, c, 0.65, tokens.accent_on);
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
fn spot_pos(head: Pos2, head_r: f32, k: f32, s: &Spot) -> Pos2 {
    match s.ear {
        Ear::Centre => head,
        Ear::Left | Ear::Right => {
            let side = if s.ear == Ear::Left { -1.0 } else { 1.0 };
            pos2(
                head.x + side * (head_r + s.out_cm * PX_PER_CM * k),
                head.y - s.forward_cm * PX_PER_CM * k,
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

fn paint_mic(p: &egui::Painter, c: Pos2, k: f32, color: Color32) {
    let body = Rect::from_center_size(c + vec2(0.0, -2.5 * k), vec2(6.0 * k, 10.0 * k));
    p.rect_filled(body, CornerRadius::same((3.0 * k).round() as u8), color);
    let s = Stroke::new(1.5, color);
    p.line_segment([c + vec2(0.0, 4.0 * k), c + vec2(0.0, 8.0 * k)], s);
    p.line_segment([c + vec2(-3.5 * k, 8.0 * k), c + vec2(3.5 * k, 8.0 * k)], s);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spots::LAPTOP_SPOTS;

    #[test]
    fn left_of_picture_is_listener_left() {
        let head = head_center();
        let r = HEAD_R_CM * PX_PER_CM;
        let left = spot_pos(head, r, 1.0, &LAPTOP_SPOTS[0]);
        let right = spot_pos(head, r, 1.0, &LAPTOP_SPOTS[1]);
        let centre = spot_pos(head, r, 1.0, &LAPTOP_SPOTS[2]);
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
        assert!(
            laptop_y() < head.y,
            "laptop y={laptop} must be above head y={head}",
            laptop = laptop_y(),
            head = head.y
        );
    }
}
