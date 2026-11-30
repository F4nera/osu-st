//! Catppuccin Mocha theme and font setup for the manager.
//!
//! egui's bundled fonts do not contain every glyph used by the UI (for example
//! `●`), which shows up as empty rectangles. Windows ships Segoe UI and Segoe UI
//! Symbol, so they are added as fallbacks. The bundled fonts stay primary, so
//! the layout does not change.

use std::path::PathBuf;

use eframe::egui;

// Catppuccin Mocha palette: https://catppuccin.com/palette
pub const RED: egui::Color32 = egui::Color32::from_rgb(0xf3, 0x8b, 0xa8);
pub const PEACH: egui::Color32 = egui::Color32::from_rgb(0xfa, 0xb3, 0x87);
pub const GREEN: egui::Color32 = egui::Color32::from_rgb(0xa6, 0xe3, 0xa1);
pub const BLUE: egui::Color32 = egui::Color32::from_rgb(0x89, 0xb4, 0xfa);
pub const LAVENDER: egui::Color32 = egui::Color32::from_rgb(0xb4, 0xbe, 0xfe);
pub const TEXT: egui::Color32 = egui::Color32::from_rgb(0xcd, 0xd6, 0xf4);
pub const SUBTEXT1: egui::Color32 = egui::Color32::from_rgb(0xba, 0xc2, 0xde);
pub const SUBTEXT0: egui::Color32 = egui::Color32::from_rgb(0xa6, 0xad, 0xc8);
pub const OVERLAY0: egui::Color32 = egui::Color32::from_rgb(0x6c, 0x70, 0x86);
pub const SURFACE2: egui::Color32 = egui::Color32::from_rgb(0x58, 0x5b, 0x70);
pub const SURFACE1: egui::Color32 = egui::Color32::from_rgb(0x45, 0x47, 0x5a);
pub const SURFACE0: egui::Color32 = egui::Color32::from_rgb(0x31, 0x32, 0x44);
pub const BASE: egui::Color32 = egui::Color32::from_rgb(0x1e, 0x1e, 0x2e);
pub const MANTLE: egui::Color32 = egui::Color32::from_rgb(0x18, 0x18, 0x25);
pub const CRUST: egui::Color32 = egui::Color32::from_rgb(0x11, 0x11, 0x1b);

/// Applies the Catppuccin Mocha style and installs the glyph fallbacks.
pub fn apply(ctx: &egui::Context) {
    install_fonts(ctx);
    ctx.set_theme(egui::ThemePreference::Dark);

    ctx.all_styles_mut(|style| {
        style.visuals = mocha();

        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(10.0, 4.0);
        style.spacing.interact_size.y = 24.0;
        style.spacing.scroll.bar_width = 10.0;

        style
            .text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
        style
            .text_styles
            .insert(egui::TextStyle::Button, egui::FontId::proportional(14.0));
        style
            .text_styles
            .insert(egui::TextStyle::Small, egui::FontId::proportional(11.5));
        style
            .text_styles
            .insert(egui::TextStyle::Heading, egui::FontId::proportional(20.0));
        style
            .text_styles
            .insert(egui::TextStyle::Monospace, egui::FontId::monospace(12.5));
    });
}

