//! A MUI-style alert, themed for the phosphor terminal language.
//!
//! The component mirrors MUI's `Alert`: a severity icon, an optional title, a
//! body and an optional action slot on the right, with standard, outlined and
//! filled variants. It owns its own measurement and wrapping, so a screen
//! passes a body string and never a galley or a rectangle.
//!
//! The alert is self-painted: it allocates one exact rectangle, paints the
//! surface, border and severity bar, then places the icon, text and chips from
//! that rectangle. Interaction is immediate mode; the only retained state is
//! the two flags in [`AlertResponse`], which the caller acts on and drops.

use egui::{Color32, FontId, Rect, Sense, Stroke, StrokeKind, Ui, pos2, vec2};

use super::paint::{allocate_exact_size, interact, painter};
use super::text::{Fit, galley};
use crate::metrics as m;
use crate::theme::{self, Palette};
use crate::widgets::{self, Icon, paint_icon};

/// The four MUI alert severities.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AlertSeverity {
    Info,
    Success,
    Warning,
    Error,
}

impl AlertSeverity {
    /// The palette colour that carries this severity.
    pub fn color(self, t: &Palette) -> Color32 {
        match self {
            Self::Info => t.cyan,
            Self::Success => t.green,
            Self::Warning => t.yellow,
            Self::Error => t.red,
        }
    }

    /// The painted icon glyph for this severity.
    pub fn icon(self) -> Icon {
        match self {
            Self::Info => Icon::Info,
            Self::Success => Icon::Success,
            Self::Warning => Icon::Warning,
            Self::Error => Icon::Error,
        }
    }

    /// The accessible name of the severity.
    pub fn label(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Success => "success",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// The three MUI alert variants.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AlertVariant {
    /// Tinted panel with a severity bar and a hairline border.
    Standard,
    /// Chat surface with a severity-coloured border.
    Outlined,
    /// Severity-coloured surface with reversed ink.
    Filled,
}

impl AlertVariant {
    /// The surface colour for this variant.
    pub fn surface(self, tone: Color32, t: &Palette) -> Color32 {
        match self {
            Self::Standard => t.panel,
            Self::Outlined => t.chat,
            Self::Filled => tone,
        }
    }

    /// The border colour for this variant.
    pub fn border(self, tone: Color32, t: &Palette) -> Color32 {
        match self {
            Self::Standard => t.border,
            Self::Outlined => tone,
            Self::Filled => tone,
        }
    }

    /// The body ink for this variant.
    pub fn ink(self, t: &Palette) -> Color32 {
        match self {
            Self::Filled => t.bg,
            Self::Standard | Self::Outlined => t.text,
        }
    }
}

/// What the user did to the alert this frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AlertResponse {
    /// The dismiss chip was clicked.
    pub dismissed: bool,
    /// The action chip was clicked.
    pub action_clicked: bool,
}

/// A themed MUI-parity alert.
///
/// ```ignore
/// let response = Alert::new(AlertSeverity::Warning)
///     .title("connection flaky")
///     .action("retry")
///     .dismissible(true)
///     .show(ui, "The handshake timed out twice.");
/// if response.dismissed {
///     state.notice = None;
/// }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Alert<'a> {
    severity: AlertSeverity,
    variant: AlertVariant,
    title: Option<&'a str>,
    action: Option<&'a str>,
    dismissible: bool,
}

impl<'a> Alert<'a> {
    pub fn new(severity: AlertSeverity) -> Self {
        Self {
            severity,
            variant: AlertVariant::Standard,
            title: None,
            action: None,
            dismissible: false,
        }
    }

    pub fn variant(mut self, variant: AlertVariant) -> Self {
        self.variant = variant;
        self
    }

    pub fn title(mut self, title: &'a str) -> Self {
        self.title = Some(title);
        self
    }

    pub fn action(mut self, action: &'a str) -> Self {
        self.action = Some(action);
        self
    }

    pub fn dismissible(mut self, dismissible: bool) -> Self {
        self.dismissible = dismissible;
        self
    }

