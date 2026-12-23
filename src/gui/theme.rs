//! Visual theme for the GUI: rounded widgets, softer palette, accent buttons.

use eframe::egui::{
    self, Button, Color32, CornerRadius, FontFamily, FontId, Frame, Margin, RichText, Shadow,
    Stroke, TextStyle, Vec2, style::HandleShape,
};

pub const BG_WINDOW: Color32 = Color32::from_rgb(14, 16, 21);
pub const BG_PANEL: Color32 = Color32::from_rgb(19, 22, 28);
pub const BG_CARD: Color32 = Color32::from_rgb(25, 29, 37);
pub const BG_INPUT: Color32 = Color32::from_rgb(13, 15, 20);
pub const BORDER: Color32 = Color32::from_rgb(38, 44, 56);

pub const WIDGET: Color32 = Color32::from_rgb(36, 42, 54);
pub const WIDGET_HOVER: Color32 = Color32::from_rgb(46, 54, 68);
pub const WIDGET_ACTIVE: Color32 = Color32::from_rgb(56, 66, 84);

pub const TEXT: Color32 = Color32::from_rgb(222, 226, 233);
pub const TEXT_DIM: Color32 = Color32::from_rgb(150, 158, 172);

pub const ACCENT: Color32 = Color32::from_rgb(240, 142, 48);
pub const ACCENT_TEXT: Color32 = Color32::from_rgb(24, 16, 8);
pub const DANGER: Color32 = Color32::from_rgb(214, 72, 72);
pub const ERROR_TEXT: Color32 = Color32::from_rgb(245, 110, 110);

const RADIUS: u8 = 8;
const RADIUS_LG: u8 = 12;

pub fn apply(ctx: &egui::Context) {
    ctx.set_visuals(egui::Visuals::dark());
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (
                TextStyle::Heading,
                FontId::new(20.0, FontFamily::Proportional),
            ),
            (TextStyle::Body, FontId::new(14.0, FontFamily::Proportional)),
            (
                TextStyle::Button,
                FontId::new(14.0, FontFamily::Proportional),
            ),
            (
                TextStyle::Small,
                FontId::new(11.5, FontFamily::Proportional),
            ),
            (
                TextStyle::Monospace,
                FontId::new(13.0, FontFamily::Monospace),
            ),
        ]
        .into();

        let s = &mut style.spacing;
        s.item_spacing = Vec2::new(8.0, 7.0);
        s.button_padding = Vec2::new(14.0, 6.0);
        s.interact_size = Vec2::new(40.0, 28.0);
        s.window_margin = Margin::same(12);
        s.menu_margin = Margin::same(6);
        s.slider_width = 170.0;
        s.slider_rail_height = 6.0;
        s.combo_width = 180.0;
        s.icon_width = 16.0;
        s.icon_width_inner = 9.0;
        s.icon_spacing = 6.0;
        s.indent = 16.0;

        let v = &mut style.visuals;
        v.dark_mode = true;
        v.override_text_color = None;
        v.window_fill = BG_WINDOW;
        v.panel_fill = BG_PANEL;
        v.faint_bg_color = BG_CARD;
        v.extreme_bg_color = BG_INPUT;
        v.text_edit_bg_color = Some(BG_INPUT);
        v.window_stroke = Stroke::new(1.0, BORDER);
        v.window_corner_radius = CornerRadius::same(RADIUS_LG);
        v.menu_corner_radius = CornerRadius::same(RADIUS);
        v.window_shadow = Shadow {
            offset: [0, 8],
            blur: 24,
            spread: 0,
            color: Color32::from_black_alpha(110),
        };
        v.popup_shadow = Shadow {
            offset: [0, 4],
            blur: 14,
            spread: 0,
            color: Color32::from_black_alpha(90),
        };
        v.hyperlink_color = ACCENT;
        v.error_fg_color = ERROR_TEXT;
        v.selection.bg_fill = Color32::from_rgba_unmultiplied(240, 142, 48, 70);
        v.selection.stroke = Stroke::new(1.0, ACCENT);
        v.slider_trailing_fill = true;
        v.handle_shape = HandleShape::Circle;
        v.indent_has_left_vline = false;
        v.collapsing_header_frame = true;

        let radius = CornerRadius::same(RADIUS);
        let w = &mut v.widgets;

        w.noninteractive.bg_fill = BG_CARD;
        w.noninteractive.weak_bg_fill = BG_CARD;
        w.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
        w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_DIM);
        w.noninteractive.corner_radius = CornerRadius::same(RADIUS_LG);
        w.noninteractive.expansion = 0.0;

        w.inactive.bg_fill = WIDGET;
        w.inactive.weak_bg_fill = WIDGET;
        w.inactive.bg_stroke = Stroke::NONE;
        w.inactive.fg_stroke = Stroke::new(1.0, TEXT);
        w.inactive.corner_radius = radius;
        w.inactive.expansion = 0.0;

        w.hovered.bg_fill = WIDGET_HOVER;
        w.hovered.weak_bg_fill = WIDGET_HOVER;
        w.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(70, 80, 98));
        w.hovered.fg_stroke = Stroke::new(1.5, Color32::WHITE);
        w.hovered.corner_radius = radius;
        w.hovered.expansion = 1.0;

        w.active.bg_fill = WIDGET_ACTIVE;
        w.active.weak_bg_fill = WIDGET_ACTIVE;
        w.active.bg_stroke = Stroke::new(1.0, ACCENT);
        w.active.fg_stroke = Stroke::new(2.0, Color32::WHITE);
        w.active.corner_radius = radius;
        w.active.expansion = 1.0;

        w.open.bg_fill = WIDGET_HOVER;
        w.open.weak_bg_fill = WIDGET_HOVER;
        w.open.bg_stroke = Stroke::new(1.0, BORDER);
        w.open.fg_stroke = Stroke::new(1.0, TEXT);
        w.open.corner_radius = radius;
        w.open.expansion = 0.0;
    });
}

/// Accent-filled call-to-action button.
pub fn primary_button(text: impl Into<String>) -> Button<'static> {
    Button::new(RichText::new(text.into()).color(ACCENT_TEXT).strong())
        .fill(ACCENT)
        .corner_radius(CornerRadius::same(RADIUS))
}

/// Red button for destructive / cancel actions.
pub fn danger_button(text: impl Into<String>) -> Button<'static> {
    Button::new(RichText::new(text.into()).color(Color32::WHITE))
        .fill(DANGER)
        .corner_radius(CornerRadius::same(RADIUS))
}

/// Rounded card container used for content blocks.
pub fn card() -> Frame {
    Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(RADIUS_LG))
        .inner_margin(Margin::same(12))
}

/// Frame for side/top/bottom panels with comfortable padding.
pub fn panel_frame(margin_x: i8, margin_y: i8) -> Frame {
    Frame::new()
        .fill(BG_PANEL)
        .inner_margin(Margin::symmetric(margin_x, margin_y))
}

/// Small dimmed section caption.
pub fn section_label(ui: &mut egui::Ui, text: &str) {
    ui.add_space(4.0);
    ui.label(RichText::new(text).color(TEXT_DIM).size(12.5).strong());
}
