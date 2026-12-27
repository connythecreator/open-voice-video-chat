//! Small terminal-styled widgets shared by the egui frontends.
//!
//! Everything here paints from [`Palette`] tokens and keeps square corners so
//! a control looks the same in every frontend, whatever the theme file says.

use egui::{
    Align2, Color32, FontFamily, FontId, Response, RichText, Sense, Stroke, StrokeKind, Ui, vec2,
};

use crate::metrics as m;
use crate::theme::Palette;

/// Draw a 1px square keyboard focus ring around `response`.
///
/// The ring uses the accent token, the same convention as the detail slider,
/// so every custom-painted control reads the same when reached by Tab. Call it
/// after the control has painted itself. Do not call it for a control that
/// already paints an egui focus stroke of its own (for example a text field).
pub fn focus_ring(ui: &Ui, response: &Response, t: &Palette) {
    if response.has_focus() {
        ui.painter().rect_stroke(
            response.rect,
            egui::CornerRadius::ZERO,
            Stroke::new(1.0, t.accent),
            StrokeKind::Inside,
        );
    }
}

/// A borderless input surface with a hairline edge, used around text fields.
pub fn field_frame(t: &Palette) -> egui::Frame {
    egui::Frame::new()
        .fill(t.input)
        .stroke(Stroke::new(1.0, t.border))
        .inner_margin(egui::Margin::symmetric(m::FIELD_PAD_X, m::FIELD_PAD_Y))
}

/// The reverse-video action used for the main button on a form.
pub fn primary_button(ui: &mut Ui, label: &str, t: &Palette) -> Response {
    ui.add(
        egui::Button::new(RichText::new(label).size(m::TYPE_LABEL).color(t.select_fg))
            .fill(t.select_bg),
    )
}

/// A one-character divider used between status-bar fields.
pub fn separator(ui: &mut Ui, t: &Palette) {
    ui.label(RichText::new("|").size(m::TYPE_SMALL).color(t.border));
}

/// A hairline rule below a list row.
pub fn row_divider(ui: &mut Ui, t: &Palette) {
    ui.add_space(crate::preferences::padding(ui.ctx()));
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .hline(rect.x_range(), rect.center().y, Stroke::new(1.0, t.border));
}

/// A 1px full-width horizontal rule with no extra vertical space.
pub fn rule(ui: &mut Ui, t: &Palette) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .hline(rect.x_range(), rect.center().y, Stroke::new(1.0, t.border));
}

/// One selectable option in a settings row (theme presets, animation levels,
/// text scales, densities, presence).
///
/// The visible label is the terminal `[ label ]`; the accessible name is the
/// caller's `accessible` string ("theme: phosphor") so a screen reader and the
/// tests can tell otherwise-identical `[ on ]` controls apart. The control has
/// a fixed minimum height, consistent horizontal padding and never jumps when
/// the selected label changes width. Selection is the only thing that paints
/// with `select_bg`/`select_fg`; hover uses `hover`, and the focus ring is
/// independent of both.
pub fn option_button(
    ui: &mut Ui,
    label: &str,
    accessible: &str,
    selected: bool,
    t: &Palette,
) -> Response {
    option_button_sized(ui, label, accessible, selected, 0.0, t)
}

/// [`option_button`] with a minimum width, used by the settings tab bar so a
/// tab does not jump when its label length changes.
pub fn option_button_sized(
    ui: &mut Ui,
    label: &str,
    accessible: &str,
    selected: bool,
    min_width: f32,
    t: &Palette,
) -> Response {
    let text = format!("[ {label} ]");
    let font = FontId::monospace(m::TYPE_SMALL);
    let galley = ui
        .painter()
        .layout_no_wrap(text.clone(), font, Color32::PLACEHOLDER);
    let padding = vec2(7.0, 3.0);
    let size = vec2(
        (galley.size().x + 2.0 * padding.x).max(min_width),
        m::INTERACT_H.max(galley.size().y + 2.0 * padding.y),
    );
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label(accessible);
        node.set_description(label);
    });
    if ui.is_rect_visible(rect) {
        let hover = ui.ctx().animate_bool_with_time(
            response.id.with("hover"),
            response.hovered(),
            crate::motion::state_time(ui.ctx()),
        );
        let (fill, foreground) = if selected || response.is_pointer_button_down_on() {
            (t.accent_dim, t.bright)
        } else {
            (
                crate::motion::blend(Color32::TRANSPARENT, t.hover, hover),
                crate::motion::blend(t.muted, t.bright, hover),
            )
        };
        let painter = ui.painter();
        painter.rect_filled(rect, egui::CornerRadius::ZERO, fill);
        painter.galley(rect.min + padding, galley, foreground);
        // A hovered unselected option gets an underline, never the selected
        // fill, so bright green keeps meaning "selected".
        if !selected && (hover > 0.01 || response.has_focus()) {
            let underline_y = rect.bottom() - 1.0;
            let color = crate::motion::blend(t.border, t.bright, hover.max(0.4));
            painter.hline(rect.x_range(), underline_y, Stroke::new(1.0, color));
        }
    }
    focus_ring(ui, &response, t);
    response
}

