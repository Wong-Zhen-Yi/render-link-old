#![allow(dead_code)]

//! The launcher's colours, fonts and egui style.

use std::sync::Arc;

use eframe::egui::{self, Color32, CornerRadius, FontFamily, FontId, Stroke, TextStyle};

pub const BG: Color32 = Color32::from_rgb(15, 17, 19);
pub const RAIL: Color32 = Color32::from_rgb(20, 22, 25);
pub const PANEL: Color32 = Color32::from_rgb(24, 27, 31);
pub const RAISED: Color32 = Color32::from_rgb(29, 32, 37);
pub const HOVER: Color32 = Color32::from_rgb(37, 42, 49);
pub const LINE: Color32 = Color32::from_rgb(38, 42, 48);
pub const LINE_STRONG: Color32 = Color32::from_rgb(64, 71, 82);
/// Interactive control boundaries (inputs, switches, inactive buttons) that
/// meet WCAG 1.4.11 >= 3:1 non-text contrast against dark surfaces.
pub const CONTROL_BORDER: Color32 = Color32::from_rgb(96, 105, 118);
pub const TEXT: Color32 = Color32::from_rgb(231, 233, 236);
pub const MUTED: Color32 = Color32::from_rgb(164, 171, 180);
pub const FAINT: Color32 = Color32::from_rgb(138, 146, 156);
/// Dimmer placeholder text for empty inputs so hints never look pre-filled.
pub const PLACEHOLDER: Color32 = Color32::from_rgb(104, 112, 124);
/// Used only for things that can be clicked. Status has its own colours.
pub const ACCENT: Color32 = Color32::from_rgb(122, 167, 255);
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(148, 186, 255);
pub const ACCENT_INK: Color32 = Color32::from_rgb(13, 22, 38);
pub const ACCENT_SOFT: Color32 = Color32::from_rgb(30, 39, 54);
pub const SELECTED_FILL: Color32 = Color32::from_rgb(34, 50, 77);
pub const SCRIM: Color32 = Color32::from_black_alpha(150);
pub const GREEN: Color32 = Color32::from_rgb(95, 211, 148);
pub const GREEN_SOFT: Color32 = Color32::from_rgb(29, 49, 42);
pub const AMBER: Color32 = Color32::from_rgb(242, 184, 75);
pub const AMBER_SOFT: Color32 = Color32::from_rgb(51, 43, 29);
pub const RED: Color32 = Color32::from_rgb(255, 122, 114);
pub const RED_SOFT: Color32 = Color32::from_rgb(54, 32, 33);

const SEMIBOLD: &str = "semibold";

pub fn regular(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

pub fn semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(SEMIBOLD.into()))
}

pub fn mono(size: f32) -> FontId {
    FontId::new(size, FontFamily::Monospace)
}

pub fn apply(ctx: &egui::Context) {
    fonts(ctx);
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Heading, semibold(17.0)),
            (TextStyle::Body, regular(13.0)),
            (TextStyle::Button, regular(13.0)),
            (TextStyle::Small, regular(11.5)),
            (TextStyle::Monospace, mono(12.0)),
        ]
        .into();
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.interact_size.y = 28.0;

        let v = &mut style.visuals;
        v.dark_mode = true;
        v.panel_fill = BG;
        v.window_fill = PANEL;
        v.window_stroke = Stroke::new(1.0, LINE_STRONG);
        v.window_corner_radius = CornerRadius::same(12);
        v.menu_corner_radius = CornerRadius::same(8);
        v.extreme_bg_color = BG;
        v.faint_bg_color = RAISED;
        v.code_bg_color = RAISED;
        v.weak_text_color = Some(MUTED);
        v.error_fg_color = RED;
        v.warn_fg_color = AMBER;
        v.hyperlink_color = ACCENT;
        v.selection.bg_fill = Color32::from_rgb(44, 67, 104);
        v.selection.stroke = Stroke::new(1.0, ACCENT);

        let radius = CornerRadius::same(7);
        let w = &mut v.widgets;
        for (state, fill, line) in [
            (&mut w.noninteractive, PANEL, LINE),
            (&mut w.inactive, RAISED, CONTROL_BORDER),
            (&mut w.hovered, HOVER, FAINT),
            (&mut w.active, HOVER, ACCENT),
            (&mut w.open, HOVER, CONTROL_BORDER),
        ] {
            state.bg_fill = fill;
            state.weak_bg_fill = fill;
            state.bg_stroke = Stroke::new(1.0, line);
            state.fg_stroke.color = TEXT;
            state.corner_radius = radius;
            state.expansion = 0.0;
        }
    });
}

/// Uses the desktop's own interface font where it is in a usual place, and
/// egui's built-in font everywhere else.
fn fonts(ctx: &egui::Context) {
    // Regular and semibold files of one family.
    const PAIRS: &[(&str, &str)] = &[
        (
            "C:\\Windows\\Fonts\\segoeui.ttf",
            "C:\\Windows\\Fonts\\seguisb.ttf",
        ),
        (
            "/System/Library/Fonts/SFNS.ttf",
            "/System/Library/Fonts/SFNS.ttf",
        ),
        (
            "/usr/share/fonts/truetype/ubuntu/Ubuntu-R.ttf",
            "/usr/share/fonts/truetype/ubuntu/Ubuntu-M.ttf",
        ),
        (
            "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/truetype/noto/NotoSans-SemiBold.ttf",
        ),
        (
            "/usr/share/fonts/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/noto/NotoSans-SemiBold.ttf",
        ),
        (
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        ),
    ];
    let mut fonts = egui::FontDefinitions::default();
    let mut heavy = fonts.families[&FontFamily::Proportional].clone();
    if let Some((text, bold)) = PAIRS
        .iter()
        .find_map(|(text, bold)| Some((std::fs::read(text).ok()?, std::fs::read(bold).ok())))
    {
        let data = |bytes| Arc::new(egui::FontData::from_owned(bytes));
        fonts.font_data.insert("system".into(), data(text));
        if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
            family.insert(0, "system".into());
        }
        heavy.insert(0, "system".into());
        if let Some(bold) = bold {
            fonts.font_data.insert("system-bold".into(), data(bold));
            heavy.insert(0, "system-bold".into());
        }
    }
    fonts
        .families
        .insert(FontFamily::Name(SEMIBOLD.into()), heavy);
    // macOS SFNS lacks some UI symbols like ⌘ (U+2318); append Apple Symbols as
    // a fallback so shortcut badges render crisply instead of missing-glyph boxes.
    if let Ok(symbols) = std::fs::read("/System/Library/Fonts/Apple Symbols.ttf") {
        fonts.font_data.insert(
            "apple-symbols".into(),
            Arc::new(egui::FontData::from_owned(symbols)),
        );
        for family in [
            FontFamily::Proportional,
            FontFamily::Monospace,
            FontFamily::Name(SEMIBOLD.into()),
        ] {
            if let Some(list) = fonts.families.get_mut(&family) {
                list.push("apple-symbols".into());
            }
        }
    }
    ctx.set_fonts(fonts);
}
