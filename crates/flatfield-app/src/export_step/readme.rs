//! The saved README, drawn on the Export page.

use super::*;

/// One block of the README as the Export screen shows it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MdBlock {
    Space,
    Code(String),
    Title(String),
    Section(String),
    Subhead(String),
    Bullet(String),
    Para(String),
}

impl MdBlock {
    fn text(&self) -> Option<&str> {
        match self {
            Self::Space => None,
            Self::Code(t)
            | Self::Title(t)
            | Self::Section(t)
            | Self::Subhead(t)
            | Self::Bullet(t)
            | Self::Para(t) => Some(t),
        }
    }
}

/// Parse the Markdown instruction sheet into readable headings, bullet points,
/// numbered steps and code blocks, without raw Markdown clutter.
pub(crate) fn parse_readme(md: &str) -> Vec<MdBlock> {
    let mut blocks = Vec::new();
    let mut code_lines: Option<Vec<&str>> = None;
    for raw_line in md.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") {
            match code_lines.take() {
                Some(lines) => blocks.push(MdBlock::Code(lines.join("\n"))),
                None => code_lines = Some(Vec::new()),
            }
            continue;
        }
        if let Some(lines) = &mut code_lines {
            lines.push(trimmed);
            continue;
        }
        if trimmed.is_empty() {
            blocks.push(MdBlock::Space);
            continue;
        }
        let clean = strip_inline_markdown(trimmed);
        blocks.push(if let Some(h1) = clean.strip_prefix("# ") {
            MdBlock::Title(h1.to_string())
        } else if let Some(h3) = clean
            .strip_prefix("### ")
            .or_else(|| clean.strip_prefix("#### "))
        {
            MdBlock::Subhead(h3.to_string())
        } else if let Some(h2) = clean.strip_prefix("## ") {
            MdBlock::Section(h2.to_string())
        } else if let Some(bullet) = clean.strip_prefix("- ") {
            MdBlock::Bullet(bullet.to_string())
        } else {
            MdBlock::Para(clean)
        });
    }
    blocks
}

/// UI-thread time spent measuring README heights in one frame.
pub(crate) const README_MEASURE_BUDGET: Duration = Duration::from_millis(6);

/// Draw the parsed README. Blocks outside the visible area are skipped as plain
/// space of their measured height, so the text is laid out only where it shows.
/// Heights are measured once per width (fonts, not colours, decide them), off screen
/// and a few blocks per frame, so no frame lays out the whole README; nothing is drawn
/// until the first full set is known.
pub(crate) fn draw_readme(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    blocks: &[MdBlock],
    heights: &mut Option<(f32, Vec<f32>)>,
    measuring: &mut Option<(f32, Vec<f32>)>,
) {
    let width = ui.available_width();
    let current = heights
        .as_ref()
        .is_some_and(|(w, h)| (*w - width).abs() < 0.5 && h.len() == blocks.len());
    if current {
        *measuring = None;
    } else {
        measure_readme(ui, tokens, blocks, width, heights, measuring);
    }
    let Some((_, h)) = heights.as_ref().filter(|(_, h)| h.len() == blocks.len()) else {
        return;
    };
    let clip = ui.clip_rect();
    for (i, block) in blocks.iter().enumerate() {
        let top = ui.cursor().top();
        let h = h[i];
        if top > clip.bottom() || top + h < clip.top() {
            // Out of view: no layout, but its words stay readable to assistive
            // technology (an accesskit label over the space it takes).
            if let Some(text) = block.text() {
                let rect = egui::Rect::from_min_size(ui.cursor().min, vec2(width, h));
                ui.interact(
                    rect,
                    ui.scope_id().with(("readme", i)),
                    egui::Sense::hover(),
                )
                .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text));
            }
            ui.add_space(h);
            continue;
        }
        draw_block(ui, tokens, block);
    }
}

/// Lay out the next README blocks in an invisible child (same width and layout, so the
/// same heights) until the frame's budget is spent; store the set once complete.
pub(crate) fn measure_readme(
    ui: &mut egui::Ui,
    tokens: &Tokens,
    blocks: &[MdBlock],
    width: f32,
    heights: &mut Option<(f32, Vec<f32>)>,
    measuring: &mut Option<(f32, Vec<f32>)>,
) {
    let m = measuring.get_or_insert_with(|| (width, Vec::new()));
    if (m.0 - width).abs() >= 0.5 {
        *m = (width, Vec::new());
    }
    let start = Instant::now();
    let mut child = ui.new_child(
        UiBuilder::new()
            .max_rect(ui.available_rect_before_wrap())
            .layout(*ui.layout())
            .id_salt("readme-measure")
            .invisible(),
    );
    while let Some(block) = blocks.get(m.1.len()) {
        let top = child.cursor().top();
        draw_block(&mut child, tokens, block);
        m.1.push(child.cursor().top() - top);
        if start.elapsed() >= README_MEASURE_BUDGET {
            break;
        }
    }
    if m.1.len() == blocks.len() {
        *heights = measuring.take();
    }
    ui.ctx().request_repaint();
}

pub(crate) fn draw_block(ui: &mut egui::Ui, tokens: &Tokens, block: &MdBlock) {
    match block {
        MdBlock::Space => ui.add_space(4.0),
        MdBlock::Code(code) => {
            Frame::new()
                .fill(tokens.surface_input)
                .stroke(Stroke::new(1.0, tokens.border))
                .corner_radius(CornerRadius::same(RADIUS_CHIP))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        RichText::new(code)
                            .monospace()
                            .size(13.0)
                            .color(tokens.text),
                    );
                });
            ui.add_space(4.0);
        }
        MdBlock::Title(h1) => {
            ui.label(
                RichText::new(h1)
                    .text_style(heading_style())
                    .color(tokens.text),
            );
            ui.add_space(4.0);
        }
        MdBlock::Subhead(h3) => {
            ui.add_space(2.0);
            ui.label(RichText::new(h3).strong().color(tokens.text_muted));
        }
        MdBlock::Section(h2) => {
            // One section per app: a rule and an accent heading so it can be found.
            ui.add_space(SPACE_SM);
            ui.separator();
            ui.add_space(SPACE_XS);
            ui.label(
                RichText::new(h2)
                    .text_style(heading_style())
                    .color(tokens.accent_text),
            );
            ui.add_space(2.0);
        }
        MdBlock::Bullet(bullet) => {
            ui.horizontal_top(|ui| {
                ui.label(RichText::new("•").color(tokens.accent_text));
                ui.add(egui::Label::new(RichText::new(bullet).color(tokens.text)).wrap());
            });
        }
        MdBlock::Para(text) => {
            ui.add(egui::Label::new(RichText::new(text).color(tokens.text)).wrap());
        }
    }
}

pub(crate) fn strip_inline_markdown(s: &str) -> String {
    s.replace("**", "").replace('`', "")
}
