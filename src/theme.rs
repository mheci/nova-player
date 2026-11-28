//! Windows 11 Fluent styling: dark base, rounded corners, transparent panels for Mica.

use std::sync::Arc;

use egui::{Color32, CornerRadius, FontData, FontDefinitions, FontFamily, Margin, Stroke, Visuals};

/// Monochrome/Mica: near-white is the only emphasis; ERROR stays red for safety.
pub const ACCENT: Color32 = Color32::from_rgb(226, 226, 226);
pub const ERROR: Color32 = Color32::from_rgb(255, 110, 110);
pub const TEXT: Color32 = Color32::from_rgb(240, 240, 240);
pub const DIM: Color32 = Color32::from_rgb(160, 160, 160);
pub const PANEL: Color32 = Color32::from_rgba_premultiplied(28, 28, 28, 206);
pub const PANEL_OPAQUE: Color32 = Color32::from_rgb(26, 26, 26);
/// Layered frosted-HUD fills; these are alpha layers, not a backdrop blur.
/// The native backend paints a real downsampled video frame under these; keep
/// the base fill light enough that the blurred pixels remain visible.
pub const HUD_FILL: Color32 = Color32::from_rgba_premultiplied(17, 17, 17, 112);
pub const HUD_INNER: Color32 = Color32::from_rgba_premultiplied(18, 18, 18, 76);
pub const HUD_HIGHLIGHT: Color32 = Color32::from_rgba_premultiplied(44, 44, 44, 44);
pub const HUD_BORDER: Color32 = Color32::from_rgba_premultiplied(40, 40, 40, 40);
pub const HOVER: Color32 = Color32::from_rgba_premultiplied(18, 18, 18, 18);

// Compact layout metrics. Everything spacing-related in Nova reads from here so
// the OSC reserve can be derived instead of drifting from the painted strip.
pub const TITLEBAR_H: f32 = 40.0;
pub const MENUBAR_H: f32 = 28.0;
/// Top strip left free for the north resize handle; window buttons start below it.
pub const TITLEBAR_PAD_TOP: f32 = 7.0;
pub const TITLEBAR_PAD_LEFT: f32 = 12.0;
pub const TITLEBAR_PAD_RIGHT: f32 = 8.0;
pub const TITLEBAR_BUTTON_W: f32 = 36.0;
pub const TITLEBAR_BUTTON_H: f32 = 30.0;
pub const WINDOW_ICON_SIZE: f32 = 20.0;
/// Invisible frameless-edge resize grip (logical px).
pub const RESIZE_HANDLE: f32 = 7.0;
pub const PANEL_MARGIN: f32 = 6.0;
pub const ROW_GAP: f32 = 3.0;
pub const OSC_BUTTON_H: f32 = 26.0;
pub const OSC_ICON_W: f32 = 26.0;
pub const OSC_TIME_W: f32 = 44.0;
pub const OSC_VOLUME_W: f32 = 60.0;
pub const OSC_SPEED_W: f32 = 52.0;
pub const OSC_SLIDER_H: f32 = 16.0;
pub const OSC_CONTROL_H: f32 = 30.0;
pub const OSC_PAD_X: f32 = 10.0;
pub const OSC_PAD_Y: f32 = 8.0;
pub const OSC_BOTTOM_GAP: f32 = 12.0;
pub const OSC_ERROR_H: f32 = 20.0;
pub const OSC_ITEM_GAP: f32 = 4.0;
/// Wider separator between control groups inside the floating pill.
pub const OSC_GROUP_GAP: f32 = 12.0;
pub const MPV_ROW_H: f32 = 18.0;

