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

/// A terminal icon button: a 24 by 24 bordered cell with an ASCII glyph.
///
/// The glyph is a short token (`+`, `x`, `>`, `M`, `c`) rather than a drawn
/// pictogram, so it keeps the Hack terminal look. The tooltip is the
/// accessible name.
pub fn icon_button(ui: &mut Ui, icon: &str, tooltip_text: &str, t: &Palette) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::click());
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label(format!("[{icon}]"));
        node.set_description(tooltip_text);
    });
    if ui.is_rect_visible(rect) {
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
                crate::motion::blend(t.border, t.accent, hover),
                t.bright,
            )
        };
        let painter = ui.painter();
        painter.rect_filled(rect, egui::CornerRadius::ZERO, fill);
        painter.rect_stroke(
            rect,
            egui::CornerRadius::ZERO,
            Stroke::new(1.0, border),
            StrokeKind::Inside,
        );
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            format!("[{icon}]"),
            FontId::monospace(m::TYPE_SMALL),
            foreground,
        );
    }
    focus_ring(ui, &response, t);
    tooltip(response, tooltip_text, t)
}

/// A bracketed action with a leading ASCII icon, for example `[c] copy`.
///
/// This is the labelled companion to [`icon_button`], so a control can keep a
/// word where there is room while still reading as an icon button.
pub fn icon_text_button(
    ui: &mut Ui,
    icon: &str,
    label: &str,
    tooltip_text: &str,
    t: &Palette,
) -> Response {
    let text = format!("[{icon}] {label}");
    let font = FontId::monospace(m::TYPE_SMALL);
    let galley = ui
        .painter()
        .layout_no_wrap(text.clone(), font, Color32::PLACEHOLDER);
    let padding = vec2(5.0, 2.0);
    let (rect, response) = ui.allocate_exact_size(galley.size() + 2.0 * padding, Sense::click());
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label(text.clone());
        node.set_description(tooltip_text);
    });
    if ui.is_rect_visible(rect) {
        let hover = ui.ctx().animate_bool_with_time(
            response.id.with("hover"),
            response.hovered(),
            crate::motion::state_time(ui.ctx()),
        );
        let (fill, foreground) = if response.is_pointer_button_down_on() {
            (t.select_bg, t.select_fg)
        } else {
            (
                crate::motion::blend(Color32::TRANSPARENT, t.hover, hover),
                t.bright,
            )
        };
        let painter = ui.painter();
        painter.rect_filled(rect, egui::CornerRadius::ZERO, fill);
        painter.galley(rect.min + padding, galley, foreground);
    }
    focus_ring(ui, &response, t);
    tooltip(response, tooltip_text, t)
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
) {
    const TIME_WIDTH: f32 = 48.0;
    const TAG_WIDTH: f32 = 56.0;

    let font = FontId::monospace(m::TYPE_MICRO);
    let row_height = ui
        .painter()
        .layout_no_wrap("X".to_string(), font.clone(), Color32::PLACEHOLDER)
        .size()
        .y;
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), row_height), Sense::hover());

    let painter = ui.painter();
    let time_galley = painter.layout_no_wrap(time.to_string(), font.clone(), t.faint);
    let tag_galley = painter.layout_no_wrap(tag.to_string(), font.clone(), tag_color);
    let message_galley = painter.layout_no_wrap(message.to_string(), font, message_color);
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
    /// The (marker and label, status) colours for this stage.
    pub fn colors(self, t: &Palette) -> (Color32, Color32) {
        match self {
            StageTone::Done => (t.accent, t.muted),
            StageTone::Active => (t.bright, t.text),
            StageTone::Pending => (t.muted, t.muted),
            StageTone::Failed => (t.red, t.red),
        }
    }
}

/// One 18px stage line: an 11px marker and label on the left, a 10px status
/// right-aligned.
pub fn stage_row(
    ui: &mut Ui,
    marker: &str,
    label: &str,
    status: &str,
    tone: StageTone,
    t: &Palette,
) -> Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 18.0), Sense::hover());
    // The row is painted, so give assistive technology the stage and its
    // status instead of leaving it as an unlabelled rectangle.
    ui.ctx().accesskit_node_builder(response.id, |builder| {
        builder.set_label(format!("{marker} {label}"));
        builder.set_description(status.to_string());
    });
    if ui.is_rect_visible(rect) {
        let (label_color, status_color) = tone.colors(t);
        let painter = ui.painter();
        let label_galley = painter.layout_no_wrap(
            format!("{marker} {label}"),
            FontId::monospace(m::TYPE_SMALL),
            label_color,
        );
        let status_galley = painter.layout_no_wrap(
            status.to_string(),
            FontId::monospace(m::TYPE_MICRO),
            status_color,
        );
        let label_pos = egui::pos2(rect.min.x, rect.center().y - label_galley.size().y / 2.0);
        let status_pos = egui::pos2(
            rect.max.x - status_galley.size().x,
            rect.center().y - status_galley.size().y / 2.0,
        );
        painter.galley(label_pos, label_galley, label_color);
        painter.galley(status_pos, status_galley, status_color);
    }
    response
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
    fn icon_buttons_have_a_24_px_target() {
        let ctx = egui::Context::default();
        crate::theme::install(&ctx);
        let palette = crate::theme::palette(&ctx);
        let mut rect = None;
        let mut output = ctx.run_ui(Default::default(), |ui| {
            rect = Some(icon_button(ui, "+", "add", &palette).rect);
        });
        output.textures_delta.clear();
        assert_eq!(
            rect.expect("the icon button rect").size(),
            egui::vec2(24.0, 24.0)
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
    fn every_widget_draws_without_panicking() {
        let t = Palette::default();
        draw(|ui| rule(ui, &t));
        draw(|ui| {
            let _ = bracket_button(ui, "send", &t);
        });
        draw(|ui| {
            let _ = icon_button(ui, "+", "Create a commune", &t);
            let _ = icon_text_button(ui, "c", "copy", "Copy the invite code", &t);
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
                let _ = stage_row(ui, "[x]", "network", "ready", tone, &t);
            });
        }
        draw(|ui| {
            let _ = window_strip(ui, "ovvc", "guild: general", &t);
        });
    }

    #[test]
    fn stage_tones_pick_the_expected_colours() {
        let t = Palette::default();
        assert_eq!(StageTone::Done.colors(&t), (t.accent, t.muted));
        assert_eq!(StageTone::Failed.colors(&t), (t.red, t.red));
        assert_eq!(StageTone::Active.colors(&t), (t.bright, t.text));
        assert_eq!(StageTone::Pending.colors(&t), (t.muted, t.muted));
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