    /// Paint the alert into `ui`, filling its available width.
    pub fn show(self, ui: &mut Ui, body: &str) -> AlertResponse {
        let t = theme::palette(ui.ctx());
        let tone = self.severity.color(&t);
        let surface = self.variant.surface(tone, &t);
        let border = self.variant.border(tone, &t);
        let ink = self.variant.ink(&t);
        let title_color = match self.variant {
            AlertVariant::Filled => t.bg,
            AlertVariant::Standard | AlertVariant::Outlined => t.bright,
        };
        let icon_color = match self.variant {
            AlertVariant::Filled => t.bg,
            AlertVariant::Standard | AlertVariant::Outlined => tone,
        };

        // Geometry owned by the component. The design board uses a 3px
        // severity bar, 12px padding, a 16px icon and 24px chips.
        const PAD: f32 = 12.0;
        const GAP: f32 = 12.0;
        const ICON: f32 = 16.0;
        const CHIP: f32 = 24.0;
        const BAR: f32 = 3.0;
        const MIN_TEXT: f32 = 40.0;

        let width = {
            let available = ui.available_width();
            if available.is_finite() && available > 0.0 {
                available
            } else {
                MIN_TEXT
            }
        };
        let bar = match self.variant {
            AlertVariant::Standard => BAR,
            AlertVariant::Outlined | AlertVariant::Filled => 0.0,
        };

        let action_width = self
            .action
            .filter(|label| !label.is_empty())
            .map(|label| label_width(ui, label) + 16.0);
        let dismiss_width = if self.dismissible { CHIP } else { 0.0 };
        let mut reserved = 0.0;
        if let Some(width) = action_width {
            reserved += width + GAP;
        }
        if self.dismissible {
            reserved += dismiss_width + GAP;
        }

        let text_width = (width - bar - 2.0 * PAD - ICON - GAP - reserved).max(MIN_TEXT);
        let title_font = FontId::monospace(m::TYPE_LABEL);
        let body_font = FontId::monospace(m::TYPE_LABEL);
        let title_galley = self
            .title
            .filter(|title| !title.is_empty())
            .map(|title| galley(ui, title, &title_font, title_color, text_width, Fit::Wrap));
        let body_galley = if body.is_empty() {
            None
        } else {
            Some(galley(ui, body, &body_font, ink, text_width, Fit::Wrap))
        };
        let title_height = title_galley
            .as_ref()
            .map(|galley| galley.size().y)
            .unwrap_or(0.0);
        let body_height = body_galley
            .as_ref()
            .map(|galley| galley.size().y)
            .unwrap_or(0.0);
        let text_gap = if title_galley.is_some() && body_galley.is_some() {
            2.0
        } else {
            0.0
        };
        let text_height = title_height + text_gap + body_height;
        let inner_height = text_height.max(CHIP).max(ICON);
        let height = inner_height + 2.0 * PAD;

        let (rect, response) = allocate_exact_size(ui, vec2(width, height), Sense::hover());
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_role(egui::accesskit::Role::Alert);
            node.set_label(format!("{} alert", self.severity.label()));
            if !body.is_empty() {
                node.set_description(body);
            }
        });

        let mut dismissed = false;
        let mut action_clicked = false;

        if ui.is_rect_visible(rect) {
            let p = painter(ui);
            p.rect_filled(rect, egui::CornerRadius::ZERO, surface);
            p.rect_stroke(
                rect,
                egui::CornerRadius::ZERO,
                Stroke::new(1.0, border),
                StrokeKind::Inside,
            );
            if bar > 0.0 {
                p.rect_filled(
                    Rect::from_min_size(rect.min, vec2(bar, rect.height())),
                    egui::CornerRadius::ZERO,
                    tone,
                );
            }

            let icon_x = rect.min.x + bar + PAD + ICON / 2.0;
            paint_icon(
                p,
                Rect::from_center_size(pos2(icon_x, rect.center().y), vec2(ICON, ICON)),
                self.severity.icon(),
                icon_color,
            );

            let text_x = rect.min.x + bar + PAD + ICON + GAP;
            let text_y = rect.min.y + (height - text_height) / 2.0;
            if let Some(galley) = &title_galley {
                p.galley(pos2(text_x, text_y), galley.clone(), title_color);
            }
            if let Some(galley) = &body_galley {
                p.galley(
                    pos2(text_x, text_y + title_height + text_gap),
                    galley.clone(),
                    ink,
                );
            }

            let mut right = rect.max.x - PAD;
            if self.dismissible {
                let chip = Rect::from_min_size(
                    pos2(right - CHIP, rect.center().y - CHIP / 2.0),
                    vec2(CHIP, CHIP),
                );
                right -= CHIP + GAP;
                let response = interact(ui, chip, response.id.with("dismiss"), Sense::click());
                paint_chip_surface(ui, chip, &response, &t);
                paint_icon(
                    painter(ui),
                    Rect::from_center_size(chip.center(), vec2(14.0, 14.0)),
                    Icon::Close,
                    if response.hovered() {
                        t.bright
                    } else {
                        t.muted
                    },
                );
                ui.ctx().accesskit_node_builder(response.id, |node| {
                    node.set_role(egui::accesskit::Role::Button);
                    node.set_label("dismiss alert");
                });
                dismissed = response.clicked();
                widgets::focus_ring(ui, &response, &t);
                widgets::tooltip(response, "Dismiss this alert", &t);
            }

            if let (Some(label), Some(action_width)) = (self.action, action_width) {
                let chip = Rect::from_min_size(
                    pos2(right - action_width, rect.center().y - CHIP / 2.0),
                    vec2(action_width, CHIP),
                );
                let response = interact(ui, chip, response.id.with("action"), Sense::click());
                paint_chip_surface(ui, chip, &response, &t);
                let label_galley = painter(ui).layout_no_wrap(
                    label.to_owned(),
                    FontId::monospace(m::TYPE_LABEL),
                    if response.hovered() { t.bright } else { tone },
                );
                painter(ui).galley(
                    pos2(
                        chip.center().x - label_galley.size().x / 2.0,
                        chip.center().y - label_galley.size().y / 2.0,
                    ),
                    label_galley,
                    tone,
                );
                ui.ctx().accesskit_node_builder(response.id, |node| {
                    node.set_role(egui::accesskit::Role::Button);
                    node.set_label(label);
                });
                action_clicked = response.clicked();
                widgets::focus_ring(ui, &response, &t);
                widgets::tooltip(response, label, &t);
            }
        }

        AlertResponse {
            dismissed,
            action_clicked,
        }
    }
}

fn label_width(ui: &Ui, text: &str) -> f32 {
    painter(ui)
        .layout_no_wrap(
            text.to_owned(),
            FontId::monospace(m::TYPE_LABEL),
            Color32::PLACEHOLDER,
        )
        .size()
        .x
}

fn paint_chip_surface(ui: &Ui, rect: Rect, response: &egui::Response, t: &Palette) {
    let p = painter(ui);
    p.rect_filled(rect, egui::CornerRadius::ZERO, t.input);
    if response.hovered() {
        p.rect_filled(rect, egui::CornerRadius::ZERO, t.hover);
    }
    p.rect_stroke(
        rect,
        egui::CornerRadius::ZERO,
        Stroke::new(1.0, t.border),
        StrokeKind::Inside,
    );
}
