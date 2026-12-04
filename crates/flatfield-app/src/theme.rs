//! Studio Graphite design tokens, typography, and `egui::Visuals`/`Style` mapping.
//!
//! Source of truth: `docs/ui-tokens.md`.

use egui::{
    Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Shadow, Stroke,
    Style, TextStyle, Vec2, Visuals,
    style::{Selection, WidgetVisuals, Widgets},
};

/// Spacing scale (4 px base).
pub const SPACE_BASE: f32 = 4.0;
pub const SPACE_XS: f32 = 8.0;
pub const SPACE_SM: f32 = 12.0;
pub const SPACE_MD: f32 = 16.0;
pub const SPACE_LG: f32 = 24.0;
pub const SPACE_XL: f32 = 32.0;

pub const CARD_PADDING: f32 = 24.0;
pub const CARD_GUTTER: f32 = 16.0;

/// Corner radii.
pub const RADIUS_CARD: u8 = 8;
pub const RADIUS_CHIP: u8 = 6;
pub const RADIUS_PILL: u8 = 255;

/// Layout geometry.
pub const RAIL_WIDTH: f32 = 272.0;
pub const RAIL_COLLAPSED_WIDTH: f32 = 64.0;
pub const RAIL_COLLAPSE_BREAKPOINT: f32 = 1100.0;
pub const BOTTOM_BAR_HEIGHT: f32 = 72.0;
pub const PRIMARY_BTN_MIN_WIDTH: f32 = 180.0;
pub const PRIMARY_BTN_HEIGHT: f32 = 44.0;
pub const MIN_HIT_TARGET: f32 = 28.0;

/// Theme mode selection: follows OS preference or forces dark/light.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeMode {
    #[default]
    Auto,
    Dark,
    Light,
}

impl ThemeMode {
    /// Resolve dark vs light given an optional OS theme preference.
    /// Defaults to dark when the OS preference is unavailable (`docs/ui-brief.md` §2).
    #[must_use]
    pub fn is_dark(self, system_theme: Option<egui::Theme>) -> bool {
        match self {
            Self::Dark => true,
            Self::Light => false,
            Self::Auto => !matches!(system_theme, Some(egui::Theme::Light)),
        }
    }
}

/// Complete Studio Graphite color palette for one theme polarity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tokens {
    pub dark_mode: bool,
    pub bg: Color32,
    pub surface_rail: Color32,
    pub surface_card: Color32,
    pub surface_input: Color32,
    pub border: Color32,
    pub text: Color32,
    pub text_muted: Color32,
    pub accent: Color32,
    pub accent_on: Color32,
    pub accent_text: Color32,
    pub accent_tint: Color32,
    pub ok: Color32,
    pub warn: Color32,
    pub danger: Color32,
    pub data_measured: Color32,
    pub data_target: Color32,
    pub data_predicted: Color32,
    pub data_verified: Color32,
    pub data_band: Color32,
    /// Chart grid lines (docs/charts.md §5).
    pub data_grid: Color32,
    /// Shade of a region the correction treats differently ("can't lift", "broad only").
    pub data_region: Color32,
    /// 45° hatch over the "can't lift" region.
    pub data_hatch: Color32,
    /// Band between the measured spots' lowest and highest curve.
    pub data_spread: Color32,
    /// Fill of the correction lane.
    pub data_lane: Color32,
    pub data_channels: [Color32; 6],
}