/// A plain `[ label ]` text action.
///
/// The background stays transparent until hover, when it fills with `t.hover`;
/// pressing reverses to the selection colours like the rest of the terminal.
pub fn bracket_button(ui: &mut Ui, label: &str, t: &Palette) -> Response {
    let text = format!("[ {label} ]");
    let font = FontId::monospace(m::TYPE_SMALL);
    let galley = ui
        .painter()
        .layout_no_wrap(text.clone(), font, Color32::PLACEHOLDER);
    let padding = egui::vec2(5.0, 2.0);
    let (rect, response) = ui.allocate_exact_size(galley.size() + 2.0 * padding, Sense::click());
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label(text);
    });
    if ui.is_rect_visible(rect) {
        let hover = ui.ctx().animate_bool_with_time(
            response.id.with("hover"),
            response.hovered(),
            crate::motion::state_time(ui.ctx()),
        );
        let (fill, color) = if response.is_pointer_button_down_on() {
            (t.select_bg, t.select_fg)
        } else {
            (
                crate::motion::blend(Color32::TRANSPARENT, t.hover, hover),
                t.bright,
            )
        };
        let painter = ui.painter();
        painter.rect_filled(rect, egui::CornerRadius::ZERO, fill);
        painter.galley(rect.min + padding, galley, color);
    }
    focus_ring(ui, &response, t);
    response
}

/// A flat, painted mini icon. The glyphs are drawn with painter primitives
/// rather than font characters, so they do not depend on font coverage and stay
/// square and 1px thick at every scale.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Profile,
    Appearance,
    Notifications,
    Voice,
    Network,
    Roles,
    Plugins,
    Close,
    Add,
    Invite,
    Diagnostics,
    Members,
    Settings,
    Retry,
    Copy,
    Online,
    Offline,
    Edit,
    Delete,
    React,
    Leave,
    Search,
    Shield,
    Puzzle,
    Channel,
    Category,
    Join,
    Reply,
    Thread,
    More,
    Dm,
    Attach,
    Send,
    Next,
    Back,
    Up,
    Down,
    Warning,
    /// A circled `i`, the info severity of an alert.
    Info,
    /// A circled tick, the success severity of an alert.
    Success,
    /// A circled cross, the error severity of an alert.
    Error,
    Save,
    /// A list of problems, used for the status-bar error control and the
    /// errors dialog's clear action.
    Errors,
}