/// Segoe Fluent Icons codepoints (Windows 11 native icon font).
pub mod icons {
    pub const PLAY: &str = "\u{e768}";
    pub const PAUSE: &str = "\u{e769}";
    pub const STOP: &str = "\u{e71a}";
    pub const PREV: &str = "\u{e892}";
    pub const NEXT: &str = "\u{e893}";
    pub const VOLUME: &str = "\u{e767}";
    pub const MUTE: &str = "\u{e74f}";
    pub const FULLSCREEN: &str = "\u{e740}";
    pub const RESTORE: &str = "\u{e73f}";
    pub const PLAYLIST: &str = "\u{e8fd}";
    pub const SETTINGS: &str = "\u{e713}";
    pub const ADD: &str = "\u{e710}";
    pub const CLOSE: &str = "\u{e8bb}";
    pub const MAXIMIZE: &str = "\u{e922}";
    pub const RESTORE_WINDOW: &str = "\u{e923}";
    pub const MINIMIZE: &str = "\u{e921}";
    pub const VIDEO: &str = "\u{e714}"; // film camera (SegoeIcons)
    pub const MUSIC: &str = "\u{e8d6}"; // music note (Segoe Fluent Icons)
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let mut add = |name: &str, path: &str| -> bool {
        match std::fs::read(path) {
            Ok(bytes) => {
                fonts
                    .font_data
                    .insert(name.to_owned(), Arc::new(FontData::from_owned(bytes)));
                true
            }
            Err(_) => false,
        }
    };
    // Native Windows text + icon fonts, with egui's defaults kept as fallback.
    let has_ui = add("segoe-ui", r"C:\Windows\Fonts\segoeui.ttf");
    let has_semibold = add("segoe-ui-semibold", r"C:\Windows\Fonts\seguisb.ttf");
    let has_icons = add("segoe-icons", r"C:\Windows\Fonts\SegoeIcons.ttf");
    if has_semibold {
        let mut family = vec!["segoe-ui-semibold".to_owned()];
        if has_ui {
            family.push("segoe-ui".to_owned());
        }
        fonts
            .families
            .insert(FontFamily::Name("segoe-ui-semibold".into()), family);
    }
    if has_ui {
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "segoe-ui".to_owned());
    }
    if has_icons {
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .push("segoe-icons".to_owned());
    }
    ctx.set_fonts(fonts);
}

/// Semibold title font; falls back to the regular UI face if Segoe UI Semibold
/// is unavailable. Only used after `install_fonts` has registered the family.
pub fn title_font() -> egui::FontId {
    egui::FontId::new(14.0, FontFamily::Name("segoe-ui-semibold".into()))
}

pub fn apply(ctx: &egui::Context) {
    install_fonts(ctx);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(ROW_GAP, ROW_GAP);
        style.spacing.button_padding = egui::vec2(6.0, 3.0);
        style.spacing.window_margin = Margin::same(PANEL_MARGIN as i8);
        style.spacing.menu_margin = Margin::same(PANEL_MARGIN as i8);
    });
    ctx.set_visuals(visuals());
}

pub fn visuals() -> Visuals {
    let mut v = Visuals::dark();
    v.dark_mode = true;
    v.override_text_color = Some(TEXT);
    v.panel_fill = Color32::TRANSPARENT; // let Mica show through
    v.window_fill = PANEL;
    v.extreme_bg_color = Color32::from_rgb(18, 18, 18);
    v.faint_bg_color = Color32::from_rgba_unmultiplied(255, 255, 255, 10);
    v.code_bg_color = Color32::from_rgb(24, 24, 24);
    v.warn_fg_color = Color32::from_rgb(255, 200, 80);
    v.error_fg_color = Color32::from_rgb(255, 110, 110);
    v.selection.bg_fill = Color32::from_rgb(86, 86, 86);
    v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
    v.hyperlink_color = Color32::WHITE;
    v.window_stroke = Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 24));
    v.window_corner_radius = CornerRadius::same(12); // Win11 Mica-style depth
    v.menu_corner_radius = CornerRadius::same(10);
    let w = &mut v.widgets;
    w.noninteractive.corner_radius = CornerRadius::same(6);
    w.inactive.corner_radius = CornerRadius::same(6);
    w.hovered.corner_radius = CornerRadius::same(6);
    w.active.corner_radius = CornerRadius::same(6);
    w.open.corner_radius = CornerRadius::same(6);
    w.inactive.weak_bg_fill = Color32::from_rgba_unmultiplied(255, 255, 255, 12);
    w.inactive.bg_fill = Color32::from_rgba_unmultiplied(255, 255, 255, 12);
    w.hovered.weak_bg_fill = HOVER;
    w.hovered.bg_fill = Color32::from_rgba_unmultiplied(255, 255, 255, 24);
    w.active.bg_fill = Color32::from_rgba_unmultiplied(255, 255, 255, 32);
    w.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 40));
    w.inactive.fg_stroke = Stroke::new(1.0, TEXT);
    v
}