impl Tokens {
    #[must_use]
    pub fn dark() -> Self {
        let accent = Color32::from_rgb(0xF5, 0xB5, 0x2E);
        Self {
            dark_mode: true,
            bg: Color32::from_rgb(0x17, 0x16, 0x19),
            surface_rail: Color32::from_rgb(0x1F, 0x1E, 0x21),
            surface_card: Color32::from_rgb(0x1C, 0x1B, 0x1E),
            surface_input: Color32::from_rgb(0x23, 0x22, 0x25),
            border: Color32::from_rgb(0x3A, 0x38, 0x3C),
            text: Color32::from_rgb(0xF4, 0xF2, 0xEE),
            text_muted: Color32::from_rgb(0x8C, 0x89, 0x8C),
            accent,
            accent_on: Color32::from_rgb(0x17, 0x16, 0x19),
            accent_text: accent,
            accent_tint: Color32::from_rgb(0x3E, 0x33, 0x1C),
            ok: Color32::from_rgb(0x4A, 0xDE, 0x80),
            warn: accent,
            danger: Color32::from_rgb(0xEF, 0x44, 0x44),
            data_measured: Color32::from_rgb(0xA1, 0x9E, 0xA3),
            data_target: Color32::from_rgba_unmultiplied(0xF4, 0xF2, 0xEE, 204),
            data_predicted: accent,
            data_verified: Color32::from_rgb(0x5A, 0xB8, 0xF0),
            data_band: Color32::from_rgba_unmultiplied(0xF5, 0xB5, 0x2E, 31),
            data_grid: Color32::from_rgb(0x2C, 0x2B, 0x2F),
            data_region: Color32::from_rgba_unmultiplied(0xFF, 0xFF, 0xFF, 9),
            data_hatch: Color32::from_rgba_unmultiplied(0xF4, 0xF2, 0xEE, 26),
            data_spread: Color32::from_rgba_unmultiplied(0xA1, 0x9E, 0xA3, 56),
            data_lane: Color32::from_rgba_unmultiplied(0xF5, 0xB5, 0x2E, 71),
            data_channels: [
                Color32::from_rgb(0xF5, 0xB5, 0x2E),
                Color32::from_rgb(0x5A, 0xB8, 0xF0),
                Color32::from_rgb(0xC0, 0x84, 0xFC),
                Color32::from_rgb(0x4A, 0xDE, 0x80),
                Color32::from_rgb(0xF4, 0x72, 0xB6),
                Color32::from_rgb(0xA3, 0xA3, 0xA3),
            ],
        }
    }

    #[must_use]
    pub fn light() -> Self {
        let accent = Color32::from_rgb(0xE9, 0xA3, 0x20);
        let accent_text = Color32::from_rgb(0xB7, 0x79, 0x0F);
        Self {
            dark_mode: false,
            bg: Color32::from_rgb(0xFB, 0xFA, 0xF8),
            surface_rail: Color32::from_rgb(0xF4, 0xF2, 0xEE),
            surface_card: Color32::from_rgb(0xFF, 0xFF, 0xFF),
            surface_input: Color32::from_rgb(0xFF, 0xFF, 0xFF),
            border: Color32::from_rgb(0xDD, 0xD9, 0xD2),
            text: Color32::from_rgb(0x17, 0x16, 0x1A),
            text_muted: Color32::from_rgb(0x6B, 0x67, 0x70),
            accent,
            accent_on: Color32::from_rgb(0x17, 0x16, 0x1A),
            accent_text,
            accent_tint: Color32::from_rgb(0xFB, 0xEF, 0xD3),
            ok: Color32::from_rgb(0x16, 0xA3, 0x4A),
            warn: accent_text,
            danger: Color32::from_rgb(0xDC, 0x26, 0x26),
            data_measured: Color32::from_rgb(0x7E, 0x7A, 0x84),
            data_target: Color32::from_rgba_unmultiplied(0x17, 0x16, 0x1A, 199),
            data_predicted: accent_text,
            data_verified: Color32::from_rgb(0x25, 0x63, 0xEB),
            data_band: Color32::from_rgba_unmultiplied(0xB7, 0x79, 0x0F, 26),
            data_grid: Color32::from_rgb(0xEE, 0xEB, 0xE6),
            data_region: Color32::from_rgba_unmultiplied(0x00, 0x00, 0x00, 8),
            data_hatch: Color32::from_rgba_unmultiplied(0x17, 0x16, 0x1A, 23),
            data_spread: Color32::from_rgba_unmultiplied(0x7E, 0x7A, 0x84, 51),
            data_lane: Color32::from_rgba_unmultiplied(0xB7, 0x79, 0x0F, 61),
            data_channels: [
                Color32::from_rgb(0xB7, 0x79, 0x0F),
                Color32::from_rgb(0x25, 0x63, 0xEB),
                Color32::from_rgb(0x7E, 0x22, 0xCE),
                Color32::from_rgb(0x16, 0xA3, 0x4A),
                Color32::from_rgb(0xBE, 0x18, 0x5D),
                Color32::from_rgb(0x52, 0x52, 0x52),
            ],
        }
    }