/// Paint `icon` inside `rect` with 1px square strokes in `color`.
pub fn paint_icon(painter: &egui::Painter, rect: egui::Rect, icon: Icon, color: Color32) {
    let stroke = Stroke::new(1.0, color);
    let p = |x: f32, y: f32| rect.min + vec2(x, y);
    let line = |a: (f32, f32), b: (f32, f32)| {
        painter.line_segment([p(a.0, a.1), p(b.0, b.1)], stroke);
    };
    let rect_at = |a: (f32, f32), b: (f32, f32)| egui::Rect::from_min_max(p(a.0, a.1), p(b.0, b.1));
    let boxit = |a: (f32, f32), b: (f32, f32)| {
        painter.rect_stroke(
            rect_at(a, b),
            egui::CornerRadius::ZERO,
            stroke,
            StrokeKind::Inside,
        );
    };
    let dot = |x: f32, y: f32, r: f32| {
        painter.circle_stroke(p(x, y), r, stroke);
    };
    let fill_dot = |x: f32, y: f32, r: f32| {
        painter.circle_filled(p(x, y), r, color);
    };
    // Arc helpers keep the retry/online marks as square line segments.
    let arc = |cx: f32, cy: f32, r: f32, start: f32, end: f32| {
        let steps = 10;
        let mut previous = None;
        for step in 0..=steps {
            let t = start + (end - start) * step as f32 / steps as f32;
            let point = p(cx + r * t.cos(), cy + r * t.sin());
            if let Some(previous) = previous {
                painter.line_segment([previous, point], stroke);
            }
            previous = Some(point);
        }
    };

    match icon {
        Icon::Profile => {
            dot(7.0, 4.5, 2.4);
            line((2.8, 12.0), (4.4, 8.4));
            line((4.4, 8.4), (9.6, 8.4));
            line((9.6, 8.4), (11.2, 12.0));
        }
        Icon::Appearance => {
            dot(7.0, 7.0, 4.2);
            line((7.0, 1.0), (7.0, 2.4));
            line((7.0, 11.6), (7.0, 13.0));
            line((1.0, 7.0), (2.4, 7.0));
            line((11.6, 7.0), (13.0, 7.0));
        }
        Icon::Notifications => {
            line((4.0, 10.0), (4.0, 5.0));
            line((4.0, 5.0), (10.0, 5.0));
            line((10.0, 5.0), (10.0, 10.0));
            line((3.0, 10.0), (11.0, 10.0));
            line((7.0, 2.4), (7.0, 4.0));
            fill_dot(7.0, 12.0, 1.0);
        }
        Icon::Voice => {
            boxit((5.0, 2.0), (9.0, 8.0));
            line((7.0, 8.0), (7.0, 11.0));
            line((4.0, 11.0), (10.0, 11.0));
            line((4.5, 5.0), (4.5, 7.0));
            line((9.5, 5.0), (9.5, 7.0));
        }
        Icon::Network => {
            dot(2.6, 4.0, 1.8);
            dot(11.4, 4.0, 1.8);
            dot(7.0, 11.4, 1.8);
            line((4.2, 4.6), (9.8, 4.6));
            line((3.6, 5.4), (6.2, 10.0));
            line((10.4, 5.4), (7.8, 10.0));
        }
        Icon::Roles => {
            dot(4.0, 7.0, 2.4);
            line((6.4, 7.0), (12.0, 7.0));
            line((10.0, 7.0), (10.0, 9.2));
            line((12.0, 7.0), (12.0, 9.2));
        }
        Icon::Plugins | Icon::Puzzle => {
            boxit((2.0, 2.0), (10.0, 10.0));
            boxit((10.0, 4.0), (12.0, 8.0));
        }
        Icon::Close => {
            line((3.0, 3.0), (11.0, 11.0));
            line((11.0, 3.0), (3.0, 11.0));
        }
        Icon::Add => {
            line((7.0, 3.0), (7.0, 11.0));
            line((3.0, 7.0), (11.0, 7.0));
        }
        Icon::Invite => {
            boxit((2.0, 4.0), (12.0, 11.0));
            line((2.0, 4.0), (7.0, 7.5));
            line((12.0, 4.0), (7.0, 7.5));
        }
        Icon::Diagnostics | Icon::Warning => {
            line((7.0, 2.0), (12.0, 12.0));
            line((12.0, 12.0), (2.0, 12.0));
            line((2.0, 12.0), (7.0, 2.0));
            line((7.0, 6.0), (7.0, 9.0));
            fill_dot(7.0, 10.8, 0.8);
        }
        Icon::Info => {
            dot(7.0, 7.0, 4.6);
            fill_dot(7.0, 4.6, 0.8);
            line((7.0, 6.4), (7.0, 9.8));
        }
        Icon::Success => {
            dot(7.0, 7.0, 4.6);
            line((4.4, 7.1), (6.2, 8.9));
            line((6.2, 8.9), (9.7, 5.2));
        }
        Icon::Error => {
            dot(7.0, 7.0, 4.6);
            line((4.9, 4.9), (9.1, 9.1));
            line((9.1, 4.9), (4.9, 9.1));
        }
        Icon::Members => {
            dot(5.0, 4.4, 2.0);
            dot(10.0, 5.2, 1.5);
            line((2.0, 12.0), (3.4, 8.4));
            line((3.4, 8.4), (6.6, 8.4));
            line((6.6, 8.4), (8.0, 12.0));
            line((8.0, 12.0), (9.0, 9.0));
            line((9.0, 9.0), (11.0, 9.0));
            line((11.0, 9.0), (12.0, 12.0));
        }
        Icon::Settings => {
            dot(7.0, 7.0, 3.4);
            line((7.0, 1.0), (7.0, 3.2));
            line((7.0, 10.8), (7.0, 13.0));
            line((1.0, 7.0), (3.2, 7.0));
            line((10.8, 7.0), (13.0, 7.0));
        }
        Icon::Retry => {
            arc(
                7.0,
                7.0,
                4.4,
                -0.55 * std::f32::consts::PI,
                1.05 * std::f32::consts::PI,
            );
            line((10.8, 2.4), (11.6, 4.4));
            line((11.6, 4.4), (9.6, 5.0));
        }
        Icon::Copy => {
            boxit((2.0, 2.0), (8.0, 8.0));
            boxit((5.0, 5.0), (11.0, 11.0));
        }
        Icon::Online => {
            fill_dot(7.0, 7.0, 2.2);
            dot(7.0, 7.0, 4.6);
        }
        Icon::Offline => {
            dot(7.0, 7.0, 4.4);
            line((3.8, 3.8), (10.2, 10.2));
        }
        Icon::Edit => {
            line((3.0, 11.0), (11.0, 3.0));
            line((3.0, 11.0), (2.0, 12.0));
            line((11.0, 3.0), (12.0, 2.0));
        }
        Icon::Delete => {
            line((3.0, 4.0), (11.0, 4.0));
            line((5.0, 4.0), (5.0, 2.0));
            line((5.0, 2.0), (9.0, 2.0));
            line((9.0, 2.0), (9.0, 4.0));
            boxit((4.0, 4.0), (10.0, 12.0));
            line((6.0, 6.0), (6.0, 10.0));
            line((8.0, 6.0), (8.0, 10.0));
        }
        Icon::React => {
            dot(7.0, 7.0, 4.6);
            fill_dot(5.0, 5.6, 0.8);
            fill_dot(9.0, 5.6, 0.8);
            line((4.6, 8.6), (7.0, 10.2));
            line((7.0, 10.2), (9.4, 8.6));
        }
        Icon::Leave => {
            boxit((2.0, 3.0), (8.0, 11.0));
            line((5.0, 7.0), (12.0, 7.0));
            line((9.0, 4.5), (11.5, 7.0));
            line((11.5, 7.0), (9.0, 9.5));
        }
        Icon::Search => {
            dot(6.0, 6.0, 3.4);
            line((8.4, 8.4), (12.0, 12.0));
        }
        Icon::Shield => {
            line((7.0, 2.0), (12.0, 4.0));
            line((12.0, 4.0), (11.0, 9.0));
            line((11.0, 9.0), (7.0, 12.0));
            line((7.0, 12.0), (3.0, 9.0));
            line((3.0, 9.0), (2.0, 4.0));
            line((2.0, 4.0), (7.0, 2.0));
        }
        Icon::Channel => {
            line((5.0, 2.0), (4.0, 12.0));
            line((9.0, 2.0), (8.0, 12.0));
            line((2.0, 5.0), (12.0, 5.0));
            line((2.0, 9.0), (12.0, 9.0));
        }
        Icon::Category => {
            line((2.0, 4.0), (6.0, 4.0));
            line((6.0, 4.0), (7.0, 5.0));
            line((7.0, 5.0), (12.0, 5.0));
            line((12.0, 5.0), (12.0, 11.0));
            line((12.0, 11.0), (2.0, 11.0));
            line((2.0, 11.0), (2.0, 4.0));
        }
        Icon::Join => {
            boxit((2.0, 3.0), (8.0, 11.0));
            line((5.0, 7.0), (12.0, 7.0));
            line((9.0, 4.5), (11.5, 7.0));
            line((11.5, 7.0), (9.0, 9.5));
        }
        Icon::Reply => {
            line((3.0, 7.0), (11.0, 7.0));
            line((6.0, 3.5), (2.5, 7.0));
            line((2.5, 7.0), (6.0, 10.5));
        }
        Icon::Thread => {
            line((3.0, 4.0), (11.0, 4.0));
            line((3.0, 7.0), (9.0, 7.0));
            line((3.0, 10.0), (11.0, 10.0));
            line((9.0, 7.0), (12.0, 7.0));
        }
        Icon::More => {
            fill_dot(3.0, 7.0, 0.9);
            fill_dot(7.0, 7.0, 0.9);
            fill_dot(11.0, 7.0, 0.9);
        }
        Icon::Dm => {
            boxit((2.0, 3.0), (12.0, 10.0));
            line((5.0, 10.0), (4.0, 12.0));
            line((4.0, 12.0), (8.0, 10.0));
        }
        Icon::Attach => {
            line((9.5, 2.5), (4.0, 8.0));
            line((4.0, 8.0), (4.0, 11.0));
            line((4.0, 11.0), (6.5, 13.0));
            line((6.5, 13.0), (9.0, 10.5));
            line((9.0, 10.5), (9.0, 6.0));
            line((9.0, 6.0), (6.0, 3.0));
            line((6.0, 3.0), (3.0, 6.0));
        }
        Icon::Send => {
            line((2.0, 7.0), (12.0, 7.0));
            line((8.0, 3.0), (12.0, 7.0));
            line((12.0, 7.0), (8.0, 11.0));
        }
        Icon::Next => {
            line((5.0, 3.0), (9.0, 7.0));
            line((9.0, 7.0), (5.0, 11.0));
        }
        Icon::Back => {
            line((9.0, 3.0), (5.0, 7.0));
            line((5.0, 7.0), (9.0, 11.0));
        }
        Icon::Up => {
            line((3.0, 9.0), (7.0, 5.0));
            line((7.0, 5.0), (11.0, 9.0));
        }
        Icon::Down => {
            line((3.0, 5.0), (7.0, 9.0));
            line((7.0, 9.0), (11.0, 5.0));
        }
        Icon::Save => {
            boxit((2.0, 2.0), (12.0, 12.0));
            boxit((5.0, 2.0), (9.0, 6.0));
            boxit((4.0, 8.0), (10.0, 12.0));
        }
        Icon::Errors => {
            // Three short rules with square bullets: a list of conditions,
            // drawn with the same 1px strokes as the rest of the set.
            boxit((2.0, 2.6), (3.6, 4.2));
            line((5.5, 3.4), (12.0, 3.4));
            boxit((2.0, 6.2), (3.6, 7.8));
            line((5.5, 7.0), (12.0, 7.0));
            boxit((2.0, 9.8), (3.6, 11.4));
            line((5.5, 10.6), (12.0, 10.6));
        }
    }
}

