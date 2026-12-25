//! Visual identity: an original 16-colour, X68000-inspired dark palette with
//! bundled OFL pixel fonts. Everything is drawn by egui; no web runtime is used.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use eframe::egui::epaint::text::{HintingTarget, SmoothHinting};
use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Shadow, Stroke,
    TextStyle, Visuals,
};

use crate::config::ThemeName;

const DOTGOTHIC: &[u8] = include_bytes!("../assets/fonts/DotGothic16-Regular.ttf");
const SILKSCREEN: &[u8] = include_bytes!("../assets/fonts/Silkscreen-Regular.ttf");
const SILKSCREEN_BOLD: &[u8] = include_bytes!("../assets/fonts/Silkscreen-Bold.ttf");

const fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    pub bg: Color32,
    pub bg_deep: Color32,
    pub panel: Color32,
    pub panel_header: Color32,
    pub panel_column: Color32,
    pub panel_footer: Color32,
    pub row_hover: Color32,
    pub row_inactive_cursor: Color32,
    pub row_marked: Color32,
    pub line: Color32,
    pub line_dim: Color32,
    pub line_bright: Color32,
    pub text: Color32,
    pub text_muted: Color32,
    pub text_dim: Color32,
    pub accent: Color32,
    pub accent_soft: Color32,
    pub accent_deep: Color32,
    pub on_accent: Color32,
    pub mark: Color32,
    pub info: Color32,
    pub danger: Color32,
    pub shadow: Color32,
    pub folder: Color32,
    pub file: Color32,
    pub code: Color32,
    pub image: Color32,
    pub archive: Color32,
    pub media: Color32,
    pub symlink: Color32,
    pub other: Color32,
    pub modal_backdrop: Color32,
}

impl Palette {
    pub fn new(theme: ThemeName) -> Self {
        match theme {
            ThemeName::Mint => Self {
                bg: rgb(0x060B08),
                bg_deep: rgb(0x030604),
                panel: rgb(0x0A130D),
                panel_header: rgb(0x101E15),
                panel_column: rgb(0x0C1810),
                panel_footer: rgb(0x08110B),
                row_hover: rgb(0x14251A),
                row_inactive_cursor: rgb(0x12241A),
                row_marked: rgb(0x1D2114),
                line: rgb(0x2A4B36),
                line_dim: rgb(0x172C1F),
                line_bright: rgb(0x4D8A62),
                text: rgb(0xD6F3DD),
                text_muted: rgb(0x86B398),
                text_dim: rgb(0x4C775F),
                accent: rgb(0x8FFFB5),
                accent_soft: rgb(0x2E6E4A),
                accent_deep: rgb(0x0E3D24),
                on_accent: rgb(0x03150A),
                mark: rgb(0xFFC86B),
                info: rgb(0x76D7FF),
                danger: rgb(0xFF7C8E),
                shadow: Color32::from_black_alpha(150),
                folder: rgb(0xFFC86B),
                file: rgb(0xD6EADB),
                code: rgb(0x76D7FF),
                image: rgb(0xFF9FBC),
                archive: rgb(0xD7B8FF),
                media: rgb(0xA7F5A1),
                symlink: rgb(0x7DE7D5),
                other: rgb(0xA8B0AA),
                modal_backdrop: Color32::from_rgba_premultiplied(2, 5, 3, 205),
            },
            ThemeName::Amber => Self {
                bg: rgb(0x0B0803),
                bg_deep: rgb(0x050300),
                panel: rgb(0x130F07),
                panel_header: rgb(0x20180A),
                panel_column: rgb(0x1A1409),
                panel_footer: rgb(0x100C05),
                row_hover: rgb(0x2A2010),
                row_inactive_cursor: rgb(0x251C0E),
                row_marked: rgb(0x20200F),
                line: rgb(0x4F3D20),
                line_dim: rgb(0x2B2112),
                line_bright: rgb(0x8F6B34),
                text: rgb(0xF6E9CB),
                text_muted: rgb(0xC0A67B),
                text_dim: rgb(0x7E6A46),
                accent: rgb(0xFFC66D),
                accent_soft: rgb(0x745122),
                accent_deep: rgb(0x3B260B),
                on_accent: rgb(0x160D02),
                mark: rgb(0x8FFFB5),
                info: rgb(0x7DDBFF),
                danger: rgb(0xFF7C8E),
                shadow: Color32::from_black_alpha(150),
                folder: rgb(0xFFD58A),
                file: rgb(0xF1E1C2),
                code: rgb(0x7DDBFF),
                image: rgb(0xFFA7C0),
                archive: rgb(0xD8B8FF),
                media: rgb(0xA6F29C),
                symlink: rgb(0x7DE7D5),
                other: rgb(0xB9A98C),
                modal_backdrop: Color32::from_rgba_premultiplied(5, 3, 1, 205),
            },
            ThemeName::Sakura => Self {
                bg: rgb(0x0A0608),
                bg_deep: rgb(0x050203),
                panel: rgb(0x130B0F),
                panel_header: rgb(0x211319),
                panel_column: rgb(0x1A0F14),
                panel_footer: rgb(0x10080C),
                row_hover: rgb(0x2C1A22),
                row_inactive_cursor: rgb(0x27161D),
                row_marked: rgb(0x221B12),
                line: rgb(0x573242),
                line_dim: rgb(0x301B25),
                line_bright: rgb(0x9A5C75),
                text: rgb(0xF7E7EE),
                text_muted: rgb(0xC8A4B4),
                text_dim: rgb(0x876272),
                accent: rgb(0xFF9EC7),
                accent_soft: rgb(0x7B3D58),
                accent_deep: rgb(0x3C1B2A),
                on_accent: rgb(0x180811),
                mark: rgb(0xFFD37A),
                info: rgb(0x87E3FF),
                danger: rgb(0xFF7F86),
                shadow: Color32::from_black_alpha(150),
                folder: rgb(0xFFD37A),
                file: rgb(0xF5DFE8),
                code: rgb(0x87E3FF),
                image: rgb(0xFFB1D0),
                archive: rgb(0xD9B8FF),
                media: rgb(0xA9F0A4),
                symlink: rgb(0x7DE7D5),
                other: rgb(0xC0ACB5),
                modal_backdrop: Color32::from_rgba_premultiplied(4, 2, 3, 205),
            },
        }
    }
}