    #[must_use]
    pub fn for_dark(dark: bool) -> Self {
        if dark { Self::dark() } else { Self::light() }
    }
}

/// Custom text styles defined in `docs/ui-tokens.md`.
#[must_use]
pub fn heading_style() -> TextStyle {
    TextStyle::Name("heading".into())
}

#[must_use]
pub fn readout_style() -> TextStyle {
    TextStyle::Name("readout".into())
}

#[must_use]
pub fn readout_xl_style() -> TextStyle {
    TextStyle::Name("readout_xl".into())
}

fn semibold_family() -> FontFamily {
    FontFamily::Name("semibold".into())
}

fn mono_light_family() -> FontFamily {
    FontFamily::Name("mono_light".into())
}

/// Install bundled OFL-1.1 Inter and JetBrains Mono font families.
/// Rasterize every glyph the screens use, once, at start-up: the first frame
/// of each screen would otherwise pay for it (SPEC: no slow first frame).
pub fn warm_glyphs(ctx: &egui::Context) {
    let text: String = (' '..='~').chain("—–−·…×✓°µ±≈→↓←↑•".chars()).collect();
    let digits = "0123456789.,-+% ".to_string();
    // Sizes include the charts' (docs/charts.md): ticks, labels, header numbers.
    let styles = [
        (FontFamily::Proportional, vec![11.0, 12.0, 13.0, 14.0]),
        (semibold_family(), vec![11.0, 12.0, 13.0, 14.0, 18.0, 28.0]),
        (
            FontFamily::Monospace,
            vec![10.0, 11.0, 12.0, 14.0, 15.4, 18.0, 18.2, 22.0, 26.0],
        ),
    ];
    ctx.fonts_mut(|f| {
        for (family, sizes) in &styles {
            for &size in sizes {
                let id = FontId::new(size, family.clone());
                f.layout_no_wrap(text.clone(), id, Color32::WHITE);
            }
        }
        f.layout_no_wrap(
            digits,
            FontId::new(96.0, mono_light_family()),
            Color32::WHITE,
        );
    });
}

pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(
        "inter_regular".to_owned(),
        FontData::from_static(include_bytes!("../assets/fonts/Inter-Regular.ttf")).into(),
    );
    fonts.font_data.insert(
        "inter_semibold".to_owned(),
        FontData::from_static(include_bytes!("../assets/fonts/Inter-SemiBold.ttf")).into(),
    );
    fonts.font_data.insert(
        "jb_mono_regular".to_owned(),
        FontData::from_static(include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf")).into(),
    );
    fonts.font_data.insert(
        "jb_mono_light".to_owned(),
        FontData::from_static(include_bytes!("../assets/fonts/JetBrainsMono-Light.ttf")).into(),
    );

    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, "inter_regular".to_owned());
    fonts
        .families
        .entry(FontFamily::Monospace)
        .or_default()
        .insert(0, "jb_mono_regular".to_owned());
    fonts.families.insert(
        semibold_family(),
        vec!["inter_semibold".to_owned(), "inter_regular".to_owned()],
    );
    fonts.families.insert(
        mono_light_family(),
        vec!["jb_mono_light".to_owned(), "jb_mono_regular".to_owned()],
    );

    ctx.set_fonts(fonts);
}