fn icon_label_width(ui: &Ui, label: &str) -> f32 {
    ui.painter()
        .layout_no_wrap(
            label.to_string(),
            FontId::monospace(m::TYPE_SMALL),
            Color32::PLACEHOLDER,
        )
        .size()
        .x
}

/// A terminal action with a painted mini icon and, when there is room, a text
/// label. Compact widths keep the icon alone; the accessible name is always the
/// action, and the tooltip repeats it.
pub fn icon_button(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    tooltip_text: &str,
    t: &Palette,
) -> Response {
    icon_button_enabled(ui, icon, label, tooltip_text, true, t)
}

/// [`icon_button`] whose icon and label use `color` instead of the muted
/// foreground. Used by the status-bar error control to carry the worst open
/// class's colour without a second widget style.
pub fn icon_button_colored(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    tooltip_text: &str,
    color: Color32,
    t: &Palette,
) -> Response {
    icon_button_inner(ui, icon, label, tooltip_text, true, Some(color), t)
}

/// [`icon_button`] that can be refused before it is sent. A disabled button is
/// not clickable, carries the reason in its AccessKit description and never
/// pretends the action is available.
pub fn icon_button_enabled(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    tooltip_text: &str,
    enabled: bool,
    t: &Palette,
) -> Response {
    icon_button_inner(ui, icon, label, tooltip_text, enabled, None, t)
}

