//! A dark, Discord-shaped theme: flat panels, one accent colour, and enough
//! contrast between the rail, sidebar and transcript that the hierarchy reads
//! at a glance.

use egui::{Color32, FontFamily, FontId, Stroke, TextStyle};

pub const RAIL: Color32 = Color32::from_rgb(0x1e, 0x1f, 0x22);
pub const SIDEBAR: Color32 = Color32::from_rgb(0x2b, 0x2d, 0x31);
pub const CHAT: Color32 = Color32::from_rgb(0x31, 0x33, 0x38);
pub const HEADER: Color32 = Color32::from_rgb(0x2b, 0x2d, 0x31);
pub const INPUT: Color32 = Color32::from_rgb(0x38, 0x3a, 0x40);
pub const HOVER: Color32 = Color32::from_rgb(0x40, 0x43, 0x4a);
pub const ACCENT: Color32 = Color32::from_rgb(0x58, 0x65, 0xf2);
pub const ACCENT_DIM: Color32 = Color32::from_rgb(0x44, 0x4e, 0xc0);
pub const TEXT: Color32 = Color32::from_rgb(0xdb, 0xde, 0xe1);
pub const MUTED: Color32 = Color32::from_rgb(0x94, 0x9b, 0xa4);
pub const FAINT: Color32 = Color32::from_rgb(0x6d, 0x74, 0x7d);
pub const GREEN: Color32 = Color32::from_rgb(0x23, 0xa5, 0x5a);
pub const YELLOW: Color32 = Color32::from_rgb(0xf0, 0xb2, 0x32);
pub const RED: Color32 = Color32::from_rgb(0xf2, 0x3f, 0x43);
pub const CODE_BG: Color32 = Color32::from_rgb(0x2b, 0x2d, 0x31);

const AVATAR_COLORS: [Color32; 8] = [
    Color32::from_rgb(0x58, 0x65, 0xf2),
    Color32::from_rgb(0xeb, 0x45, 0x9b),
    Color32::from_rgb(0x23, 0xa5, 0x5a),
    Color32::from_rgb(0xf0, 0xb2, 0x32),
    Color32::from_rgb(0xe6, 0x7e, 0x22),
    Color32::from_rgb(0x3b, 0xa5, 0x5d),
    Color32::from_rgb(0x9b, 0x59, 0xd1),
    Color32::from_rgb(0x1a, 0xbc, 0x9c),
];

pub fn install(ctx: &egui::Context) {
    let mut style = (*ctx.style_of(egui::Theme::Dark)).clone();
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = CHAT;
    visuals.window_fill = SIDEBAR;
    visuals.extreme_bg_color = INPUT;
    visuals.faint_bg_color = SIDEBAR;
    visuals.code_bg_color = CODE_BG;
    visuals.selection.bg_fill = ACCENT_DIM;
    visuals.selection.stroke = Stroke::new(1.0, TEXT);
    visuals.hyperlink_color = Color32::from_rgb(0x00, 0xa8, 0xfc);
    visuals.window_stroke = Stroke::new(1.0, Color32::from_rgb(0x1e, 0x1f, 0x22));
    visuals.widgets.noninteractive.bg_fill = SIDEBAR;
    visuals.widgets.noninteractive.bg_stroke = Stroke::NONE;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    visuals.widgets.inactive.bg_fill = INPUT;
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);
    visuals.widgets.inactive.weak_bg_fill = INPUT;
    visuals.widgets.hovered.bg_fill = HOVER;
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.hovered.weak_bg_fill = HOVER;
    visuals.widgets.active.bg_fill = ACCENT_DIM;
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.active.weak_bg_fill = ACCENT_DIM;
    visuals.widgets.open.bg_fill = HOVER;
    visuals.widgets.open.weak_bg_fill = HOVER;
    style.visuals = visuals;
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    style.spacing.interact_size = egui::vec2(28.0, 24.0);
    style.text_styles = [
        (
            TextStyle::Heading,
            FontId::new(20.0, FontFamily::Proportional),
        ),
        (TextStyle::Body, FontId::new(15.0, FontFamily::Proportional)),
        (
            TextStyle::Monospace,
            FontId::new(14.0, FontFamily::Monospace),
        ),
        (
            TextStyle::Button,
            FontId::new(14.0, FontFamily::Proportional),
        ),
        (
            TextStyle::Small,
            FontId::new(12.0, FontFamily::Proportional),
        ),
    ]
    .into();
    ctx.set_style_of(egui::Theme::Dark, style.clone());
    ctx.set_style_of(egui::Theme::Light, style);
    ctx.set_theme(egui::Theme::Dark);
}

pub fn avatar_color(seed: &[u8]) -> Color32 {
    let mut hash = 0x811c_9dc5u32;
    for byte in seed {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    AVATAR_COLORS[(hash as usize) % AVATAR_COLORS.len()]
}

pub fn presence_color(status: ovvc_control::PresenceStatus) -> Color32 {
    match status {
        ovvc_control::PresenceStatus::Online => GREEN,
        ovvc_control::PresenceStatus::Away => YELLOW,
        ovvc_control::PresenceStatus::DoNotDisturb => RED,
        ovvc_control::PresenceStatus::Offline => FAINT,
    }
}

pub fn panel_frame(fill: Color32) -> egui::Frame {
    egui::Frame::new()
        .fill(fill)
        .inner_margin(egui::Margin::symmetric(10, 8))
}