/// Build `egui::Visuals` strictly from `Tokens`.
#[must_use]
pub fn build_visuals(t: &Tokens) -> Visuals {
    let mut v = if t.dark_mode {
        Visuals::dark()
    } else {
        Visuals::light()
    };

    let radius = CornerRadius::same(RADIUS_CARD);
    let hover_bg = if t.dark_mode {
        Color32::from_rgb(0x2A, 0x29, 0x2D)
    } else {
        Color32::from_rgb(0xF3, 0xF1, 0xEC)
    };
    let hover_border = if t.dark_mode {
        Color32::from_rgb(0x52, 0x4F, 0x55)
    } else {
        Color32::from_rgb(0xBD, 0xB8, 0xAF)
    };

    v.dark_mode = t.dark_mode;
    // One text-drawing setting for both themes: egui clears every cached text layout
    // and glyph when it changes, so a theme switch would lay out the whole screen in
    // one frame (40-80 ms on a loaded laptop) instead of reusing it (about 4 ms).
    v.text_options.color_transfer_function =
        egui::epaint::FontColorTransferFunction::DARK_MODE_DEFAULT;
    v.panel_fill = t.bg;
    v.window_fill = t.surface_card;
    v.faint_bg_color = t.surface_rail;
    v.extreme_bg_color = t.surface_input;
    v.window_stroke = Stroke::new(1.0, t.border);
    v.window_corner_radius = radius;
    v.menu_corner_radius = radius;
    v.window_shadow = if t.dark_mode {
        Shadow {
            offset: [0, 4],
            blur: 12,
            spread: 0,
            color: Color32::from_black_alpha(90),
        }
    } else {
        Shadow::NONE
    };
    v.popup_shadow = v.window_shadow;
    v.override_text_color = Some(t.text);
    v.hyperlink_color = t.accent_text;
    v.warn_fg_color = t.warn;
    v.error_fg_color = t.danger;
    v.selection = Selection {
        bg_fill: t.accent,
        stroke: Stroke::new(1.0, t.accent_on),
    };
    v.widgets = Widgets {
        noninteractive: WidgetVisuals {
            bg_fill: t.surface_card,
            weak_bg_fill: t.surface_card,
            bg_stroke: Stroke::new(1.0, t.border),
            corner_radius: radius,
            fg_stroke: Stroke::new(1.0, t.text),
            expansion: 0.0,
        },
        inactive: WidgetVisuals {
            bg_fill: t.surface_input,
            weak_bg_fill: t.surface_input,
            bg_stroke: Stroke::new(1.0, t.border),
            corner_radius: radius,
            fg_stroke: Stroke::new(1.0, t.text),
            expansion: 0.0,
        },
        hovered: WidgetVisuals {
            bg_fill: hover_bg,
            weak_bg_fill: hover_bg,
            bg_stroke: Stroke::new(1.0, hover_border),
            corner_radius: radius,
            fg_stroke: Stroke::new(1.0, t.text),
            expansion: 0.0,
        },
        active: WidgetVisuals {
            bg_fill: t.accent_tint,
            weak_bg_fill: t.accent_tint,
            bg_stroke: Stroke::new(1.0, t.accent),
            corner_radius: radius,
            fg_stroke: Stroke::new(1.0, t.text),
            expansion: 0.0,
        },
        open: WidgetVisuals {
            bg_fill: t.surface_input,
            weak_bg_fill: t.surface_input,
            bg_stroke: Stroke::new(1.0, t.accent),
            corner_radius: radius,
            fg_stroke: Stroke::new(1.0, t.text),
            expansion: 0.0,
        },
    };
    v
}