fn icon_button_inner(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    tooltip_text: &str,
    enabled: bool,
    tint: Option<Color32>,
    t: &Palette,
) -> Response {
    let icon_size = 14.0;
    let gap = 5.0;
    let padding = vec2(5.0, 3.0);
    let label_width = icon_label_width(ui, label);
    let full_width = padding.x * 2.0 + icon_size + gap + label_width;
    let compact = ui.available_width() < full_width + 2.0;
    let size = vec2(
        if compact {
            padding.x * 2.0 + icon_size
        } else {
            full_width
        },
        m::INTERACT_H.max(icon_size + padding.y * 2.0),
    );
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label(label);
        node.set_description(tooltip_text);
        if !enabled {
            node.set_disabled();
        }
    });
    if ui.is_rect_visible(rect) {
        let hover = ui.ctx().animate_bool_with_time(
            response.id.with("hover"),
            enabled && response.hovered(),
            crate::motion::state_time(ui.ctx()),
        );
        let fill = if !enabled {
            Color32::TRANSPARENT
        } else if response.is_pointer_button_down_on() {
            t.select_bg
        } else {
            crate::motion::blend(Color32::TRANSPARENT, t.hover, hover)
        };
        let color = if !enabled {
            t.muted
        } else if response.is_pointer_button_down_on() {
            t.select_fg
        } else {
            crate::motion::blend(tint.unwrap_or(t.muted), t.bright, hover)
        };
        let painter = ui.painter();
        painter.rect_filled(rect, egui::CornerRadius::ZERO, fill);
        let icon_rect = egui::Rect::from_center_size(
            egui::pos2(rect.left() + padding.x + icon_size / 2.0, rect.center().y),
            vec2(icon_size, icon_size),
        );
        paint_icon(painter, icon_rect, icon, color);
        if !compact {
            painter.text(
                egui::pos2(rect.left() + padding.x + icon_size + gap, rect.center().y),
                Align2::LEFT_CENTER,
                label,
                FontId::monospace(m::TYPE_SMALL),
                color,
            );
        }
    }
    if enabled {
        focus_ring(ui, &response, t);
    }
    tooltip(response, tooltip_text, t)
}

/// An icon-with-label action, sharing the icon button's hover and focus
/// treatment. The tooltip is the accessible description.
pub fn icon_text_button(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    tooltip_text: &str,
    t: &Palette,
) -> Response {
    icon_button_inner(ui, icon, label, tooltip_text, true, None, t)
}

/// Attach an 11px terminal tooltip to a response after the theme's delay.
pub fn tooltip(response: Response, text: &str, t: &Palette) -> Response {
    let text = text.to_string();
    response.on_hover_ui(move |ui| {
        egui::Frame::new()
            .fill(t.panel)
            .stroke(Stroke::new(1.0, t.border))
            .inner_margin(egui::Margin::symmetric(6, 3))
            .show(ui, |ui| {
                ui.label(RichText::new(&text).size(m::TYPE_SMALL).color(t.text));
            });
    })
}

/// The emphasis of a [`bordered_button`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Normal,
    Primary,
    Warning,
    Danger,
    Quiet,
}

impl Tone {
    /// The border and foreground colours for this tone.
    fn colors(self, t: &Palette) -> (Color32, Color32) {
        match self {
            Tone::Normal => (t.border, t.bright),
            Tone::Primary => (t.accent, t.bright),
            Tone::Warning => (t.yellow, t.yellow),
            Tone::Danger => (t.red, t.red),
            Tone::Quiet => (t.border, t.muted),
        }
    }
}

