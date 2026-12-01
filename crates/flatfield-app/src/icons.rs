//! Simple monochrome line icons painted with `egui::Painter` so they scale cleanly
//! and stay free of external icon fonts or platform dependencies.

use crate::theme::Tokens;
use egui::{Color32, Pos2, Rect, Stroke, Vec2, pos2, vec2};

/// Wizard step identifiers matching `docs/ui-brief.md` §3.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepKind {
    Scenario,
    Devices,
    Check,
    Level,
    Measure,
    Review,
    Export,
    Verify,
}

impl StepKind {
    pub const ALL: [Self; 8] = [
        Self::Scenario,
        Self::Devices,
        Self::Check,
        Self::Level,
        Self::Measure,
        Self::Review,
        Self::Export,
        Self::Verify,
    ];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Scenario => "Scenario",
            Self::Devices => "Devices",
            Self::Check => "Check",
            Self::Level => "Level",
            Self::Measure => "Measure",
            Self::Review => "Review",
            Self::Export => "Export",
            Self::Verify => "Verify",
        }
    }

    #[must_use]
    pub const fn enabled_in_m1(self) -> bool {
        matches!(self, Self::Devices | Self::Level | Self::Measure)
    }
}

/// Paint the Flatfield logo icon (waveform inside a rounded square frame).
pub fn paint_brand_mark(ui: &mut egui::Ui, size: f32, stroke_color: Color32, accent: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), egui::Sense::hover());
    let p = ui.painter();
    p.rect_stroke(
        rect.shrink(1.0),
        4.0,
        Stroke::new(1.5, stroke_color),
        egui::StrokeKind::Inside,
    );
    let c = rect.center();
    let w = rect.width() * 0.28;
    let h = rect.height() * 0.22;
    let pts = [
        pos2(c.x - w, c.y),
        pos2(c.x - w * 0.45, c.y - h),
        pos2(c.x, c.y + h * 0.7),
        pos2(c.x + w * 0.45, c.y - h * 0.4),
        pos2(c.x + w, c.y),
    ];
    p.line(pts.to_vec(), Stroke::new(1.6, accent));
}

/// Paint a step indicator in the left rail (check circle, active ring, or muted ring).
pub fn paint_step_indicator(
    ui: &mut egui::Ui,
    size: f32,
    active: bool,
    completed: bool,
    enabled: bool,
    tokens: &Tokens,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), egui::Sense::hover());
    let p = ui.painter();
    let c = rect.center();
    let r = size * 0.36;

    if completed {
        p.circle_stroke(c, r, Stroke::new(1.5, tokens.ok));
        let check = [
            pos2(c.x - r * 0.45, c.y + r * 0.05),
            pos2(c.x - r * 0.10, c.y + r * 0.40),
            pos2(c.x + r * 0.50, c.y - r * 0.35),
        ];
        p.line(check.to_vec(), Stroke::new(1.6, tokens.ok));
    } else if active {
        p.circle_stroke(c, r, Stroke::new(1.6, tokens.accent));
        p.circle_filled(c, r * 0.42, tokens.accent);
    } else {
        let color = if enabled {
            tokens.text_muted
        } else {
            tokens.text_muted.gamma_multiply(0.55)
        };
        p.circle_stroke(c, r, Stroke::new(1.25, color));
    }
}

/// Paint a small filled status LED dot (`ok` / `warn` / `muted`).
pub fn paint_status_dot(ui: &mut egui::Ui, diameter: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(diameter, diameter), egui::Sense::hover());
    ui.painter()
        .circle_filled(rect.center(), diameter * 0.5, color);
}

/// Paint the square stop glyph inside the **Stop sound** button.
pub fn paint_stop_glyph(painter: &egui::Painter, rect: Rect, color: Color32) {
    let inner = Rect::from_center_size(
        rect.center(),
        Vec2::splat(rect.width().min(rect.height()) * 0.55),
    );
    painter.rect_filled(inner, 2.0, color);
}

/// Paint a warning triangle with an exclamation mark.
pub fn paint_warn_glyph(ui: &mut egui::Ui, size: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), egui::Sense::hover());
    let p = ui.painter();
    let c = rect.center();
    let r = size * 0.42;
    let top = pos2(c.x, c.y - r * 0.9);
    let left = pos2(c.x - r * 0.95, c.y + r * 0.8);
    let right = pos2(c.x + r * 0.95, c.y + r * 0.8);
    p.line(vec![top, right, left, top], Stroke::new(1.6, color));
    p.line_segment(
        [pos2(c.x, c.y - r * 0.35), pos2(c.x, c.y + r * 0.25)],
        Stroke::new(1.6, color),
    );
    p.circle_filled(pos2(c.x, c.y + r * 0.52), 1.0, color);
}

/// Paint a small sun or crescent icon for the theme toggle.
pub fn paint_theme_glyph(
    painter: &egui::Painter,
    center: Pos2,
    size: f32,
    dark: bool,
    color: Color32,
) {
    let r = size * 0.32;
    if dark {
        // Sun icon when currently in dark mode (click switches to light).
        painter.circle_stroke(center, r * 0.62, Stroke::new(1.4, color));
        for i in 0..8 {
            let a = i as f32 * std::f32::consts::FRAC_PI_4;
            let (s, c) = a.sin_cos();
            painter.line_segment(
                [
                    pos2(center.x + c * r * 0.95, center.y + s * r * 0.95),
                    pos2(center.x + c * r * 1.32, center.y + s * r * 1.32),
                ],
                Stroke::new(1.3, color),
            );
        }
    } else {
        // Moon icon when currently in light mode (click switches to dark).
        painter.circle_stroke(center, r * 0.95, Stroke::new(1.4, color));
        painter.circle_filled(
            pos2(center.x + r * 0.35, center.y - r * 0.25),
            r * 0.45,
            color,
        );
    }
}
