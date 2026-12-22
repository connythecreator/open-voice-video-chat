//! Menus that own their open state and their item layout.

use egui::{Align2, Context, Id, InnerResponse, Response, Sense, Ui, pos2, vec2};

use super::text::{self, Fit};
use crate::metrics as m;
use crate::theme::Palette;
use crate::widgets::{self, Icon};

fn popup_id(id: Id) -> Id {
    id.with("ovvc.popup")
}

/// Whether the menu with this component id is currently open.
///
/// A row that is only drawn while hovered must include this in its visibility
/// condition, otherwise the popup is destroyed the moment the pointer leaves
/// the trigger.
pub fn menu_is_open(ctx: &Context, id: Id) -> bool {
    egui::Popup::is_id_open(ctx, popup_id(id))
}

/// A trigger and its menu, with a stable popup id.
///
/// The trigger is rebuilt each frame, which keeps its geometry stable; the
/// popup remembers its open state under `id`, so the two survive a hover
/// change as long as the caller keeps calling this while `menu_is_open` is
/// true.
pub fn menu_button<R>(
    ui: &mut Ui,
    id: Id,
    trigger: impl FnOnce(&mut Ui) -> Response,
    content: impl FnOnce(&mut Ui) -> R,
) -> (Response, Option<InnerResponse<R>>) {
    let response = trigger(ui);
    let inner = egui::Popup::menu(&response).id(popup_id(id)).show(content);
    (response, inner)
}

/// One row in a menu: icon, label, optional shortcut and a disabled reason.
///
/// The label policy is the component's: [`Fit::Truncate`] (the default) keeps
/// the row at the interaction height and puts the full text in the tooltip;
/// [`Fit::Wrap`] grows the row instead. Callers never measure the string.
pub fn menu_item(
    ui: &mut Ui,
    icon: Option<Icon>,
    label: &str,
    shortcut: Option<&str>,
    enabled: bool,
    reason: &str,
    t: &Palette,
) -> Response {
    menu_item_with(ui, icon, label, shortcut, enabled, reason, Fit::Truncate, t)
}

/// [`menu_item`] with an explicit label policy.
#[allow(clippy::too_many_arguments)]
pub fn menu_item_with(
    ui: &mut Ui,
    icon: Option<Icon>,
    label: &str,
    shortcut: Option<&str>,
    enabled: bool,
    reason: &str,
    fit: Fit,
    t: &Palette,
) -> Response {
    let width = ui.available_width();
    let font = egui::FontId::monospace(m::TYPE_SMALL);
    let left = 8.0 + if icon.is_some() { 20.0 } else { 0.0 };
    let shortcut_width = shortcut
        .map(|shortcut| {
            ui.painter()
                .layout_no_wrap(
                    shortcut.to_owned(),
                    egui::FontId::monospace(m::TYPE_MICRO),
                    t.faint,
                )
                .size()
                .x
        })
        .unwrap_or(0.0);
    let text_width = (width - left - shortcut_width - 16.0).max(20.0);
    let color = if enabled { t.text } else { t.muted };
    let galley = text::galley(ui, label, &font, color, text_width, fit);
    let height = (galley.size().y + 8.0).max(m::INTERACT_H);
    let (rect, response) = ui.allocate_exact_size(
        vec2(width, height),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label(label);
        node.set_description(reason);
        if !enabled {
            node.set_disabled();
        }
    });
    if ui.is_rect_visible(rect) {
        if enabled && response.hovered() {
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::ZERO, t.hover);
        }
        if let Some(icon) = icon {
            widgets::paint_icon(
                ui.painter(),
                egui::Rect::from_min_size(
                    pos2(rect.left() + 8.0, rect.center().y - 7.0),
                    vec2(14.0, 14.0),
                ),
                icon,
                color,
            );
        }
        let text_top = rect.center().y - galley.size().y / 2.0;
        ui.painter()
            .galley(pos2(rect.left() + left, text_top), galley, color);
        if let Some(shortcut) = shortcut {
            ui.painter().text(
                pos2(rect.right() - 8.0, rect.center().y),
                Align2::RIGHT_CENTER,
                shortcut,
                egui::FontId::monospace(m::TYPE_MICRO),
                t.faint,
            );
        }
    }
    widgets::tooltip(response, reason, t)
}

/// Close the popup a menu item was drawn in.
///
/// A screen never calls `Ui::close` itself: the menu component owns the
/// lifetime, so closing is named here too.
pub fn close_menu(ui: &mut Ui) {
    ui.close();
}

/// Whether any menu or popup is open anywhere in the context.
///
/// A row that only draws its controls while hovered uses this so the popup's
/// owner is rebuilt every frame while the pointer is inside the popup.
pub fn any_menu_open(ctx: &Context) -> bool {
    egui::Popup::is_any_open(ctx)
}

/// Open the menu with this component id, for a keyboard path that has no
/// pointer response to click.
pub fn open_menu(ctx: &Context, id: Id) {
    egui::Popup::open_id(ctx, popup_id(id));
}