/// A 28px high bordered action, tinted by `tone`.
pub fn bordered_button(ui: &mut Ui, label: &str, t: &Palette, tone: Tone) -> Response {
    let font = FontId::monospace(m::TYPE_SMALL);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, Color32::PLACEHOLDER);
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(galley.size().x + 20.0, 28.0), Sense::click());
    // A painted control still needs an accessible name, otherwise the button is
    // invisible to assistive technology and to the accessibility assertions.
    ui.ctx().accesskit_node_builder(response.id, |builder| {
        builder.set_role(egui::accesskit::Role::Button);
        builder.set_label(label.to_string());
    });
    if ui.is_rect_visible(rect) {
        let (border, foreground) = tone.colors(t);
        let hover = ui.ctx().animate_bool_with_time(
            response.id.with("hover"),
            response.hovered(),
            crate::motion::state_time(ui.ctx()),
        );
        let (fill, border, foreground) = if response.is_pointer_button_down_on() {
            (t.select_bg, t.select_bg, t.select_fg)
        } else {
            (
                crate::motion::blend(t.input, t.hover, hover),
                border,
                foreground,
            )
        };
        let painter = ui.painter();
        painter.rect_filled(rect, egui::CornerRadius::ZERO, fill);
        painter.rect_stroke(
            rect,
            egui::CornerRadius::ZERO,
            Stroke::new(1.0, border),
            egui::StrokeKind::Inside,
        );
        painter.galley(rect.center() - galley.size() / 2.0, galley, foreground);
    }
    focus_ring(ui, &response, t);
    response
}

/// The flat panel surface with a hairline border and no inner margin.
pub fn panel_frame(t: &Palette) -> egui::Frame {
    egui::Frame::new()
        .fill(t.panel)
        .stroke(Stroke::new(1.0, t.border))
        .inner_margin(egui::Margin::ZERO)
        .corner_radius(egui::CornerRadius::ZERO)
}

/// A fixed-height console pane: an input-coloured frame around a vertical
/// scroll area that sticks to the newest row.
///
/// The caller draws the rows inside `add_rows`. The returned response covers
/// the pane, so a caller can hover or align it.
pub fn log_pane<R>(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    height: f32,
    t: &Palette,
    add_rows: impl FnOnce(&mut Ui) -> R,
) -> Response {
    egui::Frame::new()
        .fill(t.input)
        .stroke(Stroke::new(1.0, t.border))
        .inner_margin(egui::Margin::same(12))
        .corner_radius(egui::CornerRadius::ZERO)
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt(id_salt)
                .max_height(height)
                .min_scrolled_height(height)
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .show(ui, add_rows)
        })
        // egui 0.37's `ScrollAreaOutput` has no response of its own, so the
        // enclosing frame's response is returned: it covers the same pane.
        .response
}

/// One monospace log line with fixed time and tag columns.
pub fn log_row(
    ui: &mut Ui,
    time: &str,
    tag: &str,
    message: &str,
    tag_color: Color32,
    message_color: Color32,
    t: &Palette,
) -> Response {
    const TIME_WIDTH: f32 = 48.0;
    const TAG_WIDTH: f32 = 56.0;

    let font = FontId::monospace(m::TYPE_MICRO);
    let one_line = ui
        .painter()
        .layout_no_wrap("X".to_string(), font.clone(), Color32::PLACEHOLDER)
        .size()
        .y;
    // The message wraps inside the fixed time/tag columns. A long daemon
    // sentence must grow the row, never paint past the pane.
    let message_width = (ui.available_width() - TIME_WIDTH - TAG_WIDTH).max(40.0);
    let message_galley = ui.painter().layout(
        message.to_string(),
        font.clone(),
        message_color,
        message_width,
    );
    let row_height = message_galley.size().y.max(one_line);
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), row_height), Sense::hover());

    let painter = ui.painter();
    let time_galley = painter.layout_no_wrap(time.to_string(), font.clone(), t.faint);
    let tag_galley = painter.layout_no_wrap(tag.to_string(), font, tag_color);
    painter.galley(rect.min, time_galley, t.faint);
    painter.galley(
        egui::pos2(rect.min.x + TIME_WIDTH, rect.min.y),
        tag_galley,
        tag_color,
    );
    painter.galley(
        egui::pos2(rect.min.x + TIME_WIDTH + TAG_WIDTH, rect.min.y),
        message_galley,
        message_color,
    );
    response
}

/// The state of one row in a startup or connection stage list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageTone {
    Done,
    Active,
    Pending,
    Failed,
}

impl StageTone {
    /// The (label, status) colours for this stage. The board keeps both in the
    /// body colours and states the state with the drawn marker alone, so only
    /// a failure moves the text off the body tone.
    pub fn colors(self, t: &Palette) -> (Color32, Color32) {
        match self {
            StageTone::Failed => (t.red, t.red),
            StageTone::Done | StageTone::Active | StageTone::Pending => (t.text, t.muted),
        }
    }

    /// The colour of the 12px state marker.
    pub fn marker_color(self, t: &Palette) -> Color32 {
        match self {
            StageTone::Done | StageTone::Active => t.accent,
            StageTone::Pending => t.muted,
            StageTone::Failed => t.red,
        }
    }
}

