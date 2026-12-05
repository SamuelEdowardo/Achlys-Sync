use crate::state::ThemeMode;
use eframe::egui;

#[derive(Debug, Clone, Copy)]
pub(super) struct Palette {
    pub(super) canvas: egui::Color32,
    pub(super) panel: egui::Color32,
    pub(super) card: egui::Color32,
    pub(super) border: egui::Color32,
    pub(super) text_primary: egui::Color32,
    pub(super) text_secondary: egui::Color32,
    pub(super) accent: egui::Color32,
    pub(super) accent_text: egui::Color32,
    pub(super) accent_focus: egui::Color32,
    pub(super) danger: egui::Color32,
    pub(super) danger_text: egui::Color32,
    pub(super) status_ok: egui::Color32,
    pub(super) status_warn: egui::Color32,
    pub(super) status_err: egui::Color32,
    pub(super) stage: egui::Color32,
}

impl Palette {
    pub(super) fn for_theme(theme: ThemeMode) -> Self {
        match theme {
            ThemeMode::Dark => Self {
                canvas: egui::Color32::from_rgb(0x11, 0x13, 0x17),
                panel: egui::Color32::from_rgb(0x18, 0x1B, 0x21),
                card: egui::Color32::from_rgb(0x20, 0x24, 0x2C),
                border: egui::Color32::from_rgb(0x2D, 0x33, 0x3E),
                text_primary: egui::Color32::from_rgb(0xF1, 0xF5, 0xF9),
                text_secondary: egui::Color32::from_rgb(0xB8, 0xC0, 0xCC),
                accent: egui::Color32::from_rgb(0x0F, 0x76, 0x6E),
                accent_text: egui::Color32::WHITE,
                accent_focus: egui::Color32::from_rgb(0x2D, 0xD4, 0xBF),
                danger: egui::Color32::from_rgb(0xB9, 0x1C, 0x1C),
                danger_text: egui::Color32::WHITE,
                status_ok: egui::Color32::from_rgb(0x4A, 0xDE, 0x80),
                status_warn: egui::Color32::from_rgb(0xFB, 0xBF, 0x24),
                status_err: egui::Color32::from_rgb(0xF8, 0x71, 0x71),
                stage: egui::Color32::from_rgb(0x0B, 0x0D, 0x11),
            },
            ThemeMode::Light => Self {
                canvas: egui::Color32::from_rgb(0xF8, 0xFA, 0xFC),
                panel: egui::Color32::WHITE,
                card: egui::Color32::from_rgb(0xF1, 0xF5, 0xF9),
                border: egui::Color32::from_rgb(0xCB, 0xD5, 0xE1),
                text_primary: egui::Color32::from_rgb(0x0F, 0x17, 0x2A),
                text_secondary: egui::Color32::from_rgb(0x47, 0x55, 0x69),
                accent: egui::Color32::from_rgb(0x0F, 0x76, 0x6E),
                accent_text: egui::Color32::WHITE,
                accent_focus: egui::Color32::from_rgb(0x0F, 0x76, 0x6E),
                danger: egui::Color32::from_rgb(0xB9, 0x1C, 0x1C),
                danger_text: egui::Color32::WHITE,
                status_ok: egui::Color32::from_rgb(0x15, 0x80, 0x3D),
                status_warn: egui::Color32::from_rgb(0xB4, 0x53, 0x09),
                status_err: egui::Color32::from_rgb(0xB9, 0x1C, 0x1C),
                stage: egui::Color32::from_rgb(0x11, 0x13, 0x17),
            },
        }
    }
}

pub(super) fn apply_theme_visuals(ctx: &egui::Context, theme: ThemeMode) {
    let pal = Palette::for_theme(theme);
    let mut visuals = match theme {
        ThemeMode::Dark => egui::Visuals::dark(),
        ThemeMode::Light => egui::Visuals::light(),
    };

    visuals.window_fill = pal.panel;
    visuals.panel_fill = pal.canvas;
    visuals.faint_bg_color = pal.card;
    visuals.extreme_bg_color = pal.stage;
    visuals.override_text_color = Some(pal.text_primary);
    visuals.weak_text_color = Some(pal.text_secondary);
    visuals.selection.bg_fill = pal.accent;
    visuals.selection.stroke = egui::Stroke::new(2.0, pal.accent_focus);

    visuals.widgets.noninteractive.bg_fill = pal.panel;
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, pal.border);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, pal.text_primary);

    visuals.widgets.inactive.bg_fill = pal.card;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, pal.border);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, pal.text_primary);

    visuals.widgets.hovered.bg_fill = pal.card;
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.5, pal.accent_focus);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, pal.text_primary);

    visuals.widgets.active.bg_fill = pal.accent;
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.5, pal.accent_focus);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0, pal.accent_text);

    ctx.set_visuals(visuals);
}

pub(super) fn card_frame(pal: &Palette, stroke_color: egui::Color32, margin: i8) -> egui::Frame {
    egui::Frame::new()
        .fill(pal.card)
        .stroke(egui::Stroke::new(1.0, stroke_color))
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::same(margin))
}

pub(super) fn panel_card_frame(
    pal: &Palette,
    stroke_color: egui::Color32,
    stroke_width: f32,
    margin: i8,
) -> egui::Frame {
    egui::Frame::new()
        .fill(pal.panel)
        .stroke(egui::Stroke::new(stroke_width, stroke_color))
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::same(margin))
}

pub(super) fn primary_button(label: &str, pal: &Palette) -> egui::Button<'static> {
    egui::Button::new(egui::RichText::new(label).color(pal.accent_text)).fill(pal.accent)
}

pub(super) fn danger_button(label: &str, pal: &Palette) -> egui::Button<'static> {
    egui::Button::new(egui::RichText::new(label).color(pal.danger_text)).fill(pal.danger)
}

pub(super) fn action_cursor(resp: egui::Response, enabled: bool) -> egui::Response {
    resp.on_hover_cursor(if enabled {
        egui::CursorIcon::PointingHand
    } else {
        egui::CursorIcon::NotAllowed
    })
}