/// Build `egui::Style` (spacing, radii, type sizes) from `Tokens`.
#[must_use]
pub fn build_style(t: &Tokens) -> Style {
    let mut style = Style {
        visuals: build_visuals(t),
        ..Style::default()
    };

    style
        .text_styles
        .insert(TextStyle::Heading, FontId::new(28.0, semibold_family()));
    style
        .text_styles
        .insert(heading_style(), FontId::new(18.0, semibold_family()));
    style
        .text_styles
        .insert(TextStyle::Body, FontId::new(14.0, FontFamily::Proportional));
    style.text_styles.insert(
        TextStyle::Button,
        FontId::new(14.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Small,
        FontId::new(12.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Monospace,
        FontId::new(14.0, FontFamily::Monospace),
    );
    style
        .text_styles
        .insert(readout_style(), FontId::new(18.0, FontFamily::Monospace));
    style
        .text_styles
        .insert(readout_xl_style(), FontId::new(96.0, mono_light_family()));

    style.spacing.item_spacing = Vec2::new(SPACE_SM, SPACE_XS);
    style.spacing.button_padding = Vec2::new(SPACE_SM, 6.0);
    style.spacing.interact_size = Vec2::new(MIN_HIT_TARGET, MIN_HIT_TARGET);
    style.spacing.window_margin = Margin::same(CARD_PADDING as i8);
    style.spacing.combo_height = 240.0;
    style.interaction.selectable_labels = false;

    style
}

/// Apply the resolved theme tokens to `ctx` and return them.
pub fn apply_theme(ctx: &egui::Context, mode: ThemeMode) -> Tokens {
    let sys_theme = ctx.input(|i| i.raw.system_theme);
    let dark = mode.is_dark(sys_theme);
    let theme = if dark {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    };
    let tokens = Tokens::for_dark(dark);
    let style = std::sync::Arc::new(build_style(&tokens));
    ctx.set_theme(theme);
    ctx.set_style_of(theme, style);
    tokens
}

/// Apply the resolved theme tokens to both `ui` (for the current frame) and its `Context`.
pub fn apply_theme_to_ui(ui: &mut egui::Ui, mode: ThemeMode) -> Tokens {
    let tokens = apply_theme(ui.ctx(), mode);
    ui.set_style(build_style(&tokens));
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_mode_respects_os_preference_with_dark_default() {
        assert!(ThemeMode::Auto.is_dark(None));
        assert!(ThemeMode::Auto.is_dark(Some(egui::Theme::Dark)));
        assert!(!ThemeMode::Auto.is_dark(Some(egui::Theme::Light)));
        assert!(ThemeMode::Dark.is_dark(Some(egui::Theme::Light)));
        assert!(!ThemeMode::Light.is_dark(Some(egui::Theme::Dark)));
    }

    #[test]
    fn dark_and_light_tokens_match_spec() {
        let dark = Tokens::dark();
        assert_eq!(dark.bg, Color32::from_rgb(0x17, 0x16, 0x19));
        assert_eq!(dark.accent, Color32::from_rgb(0xF5, 0xB5, 0x2E));
        assert_eq!(dark.danger, Color32::from_rgb(0xEF, 0x44, 0x44));

        let light = Tokens::light();
        assert_eq!(light.bg, Color32::from_rgb(0xFB, 0xFA, 0xF8));
        assert_eq!(light.accent_text, Color32::from_rgb(0xB7, 0x79, 0x0F));
        assert_eq!(light.danger, Color32::from_rgb(0xDC, 0x26, 0x26));
    }

    #[test]
    fn labels_are_not_text_selectable_in_any_theme() {
        assert!(!build_style(&Tokens::dark()).interaction.selectable_labels);
        assert!(!build_style(&Tokens::light()).interaction.selectable_labels);
        let ctx = egui::Context::default();
        for mode in [ThemeMode::Dark, ThemeMode::Light] {
            apply_theme(&ctx, mode);
            assert!(!ctx.global_style().interaction.selectable_labels);
        }
    }

    #[test]
    fn style_has_all_required_text_sizes() {
        let style = build_style(&Tokens::dark());
        assert_eq!(style.text_styles[&TextStyle::Heading].size, 28.0);
        assert_eq!(style.text_styles[&heading_style()].size, 18.0);
        assert_eq!(style.text_styles[&TextStyle::Body].size, 14.0);
        assert_eq!(style.text_styles[&TextStyle::Small].size, 12.0);
        assert_eq!(style.text_styles[&readout_style()].size, 18.0);
        assert_eq!(style.text_styles[&readout_xl_style()].size, 96.0);
        assert!(style.spacing.interact_size.y >= MIN_HIT_TARGET);
    }
}