/// One 18px stage line: a drawn 12px state marker, the stage name, and a 12px
/// status right-aligned.
///
/// The marker is a shape, not a bracket glyph: the board draws a circle-check
/// for a finished stage, the animated loading grid for the running one, a
/// hollow circle for a waiting one and a circled bang for a failed one.
pub fn stage_row(ui: &mut Ui, label: &str, status: &str, tone: StageTone, t: &Palette) -> Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 18.0), Sense::hover());
    // The row is painted, so give assistive technology the stage and its
    // status instead of leaving it as an unlabelled rectangle.
    ui.ctx().accesskit_node_builder(response.id, |builder| {
        builder.set_label(label.to_string());
        builder.set_description(status.to_string());
    });
    if ui.is_rect_visible(rect) {
        let (label_color, status_color) = tone.colors(t);
        let marker =
            egui::Rect::from_min_size(rect.min + egui::vec2(0.0, 3.0), egui::vec2(12.0, 12.0));
        paint_stage_marker(ui, marker, tone, tone.marker_color(t), t);

        let painter = ui.painter();
        let label_galley = painter.layout_no_wrap(
            label.to_string(),
            FontId::monospace(m::TYPE_SMALL),
            label_color,
        );
        let status_galley = painter.layout_no_wrap(
            status.to_string(),
            FontId::monospace(m::TYPE_MICRO),
            status_color,
        );
        // The label starts 8px after the marker, like the board's row gap.
        let label_pos = egui::pos2(
            marker.max.x + 8.0,
            rect.center().y - label_galley.size().y / 2.0,
        );
        let status_pos = egui::pos2(
            rect.max.x - status_galley.size().x,
            rect.center().y - status_galley.size().y / 2.0,
        );
        painter.galley(label_pos, label_galley, label_color);
        painter.galley(status_pos, status_galley, status_color);
    }
    response
}

/// Paint the 12px state marker for `tone` inside `rect`.
fn paint_stage_marker(ui: &Ui, rect: egui::Rect, tone: StageTone, color: Color32, t: &Palette) {
    match tone {
        StageTone::Active => crate::loading::paint_grid(ui, rect, 3.0, t),
        StageTone::Done => {
            paint_circle(ui, rect, color);
            let stroke = Stroke::new(1.0, color);
            let c = rect.center();
            ui.painter().line_segment(
                [c + egui::vec2(-2.6, -0.2), c + egui::vec2(-0.8, 1.8)],
                stroke,
            );
            ui.painter().line_segment(
                [c + egui::vec2(-0.8, 1.8), c + egui::vec2(2.8, -2.4)],
                stroke,
            );
        }
        StageTone::Pending => paint_circle(ui, rect, color),
        StageTone::Failed => {
            paint_circle(ui, rect, color);
            let stroke = Stroke::new(1.0, color);
            let c = rect.center();
            ui.painter().line_segment(
                [c + egui::vec2(0.0, -3.0), c + egui::vec2(0.0, 0.8)],
                stroke,
            );
            ui.painter()
                .circle_filled(c + egui::vec2(0.0, 2.6), 0.7, color);
        }
    }
}

/// A 1px circle inscribed in a 12px marker box.
fn paint_circle(ui: &Ui, rect: egui::Rect, color: Color32) {
    ui.painter().circle_stroke(
        rect.center(),
        rect.width() / 2.0 - 0.5,
        Stroke::new(1.0, color),
    );
}

