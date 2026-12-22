//! Buttons that own their label layout.

use egui::{Response, RichText, Sense, Ui, vec2};

use super::text::{self, Fit};
use crate::metrics as m;
use crate::theme::Palette;
use crate::widgets::{self, Icon};

/// A message-band action: an icon centred in the band's 18 px height.
///
/// The general [`widgets::icon_button`] is built for a 24 px toolbar row; using
/// it inside the band made the band's children taller than their strip, which
/// is what pushed the react control off its centre line. This variant is the
/// standard action for message rows.
pub fn band_button(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    tooltip_text: &str,
    enabled: bool,
    reason: &str,
    t: &Palette,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(
        vec2(m::MESSAGE_BAND_H, m::MESSAGE_BAND_H),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label(label);
        node.set_description(if enabled { tooltip_text } else { reason });
        if !enabled {
            node.set_disabled();
        }
    });
    if ui.is_rect_visible(rect) {
        let hovered = enabled && response.hovered();
        if hovered {
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::ZERO, t.hover);
        }
        let color = if enabled && hovered {
            t.bright
        } else {
            t.muted
        };
        widgets::paint_icon(
            ui.painter(),
            egui::Rect::from_center_size(rect.center(), vec2(14.0, 14.0)),
            icon,
            color,
        );
    }
    if enabled {
        widgets::focus_ring(ui, &response, t);
    }
    widgets::tooltip(response, if enabled { tooltip_text } else { reason }, t)
}

/// An icon-only toolbar action.
///
/// The accessible name and tooltip carry the meaning; no word is painted, so a
/// compact top bar stays a row of glyphs instead of a row of labels. Use
/// [`widgets::icon_button`] when the label should be visible beside the icon.
pub fn icon_action(
    ui: &mut Ui,
    icon: Icon,
    label: &str,
    tooltip_text: &str,
    enabled: bool,
    t: &Palette,
) -> Response {
    let (rect, response) = ui.allocate_exact_size(
        vec2(m::INTERACT_H, m::INTERACT_H),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label(label);
        node.set_description(tooltip_text);
        if !enabled {
            node.set_disabled();
        }
    });
    if ui.is_rect_visible(rect) {
        let hovered = enabled && response.hovered();
        if hovered {
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::ZERO, t.hover);
        }
        widgets::paint_icon(
            ui.painter(),
            egui::Rect::from_center_size(rect.center(), vec2(14.0, 14.0)),
            icon,
            if enabled && hovered {
                t.bright
            } else {
                t.muted
            },
        );
    }
    if enabled {
        widgets::focus_ring(ui, &response, t);
    }
    widgets::tooltip(response, tooltip_text, t)
}

/// A text button whose label policy is part of the component.
///
/// `Fit::Wrap` grows the button's height; `Fit::Truncate` keeps one line and
/// ends it with an ellipsis, with the full label in the tooltip. A caller never
/// measures the string or decides the wrap mode.
pub struct TextButton<'a> {
    label: &'a str,
    fit: Fit,
    enabled: bool,
    reason: &'a str,
    primary: bool,
}

impl<'a> TextButton<'a> {
    pub fn new(label: &'a str) -> Self {
        Self {
            label,
            fit: Fit::Truncate,
            enabled: true,
            reason: "",
            primary: false,
        }
    }

    pub fn fit(mut self, fit: Fit) -> Self {
        self.fit = fit;
        self
    }

    pub fn primary(mut self) -> Self {
        self.primary = true;
        self
    }

    pub fn enabled(mut self, enabled: bool, reason: &'a str) -> Self {
        self.enabled = enabled;
        self.reason = reason;
        self
    }

    pub fn show(self, ui: &mut Ui, t: &Palette) -> Response {
        let color = if self.primary {
            t.accent
        } else if self.enabled {
            t.text
        } else {
            t.muted
        };
        let mut button =
            egui::Button::new(RichText::new(self.label).size(m::TYPE_SMALL).color(color));
        button = match self.fit {
            Fit::Wrap => button.wrap(),
            Fit::Truncate => button.truncate(),
        };
        if self.primary {
            button = button.fill(t.select_bg);
        }
        let response = ui.add_enabled(self.enabled, button);
        if self.enabled {
            if self.reason.is_empty() {
                response
            } else {
                widgets::tooltip(response, self.reason, t)
            }
        } else {
            widgets::tooltip(response, self.reason, t)
        }
    }
}

/// A label that owns its wrapping. Kept here next to the buttons so a screen
/// composes text through the same policy rather than calling `ui.label`.
pub fn label(ui: &mut Ui, text: &str, fit: Fit, color: egui::Color32, t: &Palette) -> Response {
    let font = egui::FontId::monospace(m::TYPE_READ);
    let width = ui.available_width();
    let galley = text::galley(ui, text, &font, color, width, fit);
    let (rect, response) = ui.allocate_exact_size(galley.size(), Sense::hover());
    ui.painter().galley(rect.min, galley, color);
    let _ = t;
    response
}