fn mocha() -> egui::Visuals {
    let mut visuals = egui::Visuals::dark();
    let radius = egui::CornerRadius::same(6);

    visuals.dark_mode = true;
    visuals.override_text_color = Some(TEXT);
    visuals.weak_text_color = Some(SUBTEXT0);
    visuals.panel_fill = BASE;
    visuals.window_fill = BASE;
    visuals.extreme_bg_color = CRUST;
    visuals.text_edit_bg_color = Some(CRUST);
    visuals.code_bg_color = MANTLE;
    visuals.faint_bg_color = MANTLE;
    visuals.hyperlink_color = BLUE;
    visuals.warn_fg_color = PEACH;
    visuals.error_fg_color = RED;
    visuals.window_stroke = egui::Stroke::new(1.0, SURFACE1);
    visuals.window_corner_radius = egui::CornerRadius::same(10);
    visuals.menu_corner_radius = egui::CornerRadius::same(8);
    visuals.window_shadow = egui::epaint::Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: egui::Color32::from_black_alpha(160),
    };
    visuals.popup_shadow = egui::epaint::Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: egui::Color32::from_black_alpha(140),
    };
    visuals.selection = egui::style::Selection {
        bg_fill: egui::Color32::from_rgba_unmultiplied(0x89, 0xb4, 0xfa, 80),
        stroke: egui::Stroke::new(1.0, BLUE),
    };
    visuals.striped = false;

    visuals.widgets.noninteractive = egui::style::WidgetVisuals {
        bg_fill: SURFACE0,
        weak_bg_fill: SURFACE0,
        bg_stroke: egui::Stroke::new(1.0, SURFACE1),
        corner_radius: radius,
        fg_stroke: egui::Stroke::new(1.0, TEXT),
        expansion: 0.0,
    };
    visuals.widgets.inactive = egui::style::WidgetVisuals {
        bg_fill: SURFACE0,
        weak_bg_fill: SURFACE0,
        bg_stroke: egui::Stroke::new(1.0, SURFACE1),
        corner_radius: radius,
        fg_stroke: egui::Stroke::new(1.0, SUBTEXT1),
        expansion: 0.0,
    };
    visuals.widgets.hovered = egui::style::WidgetVisuals {
        bg_fill: SURFACE1,
        weak_bg_fill: SURFACE1,
        bg_stroke: egui::Stroke::new(1.0, SURFACE2),
        corner_radius: radius,
        fg_stroke: egui::Stroke::new(1.0, TEXT),
        expansion: 1.0,
    };
    visuals.widgets.active = egui::style::WidgetVisuals {
        bg_fill: SURFACE2,
        weak_bg_fill: SURFACE2,
        bg_stroke: egui::Stroke::new(1.0, OVERLAY0),
        corner_radius: radius,
        fg_stroke: egui::Stroke::new(1.0, TEXT),
        expansion: 1.0,
    };
    visuals.widgets.open = egui::style::WidgetVisuals {
        bg_fill: SURFACE1,
        weak_bg_fill: SURFACE1,
        bg_stroke: egui::Stroke::new(1.0, BLUE),
        corner_radius: radius,
        fg_stroke: egui::Stroke::new(1.0, TEXT),
        expansion: 0.0,
    };

    visuals
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();

    // Windows' Segoe UI matches the native osu!-style look and covers
    // Cyrillic. It becomes the primary proportional font; the bundled fonts
    // stay as fallbacks so nothing turns into placeholder boxes.
    if let Some(data) = read_windows_font("segoeui.ttf") {
        fonts
            .font_data
            .insert("segoe-ui".to_owned(), std::sync::Arc::new(data));
        let mut proportional = vec!["segoe-ui".to_owned()];
        proportional.extend(
            fonts
                .families
                .get(&egui::FontFamily::Proportional)
                .cloned()
                .unwrap_or_default(),
        );
        fonts
            .families
            .insert(egui::FontFamily::Proportional, proportional);
    }

    // Segoe UI Symbol covers geometric shapes such as `●` and `→`.
    if let Some(data) = read_windows_font("seguisym.ttf") {
        fonts
            .font_data
            .insert("segoe-ui-symbol".to_owned(), std::sync::Arc::new(data));
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .push("segoe-ui-symbol".to_owned());
        }
    }

    ctx.set_fonts(fonts);
}

fn read_windows_font(file: &str) -> Option<egui::FontData> {
    #[cfg(windows)]
    {
        let root = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let bytes = std::fs::read(root.join("Fonts").join(file)).ok()?;
        Some(egui::FontData::from_owned(bytes))
    }
    #[cfg(not(windows))]
    {
        let _ = file;
        None
    }
}