/// A 26px title strip: a 12px brand on the left, a 10px note on the right and
/// a drag-sense response covering the whole strip.
///
/// The caller decides what a drag does, so the same strip can move a window
/// or resize a pane.
pub fn window_strip(ui: &mut Ui, brand: &str, right: &str, t: &Palette) -> Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 26.0), Sense::drag());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect_filled(rect, egui::CornerRadius::ZERO, t.panel);

        let brand_font = FontId::new(m::TYPE_LABEL, FontFamily::Monospace);
        let brand_galley = painter.layout_no_wrap(brand.to_string(), brand_font, t.bright);
        let brand_y = rect.center().y - brand_galley.size().y / 2.0;
        // egui 0.37 has no font weight (epaint's `FontId` notes weight as a
        // TODO), so bold is approximated by painting the same galley twice
        // with a hairline offset.
        painter.galley(
            egui::pos2(rect.min.x + 8.0, brand_y),
            brand_galley.clone(),
            t.bright,
        );
        painter.galley(
            egui::pos2(rect.min.x + 8.5, brand_y),
            brand_galley,
            t.bright,
        );

        let right_galley =
            painter.layout_no_wrap(right.to_string(), FontId::monospace(m::TYPE_MICRO), t.muted);
        painter.galley(
            egui::pos2(
                rect.max.x - right_galley.size().x - 8.0,
                rect.center().y - right_galley.size().y / 2.0,
            ),
            right_galley,
            t.muted,
        );
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::install_with;

    #[test]
    fn icon_buttons_meet_the_interaction_floor() {
        let ctx = egui::Context::default();
        crate::theme::install(&ctx);
        let palette = crate::theme::palette(&ctx);
        let mut rect = None;
        let mut output = ctx.run_ui(Default::default(), |ui| {
            rect = Some(icon_button(ui, Icon::Add, "add", "add", &palette).rect);
        });
        output.textures_delta.clear();
        assert!(
            rect.expect("the icon button rect").height() >= crate::metrics::INTERACT_H,
            "the icon button must meet the 24px floor"
        );
    }

    fn context() -> egui::Context {
        let ctx = egui::Context::default();
        install_with(&ctx, Palette::default());
        ctx
    }

    fn screen() -> egui::Rect {
        egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 300.0))
    }

    /// Lay out one frame.
    fn draw(mut add: impl FnMut(&mut Ui)) {
        let ctx = context();
        let input = egui::RawInput {
            screen_rect: Some(screen()),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| add(ui));
        // There is no painter backend to consume the font atlas here.
        output.textures_delta.clear();
    }

    #[test]
    fn a_long_log_line_wraps_inside_the_pane() {
        let ctx = context();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(240.0, 200.0),
            )),
            ..Default::default()
        };
        let mut seen = None;
        let mut output = ctx.run_ui(input, |ui| {
            let t = Palette::default();
            seen = Some(log_row(
                ui,
                "12:00",
                "commune",
                "daemon rejected the handshake for protocol 11.9: unknown client capabilities: social social social social social",
                t.red,
                t.text,
                &t,
            ));
        });
        output.textures_delta.clear();
        let rect = seen.expect("log row").rect;
        assert!(
            rect.width() <= 240.5,
            "the log row painted past the pane: {rect:?}"
        );
        assert!(
            rect.height() > 12.0,
            "the long log line did not grow to wrap: {rect:?}"
        );
    }

    #[test]
    fn every_widget_draws_without_panicking() {
        let t = Palette::default();
        draw(|ui| rule(ui, &t));
        draw(|ui| {
            let _ = bracket_button(ui, "send", &t);
        });
        draw(|ui| {
            let _ = icon_button(ui, Icon::Add, "create commune", "Create a commune", &t);
            let _ = icon_button(ui, Icon::Close, "close", "Close this panel", &t);
            let _ = icon_button_colored(ui, Icon::Errors, "3 open", "Errors", t.red, &t);
            let _ = icon_text_button(ui, Icon::Copy, "copy", "Copy the invite code", &t);
        });
        for tone in [
            Tone::Normal,
            Tone::Primary,
            Tone::Warning,
            Tone::Danger,
            Tone::Quiet,
        ] {
            draw(|ui| {
                let _ = bordered_button(ui, "apply", &t, tone);
            });
        }
        draw(|ui| {
            panel_frame(&t).show(ui, |ui| {
                ui.label("panel");
            });
        });
        draw(|ui| {
            let _ = log_pane(ui, "log", 120.0, &t, |ui| {
                log_row(ui, "12:00", "INFO", "connected", t.green, t.text, &t);
                log_row(ui, "12:01", "WARN", "retrying", t.yellow, t.text, &t);
            });
        });
        for tone in [
            StageTone::Done,
            StageTone::Active,
            StageTone::Pending,
            StageTone::Failed,
        ] {
            draw(|ui| {
                let _ = stage_row(ui, "network", "ready", tone, &t);
            });
        }
        draw(|ui| {
            let _ = window_strip(ui, "ovvc", "guild: general", &t);
        });
    }

    #[test]
    fn stage_tones_pick_the_expected_colours() {
        let t = Palette::default();
        // The board keeps the stage name and its status in the body colours
        // and states the state with the drawn marker alone.
        assert_eq!(StageTone::Done.colors(&t), (t.text, t.muted));
        assert_eq!(StageTone::Active.colors(&t), (t.text, t.muted));
        assert_eq!(StageTone::Pending.colors(&t), (t.text, t.muted));
        assert_eq!(StageTone::Failed.colors(&t), (t.red, t.red));

        assert_eq!(StageTone::Done.marker_color(&t), t.accent);
        assert_eq!(StageTone::Active.marker_color(&t), t.accent);
        assert_eq!(StageTone::Pending.marker_color(&t), t.muted);
        assert_eq!(StageTone::Failed.marker_color(&t), t.red);
    }

    /// Draw `widget` once to learn its rect, then press and release the pointer
    /// over its centre on the following frames, returning whether egui
    /// reported a click.
    fn click_reports(widget: impl Fn(&mut Ui) -> Response) -> bool {
        let ctx = context();
        let input = || egui::RawInput {
            screen_rect: Some(screen()),
            ..Default::default()
        };

        let mut rect = egui::Rect::NOTHING;
        let mut output = ctx.run_ui(input(), |ui| {
            rect = widget(ui).rect;
        });
        output.textures_delta.clear();
        let pos = rect.center();

        let click_event = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        };
        let run = |events: Vec<egui::Event>| -> bool {
            let mut input = input();
            input.events = events;
            let mut clicked = false;
            let mut output = ctx.run_ui(input, |ui| {
                clicked = widget(ui).clicked();
            });
            output.textures_delta.clear();
            clicked
        };

        run(vec![egui::Event::PointerMoved(pos), click_event(true)]);
        run(vec![egui::Event::PointerMoved(pos), click_event(false)])
    }

    #[test]
    fn a_bracket_button_reports_a_click() {
        let t = Palette::default();
        assert!(click_reports(|ui| bracket_button(ui, "send", &t)));
    }

    #[test]
    fn a_bordered_button_reports_a_click() {
        let t = Palette::default();
        assert!(click_reports(|ui| {
            bordered_button(ui, "apply", &t, Tone::Primary)
        }));
    }
}