static ACTIVE_PIXELS_PER_POINT: AtomicU32 = AtomicU32::new(0x4000_0000);

fn snapped_font_size(size: f32, pixels_per_point: f32) -> f32 {
    if !pixels_per_point.is_finite() || pixels_per_point <= 0.1 {
        return size;
    }
    ((size * pixels_per_point).round() / pixels_per_point).max(1.0)
}

/// Keep glyphs on the physical pixel grid at the current display scale. On
/// Retina this leaves half-point sizes unchanged; on 1x displays it avoids
/// half-pixel sizes that make the pixel fonts look muddy.
pub fn set_active_pixels_per_point(pixels_per_point: f32) {
    let ppp = if pixels_per_point.is_finite() && pixels_per_point > 0.1 {
        pixels_per_point
    } else {
        1.0
    };
    ACTIVE_PIXELS_PER_POINT.store(ppp.to_bits(), Ordering::Relaxed);
}

fn snapped(size: f32) -> f32 {
    let ppp = f32::from_bits(ACTIVE_PIXELS_PER_POINT.load(Ordering::Relaxed));
    snapped_font_size(size, ppp)
}

pub fn display_font(size: f32) -> FontId {
    FontId::new(snapped(size), FontFamily::Name(Arc::from("display")))
}

pub fn display_bold_font(size: f32) -> FontId {
    FontId::new(snapped(size), FontFamily::Name(Arc::from("display-bold")))
}

pub fn mono_font(size: f32) -> FontId {
    FontId::new(snapped(size), FontFamily::Monospace)
}

pub fn body_font(size: f32) -> FontId {
    FontId::new(snapped(size), FontFamily::Proportional)
}

pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let body_tweak = eframe::egui::FontTweak {
        hinting: Some(true),
        hinting_target: HintingTarget::Smooth(SmoothHinting {
            light: false,
            symmetric_rendering: false,
            preserve_linear_metrics: false,
        }),
        subpixel_binning: Some(false),
        ..Default::default()
    };
    fonts.font_data.insert(
        "dotgothic".to_owned(),
        Arc::new(FontData::from_static(DOTGOTHIC).tweak(body_tweak)),
    );
    fonts.font_data.insert(
        "silkscreen".to_owned(),
        Arc::new(FontData::from_static(SILKSCREEN)),
    );
    fonts.font_data.insert(
        "silkscreen-bold".to_owned(),
        Arc::new(FontData::from_static(SILKSCREEN_BOLD)),
    );

    let proportional = fonts.families.entry(FontFamily::Proportional).or_default();
    proportional.insert(0, "dotgothic".to_owned());
    let monospace = fonts.families.entry(FontFamily::Monospace).or_default();
    monospace.insert(0, "dotgothic".to_owned());

    fonts.families.insert(
        FontFamily::Name(Arc::from("display")),
        vec!["silkscreen".to_owned(), "dotgothic".to_owned()],
    );
    fonts.families.insert(
        FontFamily::Name(Arc::from("display-bold")),
        vec![
            "silkscreen-bold".to_owned(),
            "silkscreen".to_owned(),
            "dotgothic".to_owned(),
        ],
    );

    ctx.set_fonts(fonts);
}

fn widget_style(
    mut style: egui::style::WidgetVisuals,
    fill: Color32,
    stroke: Color32,
    fg: Color32,
) -> egui::style::WidgetVisuals {
    style.bg_fill = fill;
    style.weak_bg_fill = fill;
    style.bg_stroke = Stroke::new(1.0, stroke);
    style.corner_radius = CornerRadius::ZERO;
    style.fg_stroke = Stroke::new(1.0, fg);
    style.expansion = 0.0;
    style
}

pub fn apply(ctx: &egui::Context, p: &Palette) {
    ctx.set_theme(egui::ThemePreference::Dark);

    let mut visuals = Visuals::dark();
    visuals.override_text_color = Some(p.text);
    visuals.panel_fill = p.bg;
    visuals.window_fill = p.panel;
    visuals.window_stroke = Stroke::new(1.0, p.accent);
    visuals.window_corner_radius = CornerRadius::ZERO;
    visuals.menu_corner_radius = CornerRadius::ZERO;
    visuals.window_shadow = Shadow {
        offset: [6, 6],
        blur: 0,
        spread: 0,
        color: p.shadow,
    };
    visuals.popup_shadow = Shadow {
        offset: [4, 4],
        blur: 0,
        spread: 0,
        color: p.shadow,
    };
    visuals.faint_bg_color = p.row_hover;
    visuals.extreme_bg_color = p.bg_deep;
    visuals.text_edit_bg_color = Some(p.bg_deep);
    visuals.selection.bg_fill = p.accent;
    visuals.selection.stroke = Stroke::new(1.0, p.on_accent);
    visuals.hyperlink_color = p.info;
    visuals.warn_fg_color = p.mark;
    visuals.error_fg_color = p.danger;
    visuals.window_highlight_topmost = true;

    let w = &mut visuals.widgets;
    w.noninteractive = widget_style(w.noninteractive, p.panel, p.line, p.text_muted);
    w.inactive = widget_style(w.inactive, p.panel_header, p.line, p.text);
    w.hovered = widget_style(w.hovered, p.accent_deep, p.accent, p.text);
    w.active = widget_style(w.active, p.accent, p.accent, p.on_accent);
    w.open = widget_style(w.open, p.panel_header, p.accent, p.text);

    ctx.global_style_mut(|style| {
        style.visuals = visuals.clone();
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.window_margin = egui::Margin::same(0);
        style.spacing.menu_margin = egui::Margin::same(4);
        style.spacing.scroll = egui::style::ScrollStyle::solid();
        style.text_styles.insert(TextStyle::Small, body_font(11.5));
        style.text_styles.insert(TextStyle::Body, body_font(14.0));
        style.text_styles.insert(TextStyle::Button, body_font(13.5));
        style
            .text_styles
            .insert(TextStyle::Heading, display_font(20.0));
        style
            .text_styles
            .insert(TextStyle::Monospace, mono_font(13.0));
        style.wrap_mode = Some(egui::TextWrapMode::Wrap);
        style.animation_time = 0.06;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_sizes_snap_to_physical_pixels() {
        assert_eq!(snapped_font_size(13.5, 2.0), 13.5);
        assert_eq!(snapped_font_size(13.5, 1.0), 14.0);
        assert_eq!(snapped_font_size(11.5, 2.0), 11.5);
        assert!((snapped_font_size(13.5, 1.25) - 13.6).abs() < 0.001);
        assert_eq!(snapped_font_size(12.5, 1.0), 13.0);
    }
}
