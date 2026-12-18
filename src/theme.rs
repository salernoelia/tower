//! Quiet monochrome look: system UI font, neutral greys, no accent colour.

use eframe::egui::{self, Color32, CornerRadius, FontFamily, FontId, Stroke, TextStyle};
use std::sync::Arc;

#[derive(Clone, Copy)]
pub struct Palette {
    pub canvas: Color32,
    pub panel: Color32,
    pub tile: Color32,
    pub hover: Color32,
    pub text: Color32,
    pub weak: Color32,
    pub faint: Color32,
    pub strong: Color32,
    pub danger: Color32,
}

pub const LIGHT: Palette = Palette {
    canvas: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    panel: Color32::from_rgb(0xF3, 0xF3, 0xF2),
    tile: Color32::from_rgb(0xE9, 0xE9, 0xE8),
    hover: Color32::from_rgb(0xE4, 0xE4, 0xE3),
    text: Color32::from_rgb(0x1C, 0x1C, 0x1B),
    weak: Color32::from_rgb(0x80, 0x80, 0x7E),
    faint: Color32::from_rgb(0xB8, 0xB8, 0xB6),
    strong: Color32::from_rgb(0x0A, 0x0A, 0x0A),
    danger: Color32::from_rgb(0xB4, 0x3A, 0x2E),
};

pub const DARK: Palette = Palette {
    canvas: Color32::from_rgb(0x15, 0x15, 0x15),
    panel: Color32::from_rgb(0x1D, 0x1D, 0x1D),
    tile: Color32::from_rgb(0x26, 0x26, 0x26),
    hover: Color32::from_rgb(0x2C, 0x2C, 0x2C),
    text: Color32::from_rgb(0xE6, 0xE6, 0xE4),
    weak: Color32::from_rgb(0x8C, 0x8C, 0x8A),
    faint: Color32::from_rgb(0x52, 0x52, 0x50),
    strong: Color32::from_rgb(0xF5, 0xF5, 0xF3),
    danger: Color32::from_rgb(0xE0, 0x6C, 0x5C),
};

pub fn palette(ctx: &egui::Context) -> Palette {
    if ctx.style().visuals.dark_mode {
        DARK
    } else {
        LIGHT
    }
}

fn system_font() -> Option<Vec<u8>> {
    let candidates: &[&str] = if cfg!(target_os = "macos") {
        &["/System/Library/Fonts/SFNS.ttf", "/System/Library/Fonts/HelveticaNeue.ttc"]
    } else if cfg!(target_os = "windows") {
        &["C:\\Windows\\Fonts\\segoeui.ttf"]
    } else {
        &[
            "/usr/share/fonts/truetype/inter/Inter-Regular.ttf",
            "/usr/share/fonts/opentype/inter/Inter-Regular.otf",
            "/usr/share/fonts/inter/Inter-Regular.otf",
            "/usr/share/fonts/cantarell/Cantarell-VF.otf",
            "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        ]
    };
    candidates.iter().find_map(|p| std::fs::read(p).ok())
}

pub fn install(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    if let Some(bytes) = system_font() {
        fonts
            .font_data
            .insert("system".into(), Arc::new(egui::FontData::from_owned(bytes)));
        if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
            family.insert(0, "system".into());
        }
    }
    ctx.set_fonts(fonts);

    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Small, FontId::proportional(11.0)),
            (TextStyle::Body, FontId::proportional(13.0)),
            (TextStyle::Button, FontId::proportional(13.0)),
            (TextStyle::Heading, FontId::proportional(18.0)),
            (TextStyle::Monospace, FontId::monospace(12.0)),
        ]
        .into();
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(10.0, 4.0);
        style.spacing.interact_size.y = 24.0;
        style.spacing.menu_margin = egui::Margin::same(6);
        style.spacing.window_margin = egui::Margin::same(20);
        style.interaction.selectable_labels = false;
        style.spacing.scroll = egui::style::ScrollStyle {
            foreground_color: false,
            ..egui::style::ScrollStyle::floating()
        };
        style.animation_time = 0.08;
    });

    ctx.set_visuals_of(egui::Theme::Light, visuals(false));
    ctx.set_visuals_of(egui::Theme::Dark, visuals(true));
}

fn visuals(dark: bool) -> egui::Visuals {
    let p = if dark { DARK } else { LIGHT };
    let mut v = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    v.override_text_color = Some(p.text);
    v.panel_fill = p.canvas;
    v.window_fill = p.canvas;
    v.extreme_bg_color = p.tile;
    v.faint_bg_color = p.panel;
    v.code_bg_color = p.panel;
    v.hyperlink_color = p.text;
    v.warn_fg_color = p.danger;
    v.error_fg_color = p.danger;
    v.window_stroke = Stroke::new(1.0_f32, p.hover);
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.window_shadow = egui::Shadow {
        offset: [0, 8],
        blur: 28,
        spread: 0,
        color: Color32::from_black_alpha(if dark { 110 } else { 38 }),
    };
    v.popup_shadow = egui::Shadow {
        offset: [0, 4],
        blur: 16,
        spread: 0,
        color: Color32::from_black_alpha(if dark { 90 } else { 28 }),
    };
    v.selection.bg_fill = if dark {
        Color32::from_gray(0x44)
    } else {
        Color32::from_gray(0xD4)
    };
    v.selection.stroke = Stroke::new(1.0_f32, p.strong);
    v.text_cursor.stroke = Stroke::new(1.5_f32, p.strong);
    v.slider_trailing_fill = true;
    v.handle_shape = egui::style::HandleShape::Circle;

    let radius = CornerRadius::same(6);
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = p.canvas;
    w.noninteractive.weak_bg_fill = p.canvas;
    w.noninteractive.bg_stroke = Stroke::new(1.0_f32, p.hover);
    w.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.text);
    w.noninteractive.corner_radius = radius;

    w.inactive.bg_fill = p.tile;
    w.inactive.weak_bg_fill = p.tile;
    w.inactive.bg_stroke = Stroke::NONE;
    w.inactive.fg_stroke = Stroke::new(1.0_f32, p.text);
    w.inactive.corner_radius = radius;

    w.hovered.bg_fill = p.hover;
    w.hovered.weak_bg_fill = p.hover;
    w.hovered.bg_stroke = Stroke::NONE;
    w.hovered.fg_stroke = Stroke::new(1.0_f32, p.strong);
    w.hovered.corner_radius = radius;
    w.hovered.expansion = 0.0;

    w.active.bg_fill = p.faint;
    w.active.weak_bg_fill = p.faint;
    w.active.bg_stroke = Stroke::NONE;
    w.active.fg_stroke = Stroke::new(1.0_f32, p.strong);
    w.active.corner_radius = radius;
    w.active.expansion = 0.0;

    w.open.bg_fill = p.hover;
    w.open.weak_bg_fill = p.hover;
    w.open.bg_stroke = Stroke::NONE;
    w.open.corner_radius = radius;
    v
}
